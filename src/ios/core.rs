//! CoreDevice over a userspace USB tunnel. No OS tunnel, external decoder or local HTTP server.
use super::{LIMIT, Point, Result, err};
use bytes::{BufMut, Bytes, BytesMut};
use idevice::{
    IdeviceService, ReadWrite, RemoteXpcClient,
    core_device::{self as cd, display_stream as dsp},
    core_device_proxy::CoreDeviceProxy,
    provider::UsbmuxdProvider,
    rsd::RsdHandshake,
    springboardservices::{InterfaceOrientation, SpringBoardServicesClient},
    tcp::handle::{AdapterHandle, UdpSocketHandle},
    xpc::{Dictionary as XpcDictionary, XPCObject},
};
use std::sync::{
    Mutex as StdMutex,
    atomic::{AtomicU8, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, watch};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

type Wire = Box<dyn ReadWrite>;
type Hid = cd::UniversalHidServiceClient<Wire>;
type Screen = cd::ScreenCaptureServiceClient<Wire>;

pub(super) fn setup_error(e: String) -> String {
    let low = e.to_ascii_lowercase();
    if low.contains("mediainuse") || low.contains("media in use") {
        return tr!(
            "这台 iPhone 正在被其他程序投屏（如 Xcode / Pane），请先关闭后再重试。{e}",
            "This iPhone is already being mirrored by another app (e.g. Xcode). Close it and retry. {e}"
        );
    }
    if low.contains("developermode") || low.contains("developer mode") {
        return tr!(
            "请先在手机的「设置 → 隐私与安全性 → 开发者模式」中开启，重启并确认后再重试。{e}",
            "Enable Developer Mode in Settings → Privacy & Security, restart and confirm, then retry. {e}"
        );
    }
    if low.contains("invalidhostid")
        || low.contains("pairingdialog")
        || low.contains("userdeniedpairing")
    {
        return tr!(
            "请解锁手机并在弹窗中点「信任此电脑」后重试。{e}",
            "Unlock the iPhone and tap Trust This Computer, then retry. {e}"
        );
    }
    if low.contains("getprohibited")
        || low.contains("not allow reading this value")
        || low.contains("notpaired")
        || low.contains("not paired")
        || low.contains("savepairrecord")
        || low.contains("passwordprotected")
        || low.contains("locked")
    {
        return tr!(
            "iPhone 当前已锁屏或未完成信任：请先解锁手机，如弹出「信任此电脑」请点信任后重试。{e}",
            "iPhone is locked or not trusted: unlock the phone, tap Trust if prompted, then retry. {e}"
        );
    }
    if low.contains("usbmux") || low.contains("27015") {
        return tr!(
            "无法连接 Apple USB 服务（usbmuxd），请确认已安装 Apple Devices / iTunes 且数据线正常。{e}",
            "Cannot reach Apple USB service (usbmuxd). Verify Apple Devices / iTunes and USB cable. {e}"
        );
    }
    tr!(
        "请解锁并信任电脑，检查开发者模式和 DDI。{e}",
        "Unlock and trust this computer, check Developer Mode and DDI. {e}"
    )
}

#[derive(Default, serde::Serialize, Debug)]
pub(super) struct Services {
    pub display: bool,
    pub cmio: bool,
    pub capture: bool,
    pub hid: bool,
    pub buttons: bool,
    pub pasteboard: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VideoKind {
    Display,
    Cmio,
    Images,
}

/// Choose the video source priority order for an iOS device.
/// - macOS USB iOS 18..26: native CoreMediaIO 60fps H.264 first, then ScreenCaptureService
///   (DisplayService requires iOS 27.0+ and returns CoreDeviceError 9021 on older iOS).
/// - macOS USB iOS 27+: DisplayService HEVC first, then CoreMediaIO, then Images.
/// - Windows/Linux/Wi-Fi (where CoreMediaIO is unavailable): DisplayService on iOS 27+, then Images.
pub(super) fn video_order(
    major: u32,
    mode: &str,
    cmio_supported: bool,
) -> Vec<VideoKind> {
    match mode {
        "display" => vec![VideoKind::Display],
        "cmio" => {
            if cmio_supported {
                vec![VideoKind::Cmio]
            } else {
                vec![]
            }
        }
        "images" => vec![VideoKind::Images],
        _ => {
            let mut order = Vec::with_capacity(3);
            if major >= 27 {
                order.push(VideoKind::Display);
                if cmio_supported {
                    order.push(VideoKind::Cmio);
                }
            } else if cmio_supported {
                order.push(VideoKind::Cmio);
            }
            order.push(VideoKind::Images);
            order
        }
    }
}

pub(super) struct Capture {
    client: Screen,
    format: cd::ImageFormat,
}
fn dimensions(data: &[u8]) -> Result<(u32, u32)> {
    if data.len() > LIMIT {
        return Err("iOS screenshot too large".into());
    }
    image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .map_err(err)?
        .into_dimensions()
        .map_err(err)
}
impl Capture {
    async fn read(&mut self) -> Result<(Vec<u8>, (u32, u32))> {
        let bytes = timeout(
            Duration::from_secs(10),
            self.client.take_screenshot(None, self.format),
        )
        .await
        .map_err(err)?
        .map_err(err)?;
        let size = dimensions(&bytes)?;
        Ok((bytes, size))
    }
    pub async fn next(&mut self, core: &Core) -> Result<(Vec<u8>, (u32, u32))> {
        match self.read().await {
            Err(e) if self.format == cd::ImageFormat::Jpeg => {
                tracing::debug!("JPEG request failed, retrying with PNG: {e}");
                self.format = cd::ImageFormat::Png;
                self.client = core.service().await?;
                self.read().await
            }
            result => result,
        }
    }
}

#[derive(Default)]
pub(super) struct Fingers([Option<(i64, Point)>; 5]);
impl Fingers {
    pub fn update(&mut self, id: i64, action: u8, p: Point) -> Result<Vec<cd::TouchscreenContact>> {
        let slot = match self
            .0
            .iter()
            .position(|v| v.is_some_and(|(key, _)| key == id))
        {
            Some(i) => i,
            None if action == 0 => self
                .0
                .iter()
                .position(Option::is_none)
                .ok_or("iOS supports up to five contacts")?,
            None => return Ok(vec![]),
        };
        self.0[slot] = Some((id, p));
        let release = matches!(action, 1 | 3);
        let report = self
            .0
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| {
                let (_, pos) = (*entry)?;
                let (x, y) = units(pos);
                Some(cd::TouchscreenContact {
                    identity: i as u8,
                    touching: i != slot || !release,
                    x,
                    y,
                })
            })
            .collect();
        if release {
            self.0[slot] = None;
        }
        Ok(report)
    }
}

/// Active UI interface orientation on the iOS device (matches Apple's `UIInterfaceOrientation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum ScreenOrientation {
    Unknown = 0,
    Portrait = 1,
    PortraitUpsideDown = 2,
    /// Landscape with Dynamic Island / earpiece on the LEFT, home/USB edge on the RIGHT.
    /// This is Apple's standard default orientation for landscape games.
    LandscapeRight = 3,
    /// Landscape with Dynamic Island / earpiece on the RIGHT, home/USB edge on the LEFT.
    LandscapeLeft = 4,
}

impl ScreenOrientation {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Portrait,
            2 => Self::PortraitUpsideDown,
            3 => Self::LandscapeRight,
            4 => Self::LandscapeLeft,
            _ => Self::Unknown,
        }
    }

    pub(super) fn from_interface(o: InterfaceOrientation) -> Self {
        match o {
            InterfaceOrientation::Portrait => Self::Portrait,
            InterfaceOrientation::PortraitUpsideDown => Self::PortraitUpsideDown,
            InterfaceOrientation::LandscapeRight => Self::LandscapeRight,
            InterfaceOrientation::LandscapeLeft => Self::LandscapeLeft,
            InterfaceOrientation::Unknown => Self::Unknown,
        }
    }

    /// Map `UIDeviceOrientation` (from `com.apple.coredevice.devicecontrol`) to `UIInterfaceOrientation`.
    /// Note Apple's well-known inversion: `UIDeviceOrientation.landscapeLeft` (device rotated 90° CCW,
    /// home/USB on right, notch on left) corresponds to `UIInterfaceOrientation.landscapeRight`.
    pub(super) fn from_device_orientation(o: &cd::Orientation) -> Self {
        match o {
            cd::Orientation::Portrait => Self::Portrait,
            cd::Orientation::PortraitUpsideDown => Self::PortraitUpsideDown,
            cd::Orientation::LandscapeLeft => Self::LandscapeRight,
            cd::Orientation::LandscapeRight => Self::LandscapeLeft,
            cd::Orientation::FaceUp | cd::Orientation::FaceDown | cd::Orientation::Unknown(_) => {
                Self::Unknown
            }
        }
    }
}

/// Transform normalized display coordinates `(u, v) ∈ [0, 1]^2` from a video frame of dimensions `(w, h)`
/// into physical portrait digitizer coordinates `(px, py) ∈ [0, 1]^2` expected by `mainTouchscreen`.
pub(super) fn display_to_physical_norm(
    (u, v): Point,
    w: u16,
    h: u16,
    orient: ScreenOrientation,
) -> Point {
    let u = u.clamp(0.0, 1.0);
    let v = v.clamp(0.0, 1.0);
    if w > h {
        match orient {
            ScreenOrientation::LandscapeLeft => (v, 1.0 - u),
            _ => (1.0 - v, u),
        }
    } else {
        match orient {
            ScreenOrientation::PortraitUpsideDown => (1.0 - u, 1.0 - v),
            _ => (u, v),
        }
    }
}

pub(super) fn display_to_physical(
    x: i32,
    y: i32,
    w: u16,
    h: u16,
    orient: ScreenOrientation,
) -> Point {
    let u = x as f64 / w.max(1) as f64;
    let v = y as f64 / h.max(1) as f64;
    display_to_physical_norm((u, v), w, h, orient)
}

pub(super) struct HidSlot {
    pub(super) client: Hid,
    pub(super) keyboard: Option<cd::MainKeyboardService>,
}

const INDIGO_IDLE_RECONNECT: Duration = Duration::from_secs(45);
const KEYBOARD_ATTACH_WARMUP: Duration = Duration::from_millis(250);

pub(super) struct Core {
    adapter: AdapterHandle,
    pub(super) handshake: RsdHandshake,
    pub(super) touch: Mutex<Option<HidSlot>>,
    pub(super) buttons: Mutex<Option<(cd::IndigoHidClient<Wire>, Instant)>>,
    sbs: Mutex<Option<SpringBoardServicesClient>>,
    orient_xpc: Mutex<Option<RemoteXpcClient<Wire>>>,
    orientation: AtomicU8,
    injected_clip: StdMutex<Option<(String, Instant)>>,
    reset: watch::Sender<()>,
    display_id: watch::Sender<i64>,
}

// Keep the service type monomorphic across the async trait boundary.
fn connect<T: idevice::RsdService + Send + 'static>(
    rsd: &RsdHandshake,
    adapter: &AdapterHandle,
) -> impl Future<Output = Result<T>> + Send + 'static + use<T> {
    let mut handshake = rsd.clone();
    let mut handle = adapter.clone();
    async move { handshake.connect::<T>(&mut handle).await.map_err(err) }
}

impl Core {
    pub async fn open(provider: &UsbmuxdProvider) -> Result<Self> {
        let proxy = CoreDeviceProxy::connect(provider).await.map_err(err)?;
        let port = proxy.tunnel_info().server_rsd_port;
        let mut adapter = proxy
            .create_software_tunnel()
            .map_err(err)?
            .to_async_handle();
        let handshake = RsdHandshake::new(adapter.connect(port).await.map_err(err)?)
            .await
            .map_err(err)?;
        Ok(Self {
            adapter,
            handshake,
            touch: Mutex::new(None),
            buttons: Mutex::new(None),
            sbs: Mutex::new(None),
            orient_xpc: Mutex::new(None),
            orientation: AtomicU8::new(ScreenOrientation::Unknown as u8),
            injected_clip: StdMutex::new(None),
            reset: watch::channel(()).0,
            display_id: watch::channel(1i64).0,
        })
    }
    pub(super) fn display_id(&self) -> i64 {
        *self.display_id.borrow()
    }
    pub(super) fn switch_display(&self) -> i64 {
        let next = if self.display_id() == 1 { 2 } else { 1 };
        let _ = self.display_id.send(next);
        next
    }
    pub(super) fn set_display_id(&self, id: i64) -> bool {
        if self.display_id() == id {
            return false;
        }
        let _ = self.display_id.send(id);
        true
    }
    pub async fn touch_display(&self, action: u8, x: f64, y: f64, display_id: u64) -> Result<()> {
        let ev = match action {
            0 => cd::DigitizerEventType::Start,
            2 => cd::DigitizerEventType::Position,
            _ => cd::DigitizerEventType::End,
        };
        let mut buttons = self.buttons.lock().await;
        for attempt in 0..2 {
            let reused = buttons.is_some();
            if buttons.is_none() {
                let client: cd::IndigoHidClient<Wire> = self.service().await?;
                *buttons = Some((client, Instant::now()));
            }
            let (client, _) = buttons.as_mut().unwrap();
            let res = client
                .send_digitizer(
                    (x, y),
                    None,
                    ev,
                    cd::DigitizerEdge::None,
                    cd::DigitizerTarget::Display(display_id),
                )
                .await
                .map_err(err);
            if res.is_ok() {
                return Ok(());
            }
            *buttons = None;
            if !reused || attempt == 1 {
                return res;
            }
        }
        Ok(())
    }
    pub(super) fn orientation(&self) -> ScreenOrientation {
        ScreenOrientation::from_u8(self.orientation.load(Ordering::Relaxed))
    }
    pub(super) fn set_orientation(&self, o: ScreenOrientation) {
        self.orientation.store(o as u8, Ordering::Relaxed);
    }
    pub(super) fn is_recent_injected_clip(&self, text: &str) -> bool {
        let guard = self.injected_clip.lock().unwrap();
        guard
            .as_ref()
            .is_some_and(|(s, at)| s == text && at.elapsed() < Duration::from_secs(4))
    }
    fn note_injected_clip(&self, text: &str) {
        *self.injected_clip.lock().unwrap() = Some((text.to_string(), Instant::now()));
    }
    pub fn has<T: idevice::RsdService>(&self) -> bool {
        self.handshake
            .services
            .contains_key(T::rsd_service_name().as_ref())
    }
    pub fn services(&self) -> Services {
        Services {
            display: self.has::<dsp::DisplayServiceClient<Wire>>(),
            cmio: false,
            capture: self.has::<Screen>(),
            hid: self.has::<Hid>(),
            buttons: self.has::<cd::IndigoHidClient<Wire>>(),
            pasteboard: self.has::<cd::PasteboardServiceClient<Wire>>(),
        }
    }
    pub async fn service<T: idevice::RsdService + Send + 'static>(&self) -> Result<T> {
        if !self.has::<T>() {
            return Err(format!(
                "DDI service unavailable: {}",
                T::rsd_service_name()
            ));
        }
        timeout(
            Duration::from_secs(8),
            connect(&self.handshake, &self.adapter),
        )
        .await
        .map_err(err)?
    }
    pub async fn display_media(&self) -> Result<Media> {
        if !self.has::<dsp::DisplayServiceClient<Wire>>() {
            return Err("DDI service unavailable: com.apple.coredevice.displayservice".into());
        }
        timeout(
            Duration::from_secs(10),
            Media::start(&self.adapter, &self.handshake, self.display_id()),
        )
        .await
        .map_err(err)?
    }
    pub async fn capture(&self) -> Result<Capture> {
        Ok(Capture {
            client: self.service().await?,
            format: cd::ImageFormat::Png,
        })
    }
    pub fn reset(&self) {
        self.reset.send_replace(());
    }
    pub fn subscribe_reset(&self) -> watch::Receiver<()> {
        self.reset.subscribe()
    }
    pub async fn stream(
        &self,
        m: &crate::mirror::Mirror,
        media: &mut Media,
        transcode: Option<TranscodeOpts>,
    ) -> Result<()> {
        media
            .pump(m, self.reset.subscribe(), self.display_id.subscribe(), transcode)
            .await
    }
    pub async fn image(&self) -> Result<Vec<u8>> {
        let mut capture = self.capture().await?;
        capture.format = cd::ImageFormat::Png;
        Ok(capture.read().await?.0)
    }
    /// Query the live UI interface orientation via SpringBoardServices (tracks foreground apps & games
    /// even when the phone lies flat), falling back to `devicecontrol` `currentOrientation`.
    pub(super) async fn query_orientation(&self) -> Result<ScreenOrientation> {
        if self.has::<SpringBoardServicesClient>() {
            let mut sbs = self.sbs.lock().await;
            for attempt in 0..2 {
                let reused = sbs.is_some();
                if sbs.is_none() {
                    if let Ok(client) = self.service::<SpringBoardServicesClient>().await {
                        *sbs = Some(client);
                    } else {
                        break;
                    }
                }
                let res = timeout(
                    Duration::from_secs(2),
                    sbs.as_mut().unwrap().get_interface_orientation(),
                )
                .await
                .map_err(err)
                .and_then(|r| r.map_err(err));
                match res {
                    Ok(orient) if orient != InterfaceOrientation::Unknown => {
                        let mapped = ScreenOrientation::from_interface(orient);
                        self.set_orientation(mapped);
                        return Ok(mapped);
                    }
                    Ok(_) => break,
                    Err(_) => {
                        *sbs = None;
                        if !reused || attempt == 1 {
                            break;
                        }
                    }
                }
            }
        }
        let Some(svc) = self.handshake.services.get("com.apple.coredevice.devicecontrol") else {
            return Ok(self.orientation());
        };
        let port = svc.port;
        let mut xpc_slot = self.orient_xpc.lock().await;
        for attempt in 0..2 {
            let reused = xpc_slot.is_some();
            if xpc_slot.is_none() {
                let mut adapter = self.adapter.clone();
                let stream: Wire = Box::new(
                    timeout(Duration::from_secs(4), adapter.connect(port))
                        .await
                        .map_err(err)?
                        .map_err(err)?,
                );
                let mut xpc = RemoteXpcClient::new(stream).await.map_err(err)?;
                timeout(Duration::from_secs(4), xpc.do_handshake())
                    .await
                    .map_err(err)?
                    .map_err(err)?;
                *xpc_slot = Some(xpc);
            }
            let xpc = xpc_slot.as_mut().unwrap();
            let msg = idevice::xpc!({
                "featureIdentifier": "com.apple.coredevice.feature.remote.devicecontrol.orientation",
                "messageType": "OrientationRequest",
                "payload": {
                    "currentOrientation": XPCObject::Dictionary(XpcDictionary::new())
                }
            });
            let res = timeout(Duration::from_secs(2), async {
                xpc.send_object(msg, true).await?;
                xpc.recv().await
            })
            .await
            .map_err(err)
            .and_then(|r| r.map_err(err));
            match res {
                Ok(reply) => {
                    let dict = reply.as_dictionary();
                    let raw = dict
                        .and_then(|d| d.get("currentDeviceOrientation"))
                        .and_then(|v| v.as_string())
                        .and_then(|s| match s {
                            "faceUp" | "faceDown" => dict
                                .and_then(|d| d.get("currentDeviceNonFlatOrientation"))
                                .and_then(|v| v.as_string()),
                            other => Some(other),
                        });
                    let mapped = match raw {
                        Some("portrait") => ScreenOrientation::Portrait,
                        Some("portraitUpsideDown") => ScreenOrientation::PortraitUpsideDown,
                        Some("landscapeLeft") => ScreenOrientation::LandscapeRight,
                        Some("landscapeRight") => ScreenOrientation::LandscapeLeft,
                        _ => ScreenOrientation::Unknown,
                    };
                    if mapped != ScreenOrientation::Unknown {
                        self.set_orientation(mapped);
                    }
                    return Ok(mapped);
                }
                Err(e) => {
                    *xpc_slot = None;
                    if !reused || attempt == 1 {
                        return Err(e);
                    }
                }
            }
        }
        unreachable!()
    }
    pub(super) async fn connect_hid(&self) -> Result<Hid> {
        self.service::<Hid>()
            .await
            .map_err(|e| setup_error(format!("Universal HID: {e}")))
    }
    pub(super) async fn ensure_hid_slot<'a>(
        &self,
        slot: &'a mut Option<HidSlot>,
    ) -> Result<&'a mut HidSlot> {
        if slot.is_none() {
            *slot = Some(HidSlot {
                client: self.connect_hid().await?,
                keyboard: None,
            });
        }
        Ok(slot.as_mut().unwrap())
    }
    pub(super) async fn ensure_keyboard<'a>(
        &self,
        slot: &'a mut Option<HidSlot>,
    ) -> Result<(&'a mut Hid, &'a mut cd::MainKeyboardService)> {
        let entry = self.ensure_hid_slot(slot).await?;
        let need_create = entry
            .keyboard
            .as_ref()
            .is_none_or(|kb| !kb.is_active());
        if need_create {
            let kb = entry.client.create_main_keyboard().await.map_err(err)?;
            entry.keyboard = Some(kb);
            // Allow dtuhidd/backboardd/UIKitCore to finish attaching BKSHIDKeyboardDevice
            // and creating the US hardware keyboard layout before the first key event.
            sleep(KEYBOARD_ATTACH_WARMUP).await;
        }
        Ok((&mut entry.client, entry.keyboard.as_mut().unwrap()))
    }
    pub(super) async fn close_keyboard(&self) {
        let mut slot = self.touch.lock().await;
        if let Some(entry) = slot.as_mut()
            && let Some(mut kb) = entry.keyboard.take()
        {
            let _ = timeout(
                Duration::from_secs(2),
                entry.client.remove_main_keyboard(&mut kb),
            )
            .await;
        }
    }
    pub(super) async fn list_hid_surfaces(&self) -> Result<usize> {
        let mut slot = self.touch.lock().await;
        for attempt in 0..2 {
            let reused = slot.is_some();
            let entry = self.ensure_hid_slot(&mut slot).await?;
            let res = timeout(
                Duration::from_secs(4),
                entry.client.list_connected_services(),
            )
            .await
            .map_err(err)
            .and_then(|r| r.map(|v| v.len()).map_err(err));
            if res.is_ok() {
                return res;
            }
            *slot = None;
            if !reused || attempt == 1 {
                return res;
            }
        }
        unreachable!()
    }
    pub async fn contacts(&self, report: &[cd::TouchscreenContact]) -> Result<()> {
        let mut slot = self.touch.lock().await;
        for attempt in 0..2 {
            let reused = slot.is_some();
            let entry = self.ensure_hid_slot(&mut slot).await?;
            let res = entry
                .client
                .send_multitouch(report, None)
                .await
                .map_err(err);
            if res.is_ok() {
                return Ok(());
            }
            *slot = None;
            if !reused || attempt == 1 {
                return res;
            }
            tracing::debug!(
                "iOS Universal HID touch failed, reconnecting once: {:?}",
                res.as_ref().err()
            );
        }
        unreachable!()
    }
    pub async fn gesture(&self, a: Point, b: Point, ms: u32) -> Result<()> {
        let (x, y) = units(a);
        let (u, v) = units(b);
        let mut slot = self.touch.lock().await;
        for attempt in 0..2 {
            let reused = slot.is_some();
            let entry = self.ensure_hid_slot(&mut slot).await?;
            let res = if ms == 0 {
                entry.client.tap(x, y).await.map_err(err)
            } else {
                let steps = if a == b { 1 } else { (ms / 16).clamp(2, 120) };
                entry
                    .client
                    .drag(x, y, u, v, steps, (ms / steps) as u64)
                    .await
                    .map_err(err)
            };
            if res.is_ok() {
                return Ok(());
            }
            *slot = None;
            if !reused || attempt == 1 {
                return res;
            }
            tracing::debug!(
                "iOS Universal HID gesture failed, reconnecting once: {:?}",
                res.as_ref().err()
            );
        }
        unreachable!()
    }

    pub(super) async fn keyboard_usages(&self, codes: &[u16]) -> Result<()> {
        if codes.is_empty() {
            return Ok(());
        }
        let mut mods = Vec::new();
        let mut all = Vec::with_capacity(codes.len());
        for &code in codes {
            let usage = cd::KeyboardUsage::new(code).map_err(err)?;
            if (224..=231).contains(&code) {
                mods.push(usage);
            }
            all.push(usage);
        }
        let has_chord = !mods.is_empty() && mods.len() < all.len();
        let mut slot = self.touch.lock().await;
        for attempt in 0..2 {
            let reused = slot
                .as_ref()
                .is_some_and(|s| s.keyboard.as_ref().is_some_and(|kb| kb.is_active()));
            let (hid, kb) = self.ensure_keyboard(&mut slot).await?;
            let res = async {
                if has_chord {
                    hid.set_main_keyboard_usages(kb, mods.iter().copied())
                        .await
                        .map_err(err)?;
                    sleep(Duration::from_millis(25)).await;
                    hid.set_main_keyboard_usages(kb, all.iter().copied())
                        .await
                        .map_err(err)?;
                    sleep(Duration::from_millis(45)).await;
                    hid.set_main_keyboard_usages(kb, mods.iter().copied())
                        .await
                        .map_err(err)?;
                    sleep(Duration::from_millis(25)).await;
                    hid.set_main_keyboard_usages(kb, std::iter::empty())
                        .await
                        .map_err(err)
                } else {
                    hid.set_main_keyboard_usages(kb, all.iter().copied())
                        .await
                        .map_err(err)?;
                    sleep(Duration::from_millis(35)).await;
                    hid.set_main_keyboard_usages(kb, std::iter::empty())
                        .await
                        .map_err(err)
                }
            }
            .await;
            if res.is_ok() {
                return Ok(());
            }
            *slot = None;
            if !reused || attempt == 1 {
                return res;
            }
            tracing::debug!(
                "iOS Universal HID keyboard failed, reconnecting once: {:?}",
                res.as_ref().err()
            );
        }
        unreachable!()
    }
    pub async fn text(&self, s: &str) -> Result<()> {
        if !self.services().pasteboard {
            return Err(crate::tr!(
                "当前 iOS 设备未提供剪贴板服务，暂无法输入非英文字符",
                "Pasteboard service is unavailable on this iOS device; cannot inject non-ASCII text"
            ));
        }
        self.note_injected_clip(s);
        let mut board: cd::PasteboardServiceClient<Wire> = self.service().await?;
        board
            .set_text(s, cd::GENERAL_PASTEBOARD)
            .await
            .map_err(err)?;
        // Give dtpasteboardd a moment to commit the updated general pasteboard before Cmd+V.
        sleep(Duration::from_millis(50)).await;
        self.keyboard_usages(&[227, 25]).await
    }
    pub async fn key(&self, key: u32) -> Result<()> {
        let (page, code) = match key {
            3 => (12, 64),   // Consumer Menu / Home
            24 => (12, 233), // Consumer Volume Increment
            25 => (12, 234), // Consumer Volume Decrement
            26 => (12, 48),  // Consumer Power / Side Lock button (0x0C / 0x30)
            66 => return self.keyboard_usages(&[40]).await,
            67 => return self.keyboard_usages(&[42]).await,
            _ => return Err("Unsupported iOS key".into()),
        };
        let mut buttons = self.buttons.lock().await;
        // Indigo button events are one-way XPC; refresh connections that sat idle to avoid silent drops.
        if buttons
            .as_ref()
            .is_some_and(|(_, last)| last.elapsed() >= INDIGO_IDLE_RECONNECT)
        {
            *buttons = None;
        }
        for attempt in 0..2 {
            let reused = buttons.is_some();
            if buttons.is_none() {
                *buttons = Some((self.service().await?, Instant::now()));
            }
            let (service, last_used) = buttons.as_mut().unwrap();
            let res = async {
                service
                    .send_button(page, code, cd::ButtonState::Down)
                    .await
                    .map_err(err)?;
                sleep(Duration::from_millis(80)).await;
                service
                    .send_button(page, code, cd::ButtonState::Up)
                    .await
                    .map_err(err)
            }
            .await;
            if res.is_ok() {
                *last_used = Instant::now();
                return Ok(());
            }
            *buttons = None;
            if !reused || attempt == 1 {
                return res;
            }
            tracing::debug!(
                "iOS Indigo button call failed, reconnecting once: {:?}",
                res.as_ref().err()
            );
        }
        unreachable!()
    }
}
fn units((x, y): Point) -> (u16, u16) {
    let norm = |v: f64| (65535. * v.clamp(0., 1.)).round() as u16;
    (norm(x), norm(y))
}

#[derive(Debug, Clone, Copy)]
pub(super) struct TranscodeOpts {
    pub bit_rate: u32,
    pub max_fps: u32,
}

async fn recv_encoded(
    rx: &mut Option<tokio::sync::mpsc::Receiver<super::transcode::EncodedFrame>>,
) -> Option<super::transcode::EncodedFrame> {
    match rx {
        Some(ch) => ch.recv().await,
        None => std::future::pending().await,
    }
}

pub(super) struct Media {
    display: dsp::DisplayServiceClient<Wire>,
    pub(super) video: UdpSocketHandle,
    pub(super) audio: UdpSocketHandle,
    pub(super) ssrc: u32,
}
impl Media {
    pub async fn stop(&mut self) {
        let _ = timeout(Duration::from_secs(2), self.display.stop_media_stream()).await;
    }
    async fn start(adapter: &AdapterHandle, rsd: &RsdHandshake, display_id: i64) -> Result<Self> {
        let mut display: dsp::DisplayServiceClient<Wire> = connect(rsd, adapter).await?;
        let audio = adapter.bind_udp(0).await.map_err(err)?;
        let video = adapter.bind_udp(0).await.map_err(err)?;
        // Wire profile and feature mask from the idevice-tools CoreDevice example.
        // Both offers must share a session.
        let profile = dsp::CallInfoBlob {
            call_id: 0,
            client_version: 1,
            device_type: "Mac17,7".into(),
            framework_version: "2205.3.1".into(),
            os_version: "25F71".into(),
            device_name: None,
            audio_device_uid: None,
        };
        let session = Uuid::new_v4();
        let ssrc = crate::util::random_scid();
        let call = || Uuid::new_v4().to_string().to_uppercase();
        let host = adapter.host_ip().to_string();
        let peer = adapter.peer_ip().to_string();
        let sound = dsp::build_screen_audio_offer(&call(), &profile).map_err(err)?;
        let picture = dsp::build_screen_video_offer(&call(), &profile, ssrc).map_err(err)?;
        const FEATURES: u64 = 140;
        display
            .start_media_stream(dsp::build_start_audio_parameters(
                &host,
                audio.local_port(),
                &peer,
                50000,
                sound,
                FEATURES,
                session,
            ))
            .await
            .map_err(err)?;
        let display_id: i64 = std::env::var("DROIDBRIDGE_IOS_DISPLAY_ID")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(display_id);
        tracing::info!("iOS DisplayService starting video stream for display_id={display_id}");
        display
            .start_media_stream(dsp::build_start_video_parameters(
                &host,
                video.local_port(),
                &peer,
                50001,
                picture,
                FEATURES,
                display_id,
                session,
            ))
            .await
            .map_err(err)?;
        Ok(Self {
            display,
            video,
            audio,
            ssrc,
        })
    }

    async fn pump(
        &mut self,
        mirror: &crate::mirror::Mirror,
        mut reset: watch::Receiver<()>,
        mut display_rx: watch::Receiver<i64>,
        transcode: Option<TranscodeOpts>,
    ) -> Result<()> {
        let (transcoder, mut transcode_rx) = match transcode {
            Some(cfg) => {
                tracing::info!(
                    "iOS DisplayService: transcoding HEVC -> H.264 on demand ({} bps, {} fps)",
                    cfg.bit_rate,
                    cfg.max_fps
                );
                let (tx, rx) = super::transcode::Transcoder::start(cfg.bit_rate, cfg.max_fps);
                (Some(tx), Some(rx))
            }
            None => (None, None),
        };
        let mut cur_codec = super::transcode::FALLBACK_AVC_CODEC.to_string();
        let mut last_size = (0u32, 0u32);
        let mut frames = Frames::default();
        let mut rtcp = RtcpState::new();
        let mut source = None;
        let mut need_key = true;
        let mut got_frame = false;
        let mut last_key_req = None::<Instant>;
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_video = Instant::now();
        let mut last_liveness = Instant::now();
        loop {
            tokio::select! {
                changed = display_rx.changed() => {
                    if changed.is_ok() {
                        return Err("display_switched".into());
                    }
                    break;
                }
                event=reset.changed()=> {
                    if event.is_err(){break;}
                    if let Some(tx) = &transcoder {
                        tx.request_keyframe();
                    } else {
                        need_key=true;
                    }
                }
                encoded=recv_encoded(&mut transcode_rx), if transcode_rx.is_some() => {
                    let Some(f) = encoded else {
                        return Err("iOS HEVC->H.264 transcoder stopped unexpectedly".into());
                    };
                    if f.codec != cur_codec {
                        cur_codec = f.codec.clone();
                        mirror.publish_meta(super::metadata(mirror, &cur_codec));
                        let cfg = serde_json::json!({"codec": cur_codec, "transcoded": true});
                        super::publish_pts(mirror, f.pts_us, 1, cfg.to_string().as_bytes());
                    }
                    let sz = (f.width, f.height);
                    if sz != last_size && sz.0 > 0 && sz.1 > 0 {
                        mirror.publish_session(sz.0, sz.1);
                        last_size = sz;
                    }
                    super::publish_pts(mirror, f.pts_us, if f.key { 2 } else { 0 }, &f.data);
                }
                // Audio is required for negotiation. Drain it without retaining or forwarding it.
                packet=self.audio.recv()=> {packet.map_err(err)?;}
                _=tick.tick()=>{
                    if let Some((port, id)) = source {
                        // AVConference relies on ~50ms RCTL feedback to keep frame rate & references synced.
                        let (clock_ms, frame_cnt, rel_seq) = rtcp.rctl_metrics();
                        self.video
                            .send_to(port, dsp::build_rctl(self.ssrc, clock_ms, frame_cnt, rel_seq))
                            .await
                            .map_err(err)?;
                        if last_liveness.elapsed() >= Duration::from_millis(500) {
                            last_liveness = Instant::now();
                            let blocks = rtcp.report_blocks(id);
                            self.video
                                .send_to(port, dsp::build_liveness(self.ssrc, "DroidBridge", &blocks))
                                .await
                                .map_err(err)?;
                            if last_video.elapsed() > Duration::from_secs(15)
                                && last_key_req.is_none_or(|t| t.elapsed() > Duration::from_secs(5))
                            {
                                let fir_seq = rtcp.next_fir();
                                self.video
                                    .send_to(
                                        port,
                                        dsp::build_keyframe_request(
                                            self.ssrc,
                                            "DroidBridge",
                                            id,
                                            &blocks,
                                            fir_seq,
                                        ),
                                    )
                                    .await
                                    .map_err(err)?;
                                last_key_req = Some(Instant::now());
                            }
                        }
                        if !got_frame && last_video.elapsed() > Duration::from_secs(3) {
                            return Err("display_inactive".into());
                        }
                    } else if last_video.elapsed() > Duration::from_secs(3) {
                        return Err("display_inactive".into());
                    }
                }
                packet=self.video.recv()=>{
                    let dg=packet.map_err(err)?;
                    if dsp::is_rtcp(&dg.data) {
                        if let Some(sr) = dsp::SenderReport::parse_first(&dg.data) {
                            rtcp.on_sender_report(sr);
                        }
                        continue;
                    }
                    let Some(pkt)=dsp::RtpPacket::parse(&dg.data) else{continue};
                    if pkt.version!=2 || pkt.payload_type!=100 {continue;}
                    source=Some((dg.source_port,pkt.ssrc));
                    rtcp.on_rtp(pkt.sequence_number);
                    if let Some((frame,key))=frames.push(&pkt)? {
                        rtcp.on_frame();
                        self.video
                            .send_to(dg.source_port, dsp::build_frame_ack(self.ssrc, pkt.timestamp))
                            .await
                            .map_err(err)?;
                        if key {need_key=false;}
                        if !need_key {
                            got_frame = true;
                            last_video=Instant::now();
                            if let Some(tx) = &transcoder {
                                let pts_us = u64::from_be_bytes(frame[1..9].try_into().unwrap());
                                if tx.push(frame.slice(9..), pts_us, key) {
                                    need_key = true;
                                }
                            } else {
                                mirror.publish_video(frame,false,key);
                            }
                        }
                    }
                }
            }
            if need_key
                && let Some((port, id)) = source
                && last_key_req.is_none_or(|t| t.elapsed() > Duration::from_millis(800))
            {
                let blocks = rtcp.report_blocks(id);
                let fir_seq = rtcp.next_fir();
                self.video
                    .send_to(
                        port,
                        dsp::build_keyframe_request(self.ssrc, "DroidBridge", id, &blocks, fir_seq),
                    )
                    .await
                    .map_err(err)?;
                last_key_req = Some(Instant::now());
            }
        }
        Ok(())
    }
}

struct RtcpState {
    started: Instant,
    base_seq: Option<u16>,
    cycles: u32,
    max_seq: u16,
    frames: u16,
    fir_seq: u8,
    last_sr: Option<(dsp::SenderReport, Instant)>,
}
impl RtcpState {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            base_seq: None,
            cycles: 0,
            max_seq: 0,
            frames: 0,
            fir_seq: 0,
            last_sr: None,
        }
    }
    fn on_sender_report(&mut self, sr: dsp::SenderReport) {
        self.last_sr = Some((sr, Instant::now()));
    }
    fn on_rtp(&mut self, seq: u16) {
        match self.base_seq {
            None => {
                self.base_seq = Some(seq);
                self.max_seq = seq;
            }
            Some(_) => {
                let delta = seq.wrapping_sub(self.max_seq);
                if delta > 0 && delta < 0x8000 {
                    if seq < self.max_seq {
                        self.cycles = self.cycles.wrapping_add(1 << 16);
                    }
                    self.max_seq = seq;
                }
            }
        }
    }
    fn on_frame(&mut self) {
        self.frames = self.frames.wrapping_add(1);
    }
    fn next_fir(&mut self) -> u8 {
        self.fir_seq = self.fir_seq.wrapping_add(1);
        self.fir_seq
    }
    fn rctl_metrics(&self) -> (u16, u16, u16) {
        let clock_ms = (self.started.elapsed().as_millis() & 0xffff) as u16;
        let rel_seq = self
            .base_seq
            .map(|b| self.max_seq.wrapping_sub(b))
            .unwrap_or(0);
        (clock_ms, self.frames, rel_seq)
    }
    fn report_blocks(&self, media_ssrc: u32) -> [dsp::ReportBlock; 1] {
        let (lsr, dlsr) = self
            .last_sr
            .map(|(sr, at)| {
                let dlsr = (at.elapsed().as_secs_f64() * 65536.0).min(u32::MAX as f64) as u32;
                (sr.ntp_middle, dlsr)
            })
            .unwrap_or((0, 0));
        [dsp::ReportBlock {
            source_ssrc: media_ssrc,
            highest_seq: self.cycles | self.max_seq as u32,
            lsr,
            dlsr,
            ..Default::default()
        }]
    }
}

#[derive(Default)]
struct Frames {
    depay: dsp::HevcDepacketizer,
    size: usize,
    last: Option<u32>,
    pts: u64,
}
impl Frames {
    fn push(&mut self, p: &dsp::RtpPacket<'_>) -> Result<Option<(Bytes, bool)>> {
        self.size += p.payload.len();
        if self.size > LIMIT {
            return Err("CoreDevice frame exceeds size limit".into());
        }
        self.depay.push(p.sequence_number, p.timestamp, p.payload);
        if !p.marker {
            return Ok(None);
        }
        self.size = 0;
        let data = self.depay.take_output();
        if !self.depay.has_parameter_sets() || data.is_empty() {
            return Ok(None);
        }
        let mut key = false;
        let mut vcl = false;
        for prefix in data.windows(4) {
            if prefix[..3] == [0, 0, 1] {
                let kind = (prefix[3] >> 1) & 63;
                if kind <= 31 {
                    vcl = true;
                    key = (16..=23).contains(&kind);
                    break;
                }
            }
        }
        if !vcl {
            return Ok(None);
        }
        if let Some(last) = self.last {
            let delta = p.timestamp.wrapping_sub(last);
            self.pts += if delta > 0 && delta < 900_000 {
                delta as u64 * 100 / 9
            } else {
                16667
            };
        }
        self.last = Some(p.timestamp);
        let mut frame = BytesMut::with_capacity(data.len() + 9);
        frame.put_u8(if key { 2 } else { 0 });
        frame.put_u64(self.pts);
        frame.extend_from_slice(&data);
        Ok(Some((frame.freeze(), key)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reports_hold_and_release_independent_identities() {
        let mut fingers = Fingers::default();
        let p = (0.25, 0.75);
        assert!(fingers.update(9, 2, p).unwrap().is_empty());
        for id in [-2, 17, 99, 101, 102] {
            fingers.update(id, 0, p).unwrap();
        }
        assert!(fingers.update(103, 0, p).is_err());
        let report = fingers.update(17, 3, p).unwrap();
        assert_eq!(report.len(), 5);
        assert!(!report[1].touching);
        assert!(report[2].touching);
        let report = fingers.update(99, 2, (1., 1.)).unwrap();
        assert_eq!(report.len(), 4);
        assert_eq!((report[1].identity, report[1].x), (2, 65535));
        let report = fingers.update(103, 0, p).unwrap();
        assert_eq!(report[1].identity, 1);
        assert!(cd::build_multitouch_report(&report, Some(1)).is_ok());
    }

    #[test]
    fn screenshot_formats_and_invalid_data() {
        for format in [image::ImageFormat::Png, image::ImageFormat::Jpeg] {
            let mut data = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(15, 23)
                .write_to(&mut data, format)
                .unwrap();
            assert_eq!(dimensions(data.get_ref()).unwrap(), (15, 23));
        }
        assert!(dimensions(b"bad").is_err());
    }

    #[test]
    fn hid_normalized_coords() {
        assert_eq!(units((-1., 1.2)), (0, 65535));
        assert_eq!(units((0.5, 0.25)), (32768, 16384));
    }

    #[test]
    fn annex_b_frames_retain_parameter_sets_and_wrap_time() {
        let mut frames = Frames::default();
        let mut seq = u16::MAX - 2;
        let mut packet = |t: u32, marker: bool, nal: u8| {
            let mut bytes = vec![128, 100 | if marker { 128 } else { 0 }];
            bytes.extend_from_slice(&seq.to_be_bytes());
            seq = seq.wrapping_add(1);
            bytes.extend_from_slice(&t.to_be_bytes());
            bytes.extend_from_slice(&[0, 0, 0, 1, nal << 1, 1, 128]);
            frames
                .push(&dsp::RtpPacket::parse(&bytes).unwrap())
                .unwrap()
        };
        let start = u32::MAX - 899;
        for nal in [32, 33, 34] {
            assert!(packet(start, false, nal).is_none());
        }
        let (key, flag) = packet(start, true, 19).unwrap();
        assert!(flag);
        assert_eq!(key[0], 2);
        assert!(key[9..].windows(4).any(|p| p == [0, 0, 1, 64]));
        let (delta, flag) = packet(900, true, 1).unwrap();
        assert!(!flag);
        assert_eq!(u64::from_be_bytes(delta[1..9].try_into().unwrap()), 20000);
        let (repeated, _) = packet(2700, true, 19).unwrap();
        assert!(repeated[9..].windows(4).any(|p| p == [0, 0, 1, 64]));
    }

    #[test]
    fn video_order_prefers_cmio_on_ios_26_and_display_on_ios_27() {
        assert_eq!(
            video_order(26, "auto", true),
            vec![VideoKind::Cmio, VideoKind::Images]
        );
        assert_eq!(
            video_order(27, "auto", true),
            vec![VideoKind::Display, VideoKind::Cmio, VideoKind::Images]
        );
        assert_eq!(
            video_order(26, "auto", false),
            vec![VideoKind::Images]
        );
        assert_eq!(
            video_order(27, "auto", false),
            vec![VideoKind::Display, VideoKind::Images]
        );
        assert_eq!(video_order(26, "display", true), vec![VideoKind::Display]);
        assert_eq!(video_order(26, "images", true), vec![VideoKind::Images]);
        assert_eq!(video_order(26, "cmio", false), Vec::<VideoKind>::new());
    }

    #[test]
    fn display_to_physical_maps_landscape_and_upside_down() {
        // Portrait frame stays identity
        let p = display_to_physical(100, 200, 400, 800, ScreenOrientation::Portrait);
        assert!((p.0 - 0.25).abs() < 1e-6 && (p.1 - 0.25).abs() < 1e-6);

        // Portrait upside-down rotates 180°
        let p = display_to_physical(100, 200, 400, 800, ScreenOrientation::PortraitUpsideDown);
        assert!((p.0 - 0.75).abs() < 1e-6 && (p.1 - 0.75).abs() < 1e-6);

        // LandscapeRight (notch on left, default for landscape games): (u, v) -> (1 - v, u)
        // Top-left (0, 0) -> physical top-right (1, 0); top-right (1, 0) -> physical bottom-right (1, 1)
        let tl = display_to_physical(0, 0, 800, 400, ScreenOrientation::LandscapeRight);
        assert!((tl.0 - 1.0).abs() < 1e-6 && tl.1.abs() < 1e-6);
        let tr = display_to_physical(800, 0, 800, 400, ScreenOrientation::LandscapeRight);
        assert!((tr.0 - 1.0).abs() < 1e-6 && (tr.1 - 1.0).abs() < 1e-6);
        let bl = display_to_physical(0, 400, 800, 400, ScreenOrientation::LandscapeRight);
        assert!(bl.0.abs() < 1e-6 && bl.1.abs() < 1e-6);

        // Landscape frame with Unknown orientation defaults to LandscapeRight (notch left)
        let def = display_to_physical(200, 100, 800, 400, ScreenOrientation::Unknown);
        assert!((def.0 - 0.75).abs() < 1e-6 && (def.1 - 0.25).abs() < 1e-6);

        // LandscapeLeft (notch on right): (u, v) -> (v, 1 - u)
        let tl_l = display_to_physical(0, 0, 800, 400, ScreenOrientation::LandscapeLeft);
        assert!(tl_l.0.abs() < 1e-6 && (tl_l.1 - 1.0).abs() < 1e-6);
        let tr_l = display_to_physical(800, 0, 800, 400, ScreenOrientation::LandscapeLeft);
        assert!(tr_l.0.abs() < 1e-6 && tr_l.1.abs() < 1e-6);
    }

    #[test]
    fn rtcp_state_tracks_wrap_and_sender_report() {
        let mut rtcp = RtcpState::new();
        rtcp.on_rtp(65534);
        rtcp.on_rtp(65535);
        rtcp.on_rtp(2);
        rtcp.on_rtp(1); // out of order, must not regress max_seq
        rtcp.on_frame();
        rtcp.on_sender_report(dsp::SenderReport {
            ssrc: 0x1234,
            ntp_middle: 0xabcd_ef01,
        });
        let (_, frames, rel_seq) = rtcp.rctl_metrics();
        assert_eq!(frames, 1);
        assert_eq!(rel_seq, 4);
        let blocks = rtcp.report_blocks(0x1234);
        assert_eq!(blocks[0].highest_seq, (1 << 16) | 2);
        assert_eq!(blocks[0].lsr, 0xabcd_ef01);
        assert_eq!(rtcp.next_fir(), 1);
        assert_eq!(rtcp.next_fir(), 2);
    }

    #[test]
    fn setup_error_classifies_common_apple_failures() {
        // 提示文字随语言变化，两种语言都要断言（CI 机器是英文区域）
        use crate::i18n::REQUEST_EN;
        let zh = |e: &str| REQUEST_EN.sync_scope(false, || setup_error(e.into()));
        let en = |e: &str| REQUEST_EN.sync_scope(true, || setup_error(e.into()));
        assert!(zh("MediaInUse").contains("Xcode") && en("MediaInUse").contains("Xcode"));
        assert!(zh("GetProhibited").contains("锁屏") && en("GetProhibited").contains("locked"));
        assert!(
            zh("DeveloperMode disabled").contains("开发者模式")
                && en("DeveloperMode disabled").contains("Developer Mode")
        );
        assert!(zh("InvalidHostID").contains("信任") && en("InvalidHostID").contains("Trust"));
        assert!(
            zh("usbmuxd connect failed").contains("usbmuxd")
                && en("usbmuxd connect failed").contains("usbmuxd")
        );
    }
}
