//! Optional USB backend. Only devices found by our local scanner are addressable.
use crate::{
    AppState,
    adb::{Device, DeviceKind},
    control::Ctl,
    mirror::{self, Cmd, Mirror, Source, SourceCtx},
};
pub(crate) mod apps;
mod cmio;
mod core;
mod ddi;
pub(crate) mod files;
mod input;
pub(crate) mod logs;
pub(crate) mod setup;
mod transcode;
pub(crate) mod wireless;
use bytes::{BufMut, BytesMut};
use futures_util::{StreamExt, stream};
use idevice::{
    IdeviceService,
    lockdown::LockdownClient,
    provider::UsbmuxdProvider,
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdDevice},
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::{
    sync::Mutex as AsyncMutex,
    time::{sleep, timeout},
};

type Result<T> = std::result::Result<T, String>;
type Point = (f64, f64);
const LIMIT: usize = 24 * 1024 * 1024;
const OFFLINE: &str = "iOS USB device unavailable. Unlock the phone and trust this computer.";

pub fn matches(s: &str) -> bool {
    s.starts_with("ios:")
}

/// On macOS, run the OS main thread's `CFRunLoop` so CoreMediaIO / AVFoundation receive
/// asynchronous iOS USB screen-capture arrivals in the headless `droidbridge` server.
#[cfg(target_os = "macos")]
pub fn run_main_loop() {
    cmio::run_main_loop();
}

/// Wake and stop the macOS main `CFRunLoop` started by [`run_main_loop`].
#[cfg(target_os = "macos")]
pub fn stop_main_loop() {
    cmio::stop_main_loop();
}
fn valid_id(s: &str) -> bool {
    (8..=64).contains(&s.len())
        && s.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
        && !s.starts_with('-')
}
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn parse_device(v: &Value) -> Option<Device> {
    let id = v["UniqueDeviceID"]
        .as_str()
        .or_else(|| v["Identifier"].as_str())?;
    let conn = v["ConnectionType"].as_str()?;
    let wireless = match conn {
        "USB" => false,
        "Network" => true,
        _ => return None,
    };
    if !valid_id(id) || !matches!(v["DeviceClass"].as_str(), Some("iPhone" | "iPad")) {
        return None;
    }
    let version = v["ProductVersion"].as_str()?;
    let mut parts = version.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    if major < 17 || (major == 17 && minor < 4) {
        return None;
    }
    let serial = format!("ios:{id}");
    Some(Device {
        serial: serial.clone(),
        uid: serial,
        state: "device".into(),
        wireless,
        also: vec![],
        model: v["DeviceName"]
            .as_str()
            .or_else(|| v["ProductType"].as_str())
            .unwrap_or("iPhone")
            .into(),
        product: version.into(),
        device: "coredevice".into(),
        kind: DeviceKind::Ios,
        transport_id: String::new(),
    })
}

#[derive(Default)]
pub struct Hub {
    inventory: Mutex<Vec<Device>>,
    slots: Mutex<HashMap<String, Arc<AsyncMutex<Weak<Bridge>>>>>,
}
impl Hub {
    pub fn devices(&self) -> Vec<Device> {
        self.inventory.lock().unwrap().clone()
    }
    fn find(&self, s: &str) -> Result<Device> {
        self.inventory
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.serial == s)
            .cloned()
            .ok_or_else(|| OFFLINE.into())
    }
    fn replace(&self, list: Vec<Device>) {
        let mut inventory = self.inventory.lock().unwrap();
        self.slots.lock().unwrap().retain(|id, _| {
            list.iter().any(|d| {
                &d.serial == id
                    && inventory
                        .iter()
                        .any(|prev| prev.serial == d.serial && prev.transport_id == d.transport_id)
            })
        });
        *inventory = list;
    }
    // Consecutive MCP calls reuse one native session even with no open viewer.
    // Keep a single idle timer per device and release it when USB disconnects.
    async fn agent(&self, serial: &str) -> Result<Arc<Bridge>> {
        let link = self.open(serial).await?;
        let mut guard = link.last_call.lock().unwrap();
        if guard.replace(Instant::now()).is_none() {
            let active = link.clone();
            let slot = self.slots.lock().unwrap().get(serial).map(Arc::downgrade);
            tokio::spawn(async move {
                loop {
                    sleep(Duration::from_secs(5)).await;
                    let mut last = active.last_call.lock().unwrap();
                    if slot.as_ref().and_then(Weak::upgrade).is_none()
                        || last.is_none_or(|t| t.elapsed() >= Duration::from_secs(15))
                    {
                        *last = None;
                        return;
                    }
                }
            });
        }
        drop(guard);
        Ok(link)
    }
    async fn open(&self, serial: &str) -> Result<Arc<Bridge>> {
        let dev = self.find(serial)?;
        let slot = self
            .slots
            .lock()
            .unwrap()
            .entry(serial.into())
            .or_default()
            .clone();
        let mut link = slot.lock().await;
        if let Some(active) = link.upgrade() {
            return Ok(active);
        }
        let bridge = Arc::new(
            timeout(Duration::from_secs(35), Bridge::launch(&dev))
                .await
                .map_err(err)??,
        );
        *link = Arc::downgrade(&bridge);
        Ok(bridge)
    }
    fn drop_slot(&self, serial: &str) {
        self.slots.lock().unwrap().remove(serial);
    }
    async fn open_with_retry(&self, serial: &str) -> Result<Arc<Bridge>> {
        let mut last = String::new();
        for attempt in 0..6 {
            match self.open(serial).await {
                Ok(link) => return Ok(link),
                Err(e) => {
                    last = e;
                    self.drop_slot(serial);
                    if attempt < 5 {
                        sleep(Duration::from_millis(500)).await;
                    }
                }
            }
        }
        Err(last)
    }
}

fn address() -> UsbmuxdAddr {
    UsbmuxdAddr::from_env_var().unwrap_or_default()
}

// Query lockdown only for newly attached USB/Network devices. The mux device id changes
// across unplug/replug, even when both happen inside one polling interval.
async fn describe(dev: UsbmuxdDevice, old: Option<Device>) -> Option<Device> {
    let conn_str = match dev.connection_type {
        Connection::Usb => "USB",
        Connection::Network(_) => "Network",
        Connection::Unknown(_) => return None,
    };
    let wireless = conn_str == "Network";
    if let Some(cached) = old
        && cached.transport_id == dev.device_id.to_string()
        && cached.wireless == wireless
    {
        return Some(cached);
    }
    let provider = dev.to_provider(address(), "DroidBridge");
    let mut client = LockdownClient::connect(&provider).await.ok()?;
    let info = client.get_value(None, None).await.ok()?;
    let values = info.as_dictionary()?;
    let field = |name: &str| values.get(name).and_then(|v| v.as_string());
    let mut d = parse_device(
        &json!({"Identifier":dev.udid,"ConnectionType":conn_str,"DeviceClass":field("DeviceClass"),
        "ProductVersion":field("ProductVersion"),"DeviceName":field("DeviceName"),"ProductType":field("ProductType")}),
    )?;
    d.transport_id = dev.device_id.to_string();
    Some(d)
}

async fn find_mux_device(udid: &str, preferred_id: Option<&str>) -> Result<UsbmuxdDevice> {
    let mut mux = address().connect(1).await.map_err(err)?;
    let list = mux.get_devices().await.map_err(err)?;
    let mut matches: Vec<UsbmuxdDevice> = list
        .into_iter()
        .filter(|d| {
            d.udid == udid
                && matches!(d.connection_type, Connection::Usb | Connection::Network(_))
        })
        .collect();
    if matches.is_empty() {
        return Err(OFFLINE.into());
    }
    // Prefer exact transport_id if available, otherwise prefer USB over Network.
    if let Some(tid) = preferred_id
        && let Some(pos) = matches.iter().position(|d| d.device_id.to_string() == tid)
    {
        return Ok(matches.swap_remove(pos));
    }
    if let Some(pos) = matches
        .iter()
        .position(|d| d.connection_type == Connection::Usb)
    {
        return Ok(matches.swap_remove(pos));
    }
    Ok(matches.swap_remove(0))
}

pub(super) async fn provider_for(st: &AppState, serial: &str) -> Result<UsbmuxdProvider> {
    let dev = st.mirrors.ios.find(serial)?;
    let udid = serial
        .strip_prefix("ios:")
        .filter(|u| valid_id(u))
        .ok_or(OFFLINE)?;
    let mux_dev = find_mux_device(udid, Some(&dev.transport_id)).await?;
    Ok(mux_dev.to_provider(address(), "DroidBridge"))
}

pub fn start(state: &Arc<AppState>) {
    let mode = std::env::var("DROIDBRIDGE_IOS_MODE").unwrap_or_default();
    if mode == "off" {
        return;
    }
    cmio::init();
    let state = Arc::downgrade(state);
    tokio::spawn(async move {
        loop {
            let Some(st) = state.upgrade() else {
                break;
            };
            let old = st.mirrors.ios.devices();
            drop(st);
            let scan = async {
                let mut mux = address().connect(1).await.ok()?;
                mux.get_devices().await.ok()
            };
            let found = timeout(Duration::from_secs(4), scan)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            let raw_devices: Vec<Device> = stream::iter(found.into_iter().filter(|d| {
                matches!(d.connection_type, Connection::Usb | Connection::Network(_))
                    && valid_id(&d.udid)
            }))
            .map(|dev| {
                let cached = old.iter().find(|d| d.serial[4..] == dev.udid).cloned();
                async move {
                    timeout(Duration::from_secs(4), describe(dev, cached))
                        .await
                        .ok()
                        .flatten()
                }
            })
            .buffered(8)
            .filter_map(|d| async move { d })
            .collect()
            .await;
            let devices = wireless::merge_transports(raw_devices);
            let Some(st) = state.upgrade() else {
                break;
            };
            st.mirrors.ios.replace(devices);
            drop(st);
            sleep(Duration::from_secs(2)).await;
        }
    });
}

struct Bridge {
    udid: String,
    model: String,
    major: u32,
    wireless: bool,
    core: core::Core,
    input: AsyncMutex<()>,
    last_call: Mutex<Option<Instant>>,
}
impl Bridge {
    async fn launch(dev: &Device) -> Result<Self> {
        let udid = dev.serial[4..].to_string();
        let major = dev
            .product
            .split('.')
            .next()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(18);
        let mux_dev = find_mux_device(&udid, Some(&dev.transport_id)).await?;
        let wireless = matches!(mux_dev.connection_type, Connection::Network(_));
        let provider = mux_dev.to_provider(address(), "DroidBridge");
        let core = core::Core::open(&provider)
            .await
            .map_err(core::setup_error)?;
        Ok(Self {
            udid,
            model: dev.model.clone(),
            major,
            wireless,
            core,
            input: AsyncMutex::new(()),
            last_call: Mutex::new(None),
        })
    }
}
pub async fn capture(st: &AppState, s: &str) -> Result<Vec<u8>> {
    st.mirrors.ios.agent(s).await?.core.image().await
}
pub async fn gesture(st: &AppState, s: &str, a: Point, b: Point, ms: u32) -> Result<()> {
    let link = st.mirrors.ios.agent(s).await?;
    let _guard = link.input.lock().await;
    let orient = link
        .core
        .query_orientation()
        .await
        .unwrap_or_else(|_| link.core.orientation());
    let (w, h) = match orient {
        core::ScreenOrientation::LandscapeRight | core::ScreenOrientation::LandscapeLeft => (2, 1),
        _ => (1, 2),
    };
    let pa = core::display_to_physical_norm(a, w, h, orient);
    let pb = core::display_to_physical_norm(b, w, h, orient);
    link.core.gesture(pa, pb, ms).await
}
pub async fn key(st: &AppState, s: &str, code: u32) -> Result<()> {
    let link = st.mirrors.ios.agent(s).await?;
    let _guard = link.input.lock().await;
    link.core.key(code).await
}
pub async fn type_text(st: &AppState, s: &str, text: &str, submit: bool) -> Result<()> {
    let link = st.mirrors.ios.agent(s).await?;
    let _guard = link.input.lock().await;
    if text.len() > 65536 {
        return Err("iOS text too long".into());
    }
    link.core.text(text).await?;
    if submit {
        link.core.key(66).await?;
    }
    Ok(())
}

pub struct IosSource;
impl Source for IosSource {
    fn kind(&self) -> &'static str {
        "ios"
    }
    fn validate(&self, c: &Ctl) -> Result<()> {
        match c {
            Ctl::Touch { w, h, action, .. } if *w > 0 && *h > 0 && *action <= 3 => Ok(()),
            Ctl::Scroll { w, h, .. } if *w > 0 && *h > 0 => Ok(()),
            Ctl::Key {
                code,
                action: 0 | 1,
                ..
            } if matches!(*code, 3 | 4 | 24 | 25 | 26 | 187) || input::android_key_to_hid(*code).is_some() => {
                Ok(())
            }
            Ctl::Clipboard { text, .. } | Ctl::Text { text } if text.len() <= 65536 => Ok(()),
            Ctl::GetClipboard => Ok(()),
            Ctl::Cmd { name }
                if matches!(name.as_str(), "rotate" | "reset_video" | "switch_display") =>
            {
                Ok(())
            }
            _ => Err(tr!("iOS 暂不支持这项操作", "Unsupported iOS control")),
        }
    }
    fn run<'a>(&'a self, ctx: SourceCtx) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(run(ctx))
    }
}

fn publish_pts(m: &Mirror, pts_us: u64, flag: u8, data: &[u8]) {
    let mut frame = BytesMut::with_capacity(9 + data.len());
    frame.put_u8(flag);
    frame.put_u64(pts_us);
    frame.extend_from_slice(data);
    m.publish_video(frame.freeze(), flag == 1, flag == 2);
}

fn publish(m: &Mirror, origin: Instant, flag: u8, data: &[u8]) {
    publish_pts(m, origin.elapsed().as_micros() as u64, flag, data);
}

fn should_transcode_hevc(opts: &crate::mirror::StreamOpts) -> bool {
    !opts.hevc
        || std::env::var("DROIDBRIDGE_IOS_HEVC_TRANSCODE")
            .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

enum VideoSource {
    Display {
        media: Box<core::Media>,
        transcode: bool,
    },
    Cmio {
        stream: cmio::Stream,
        first: Option<cmio::Frame>,
        codec: String,
    },
    Images(Box<core::Capture>),
}
impl VideoSource {
    fn codec(&self) -> &str {
        match self {
            Self::Display { transcode, .. } => {
                if *transcode {
                    transcode::FALLBACK_AVC_CODEC
                } else {
                    "hev1.1.6.L93.B0"
                }
            }
            Self::Cmio { codec, .. } => codec,
            Self::Images(_) => "image",
        }
    }
    fn config_json(&self) -> Value {
        match self {
            Self::Display {
                transcode: true, ..
            } => json!({"codec": self.codec(), "transcoded": true}),
            _ => json!({"codec": self.codec()}),
        }
    }
    async fn stop(self) {
        match self {
            Self::Display { mut media, .. } => media.stop().await,
            Self::Cmio { stream, .. } => stream.stop().await,
            Self::Images(_) => {}
        }
    }
}

async fn try_start_cmio(
    udid: &str,
    model: &str,
    total_ios: usize,
    opts: &crate::mirror::StreamOpts,
) -> Result<VideoSource> {
    let mut stream = cmio::Stream::start(udid, model, total_ios, opts).await?;
    match timeout(Duration::from_secs(10), stream.recv()).await {
        Ok(Ok(frame)) => {
            let codec = frame.codec.clone();
            Ok(VideoSource::Cmio {
                stream,
                first: Some(frame),
                codec,
            })
        }
        Ok(Err(e)) => {
            let diag = stream.diag();
            tracing::warn!("iOS CoreMediaIO failed before first frame: {e} ({diag})");
            stream.stop().await;
            Err(e)
        }
        Err(_) => {
            let diag = stream.diag();
            tracing::warn!("iOS CoreMediaIO timed out waiting for first frame ({diag})");
            stream.stop().await;
            Err(format!("macOS CoreMediaIO timed out waiting for first frame ({diag})"))
        }
    }
}

async fn open_video(
    link: &Bridge,
    total_ios: usize,
    opts: &crate::mirror::StreamOpts,
    skip_cmio: bool,
) -> Result<VideoSource> {
    let mode = std::env::var("DROIDBRIDGE_IOS_VIDEO").unwrap_or_else(|_| "auto".into());
    let order = core::video_order(
        link.major,
        &mode,
        cmio::supported() && !link.wireless && !skip_cmio,
    );
    if order.is_empty() {
        return Err(format!("Unsupported DROIDBRIDGE_IOS_VIDEO={mode} on this host"));
    }
    let mut last_err = String::from("No iOS video source available");
    for kind in order {
        match kind {
            core::VideoKind::Display => {
                if !link.core.services().display {
                    last_err = "DDI service unavailable: com.apple.coredevice.displayservice".into();
                    continue;
                }
                match link.core.display_media().await {
                    Ok(media) => {
                        return Ok(VideoSource::Display {
                            media: Box::new(media),
                            transcode: should_transcode_hevc(opts),
                        });
                    }
                    Err(e) => {
                        tracing::warn!("iOS DisplayService unavailable: {e}");
                        last_err = e;
                    }
                }
            }
            core::VideoKind::Cmio => {
                match try_start_cmio(&link.udid, &link.model, total_ios, opts).await {
                    Ok(src) => return Ok(src),
                    Err(e) => {
                        tracing::warn!("iOS CoreMediaIO unavailable: {e}");
                        last_err = e;
                    }
                }
            }
            core::VideoKind::Images => match link.core.capture().await {
                Ok(capture) => return Ok(VideoSource::Images(Box::new(capture))),
                Err(e) => last_err = e,
            },
        }
    }
    Err(last_err)
}

async fn pump_cmio(
    m: &Mirror,
    link: &Bridge,
    stream: &mut cmio::Stream,
    first: Option<cmio::Frame>,
    initial_codec: &str,
) -> Result<()> {
    let mut reset = link.core.subscribe_reset();
    let mut cur_codec = initial_codec.to_string();
    let mut last_size = (0u32, 0u32);
    let mut emit = |f: cmio::Frame| {
        if f.codec != cur_codec {
            cur_codec = f.codec.clone();
            m.publish_meta(metadata(m, &cur_codec));
            let cfg = json!({"codec": cur_codec});
            publish_pts(m, f.pts_us, 1, cfg.to_string().as_bytes());
        }
        let sz = (f.width, f.height);
        if sz != last_size && sz.0 > 0 && sz.1 > 0 {
            m.publish_session(sz.0, sz.1);
            last_size = sz;
        }
        publish_pts(m, f.pts_us, if f.key { 2 } else { 0 }, &f.data);
    };
    if let Some(frame) = first {
        emit(frame);
    }
    loop {
        tokio::select! {
            ev = reset.changed() => {
                if ev.is_err() { break; }
                stream.request_keyframe();
            }
            frame = stream.recv() => {
                emit(frame?);
            }
        }
    }
    Ok(())
}

async fn video(
    m: &Mirror,
    link: &Bridge,
    source: &mut Option<VideoSource>,
    opts: &crate::mirror::StreamOpts,
) -> Result<()> {
    let start = Instant::now();
    let mut last_auto_switch = Instant::now() - Duration::from_secs(30);
    loop {
        let config = source
            .as_ref()
            .map(|s| s.config_json())
            .unwrap_or_else(|| json!({"codec": "image"}));
        publish(m, start, 1, config.to_string().as_bytes());
        match source.as_mut() {
            Some(VideoSource::Display { media, transcode }) => {
                let tc = (*transcode).then_some(core::TranscodeOpts {
                    bit_rate: opts.bit_rate,
                    max_fps: opts.max_fps,
                });
                let result = link.core.stream(m, media, tc).await;
                let auto_switch = result.as_ref().is_err_and(|e| e == "display_inactive")
                    && last_auto_switch.elapsed() >= Duration::from_secs(8);
                if auto_switch {
                    last_auto_switch = Instant::now();
                    let id = link.core.switch_display();
                    *link.core.touch.lock().await = None;
                    *link.core.buttons.lock().await = None;
                    tracing::info!("Auto-switched iOS display to Display {id}");
                }
                if auto_switch || result.as_ref().is_err_and(|e| e == "display_switched") {
                    if let Some(old) = source.take() {
                        old.stop().await;
                    }
                    match link.core.display_media().await {
                        Ok(next_media) => {
                            let next = VideoSource::Display {
                                media: Box::new(next_media),
                                transcode: should_transcode_hevc(opts),
                            };
                            m.publish_meta(metadata(m, next.codec()));
                            *source = Some(next);
                            continue;
                        }
                        Err(e) => {
                            tracing::warn!("Display switch failed: {e}");
                            if auto_switch {
                                link.core.switch_display();
                            }
                        }
                    }
                }
                if result.is_ok() || !link.core.services().capture {
                    return result;
                }
                tracing::warn!("Display stream failed, switching to screenshots: {result:?}");
                if let Some(old) = source.take() {
                    old.stop().await;
                }
                *source = Some(VideoSource::Images(Box::new(link.core.capture().await?)));
                m.publish_meta(metadata(m, "image"));
                publish(m, start, 1, br#"{"codec":"image"}"#);
            }
            Some(VideoSource::Cmio {
                stream,
                first,
                codec,
            }) => {
                let first = first.take();
                let init_codec = codec.clone();
                let result = pump_cmio(m, link, stream, first, &init_codec).await;
                if result.is_ok() || !link.core.services().capture {
                    return result;
                }
                tracing::warn!("CoreMediaIO stream failed, switching to screenshots: {result:?}");
                if let Some(old) = source.take() {
                    old.stop().await;
                }
                *source = Some(VideoSource::Images(Box::new(link.core.capture().await?)));
                m.publish_meta(metadata(m, "image"));
                publish(m, start, 1, br#"{"codec":"image"}"#);
            }
            Some(VideoSource::Images(_)) => {}
            None => return Err("iOS video source closed".into()),
        }
        let Some(VideoSource::Images(capture)) = source.as_mut() else {
            unreachable!()
        };
        // One request in flight, shared by all viewers.
        let mut tick =
            tokio::time::interval(Duration::from_millis(1000 / opts.max_fps.clamp(1, 10) as u64));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last = (0, 0);
        let mut last_upgrade = Instant::now();
        let can_display = link.core.services().display;
        loop {
            tick.tick().await;
            let (image, size) = capture.next(&link.core).await?;
            if size != last {
                m.publish_session(size.0, size.1);
                last = size;
            }
            publish(m, start, 2, &image);
            // 降级到截图模式后，每 10 秒尝试自动恢复 60fps DisplayService 视频流
            if can_display && last_upgrade.elapsed() >= Duration::from_secs(10) {
                last_upgrade = Instant::now();
                match link.core.display_media().await {
                    Ok(media) => {
                        tracing::info!("DisplayService recovered, switching back from screenshots to high-FPS stream");
                        let next = VideoSource::Display {
                            media: Box::new(media),
                            transcode: should_transcode_hevc(opts),
                        };
                        m.publish_meta(metadata(m, next.codec()));
                        *source = Some(next);
                        break;
                    }
                    Err(e) => {
                        tracing::debug!("DisplayService retry failed, staying in screenshots: {e}");
                    }
                }
            }
        }
    }
}

async fn controls(
    m: &Mirror,
    link: &Bridge,
    mut ctl: tokio::sync::mpsc::Receiver<Cmd>,
) -> Result<()> {
    let mut fingers = core::Fingers::default();
    while let Some(cmd) = ctl.recv().await {
        let _guard = link.input.lock().await;
        let result = match cmd {
            Cmd::ResetVideo => {
                link.core.reset();
                Ok(())
            }
            Cmd::Ctl(Ctl::Text { text }) => input::type_smart(&link.core, &text).await,
            Cmd::Ctl(Ctl::Clipboard { text, paste, .. }) => {
                if paste {
                    link.core.text(&text).await
                } else {
                    let mut board: idevice::core_device::PasteboardServiceClient<
                        Box<dyn idevice::ReadWrite>,
                    > = link.core.service().await?;
                    board
                        .set_text(&text, idevice::core_device::GENERAL_PASTEBOARD)
                        .await
                        .map_err(err)
                }
            }
            Cmd::Ctl(Ctl::GetClipboard) => match input::get_clipboard(&link.core).await {
                Ok(Some(text)) => {
                    m.broadcast(&mirror::text(json!({"type":"clipboard","text":text})));
                    Ok(())
                }
                Ok(None) => Ok(()),
                Err(e) => Err(e),
            },
            Cmd::Ctl(Ctl::Key {
                code,
                action: 0,
                meta,
                ..
            }) => input::send_key(&link.core, code, meta).await,
            Cmd::Ctl(Ctl::Scroll { x, y, w, h, hs, vs }) => {
                input::scroll(&link.core, x, y, w, h, hs, vs).await
            }
            Cmd::Ctl(Ctl::Cmd { name }) if name == "switch_display" => {
                let id = link.core.switch_display();
                *link.core.touch.lock().await = None;
                *link.core.buttons.lock().await = None;
                let label = if id == 1 {
                    tr!("已切换至外屏 (Display 1)", "Switched to outer display (Display 1)")
                } else {
                    tr!("已切换至内屏 (Display 2)", "Switched to inner display (Display 2)")
                };
                m.broadcast(&mirror::text(json!({ "type": "notice", "msg": label })));
                Ok(())
            }
            Cmd::Ctl(Ctl::Cmd { name }) if name == "rotate" => {
                match input::rotate(&link.core, true).await {
                    Ok((_, locked)) => {
                        if locked {
                            m.broadcast(&mirror::text(json!({
                                "type": "notice",
                                "msg": tr!(
                                    "iPhone 已开启「竖屏方向锁定」，画面可能不会跟随旋转；可在手机控制中心关闭后重试",
                                    "Portrait Orientation Lock is enabled on this iPhone; turn it off in Control Center to rotate"
                                )
                            })));
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            Cmd::Ctl(Ctl::Cmd { name }) if name == "reset_video" => {
                link.core.reset();
                Ok(())
            }
            Cmd::Ctl(Ctl::Touch {
                action,
                id,
                x,
                y,
                w,
                h,
                ..
            }) => {
                let disp = link.core.display_id();
                if disp != 1 {
                    let nx = (x as f64 / w.max(1) as f64).clamp(0.0, 1.0);
                    let ny = (y as f64 / h.max(1) as f64).clamp(0.0, 1.0);
                    link.core
                        .touch_display(action, nx, ny, disp as u64)
                        .await
                } else {
                    let mut orient = link.core.orientation();
                let frame_landscape = w > h;
                let orient_landscape = matches!(
                    orient,
                    core::ScreenOrientation::LandscapeRight
                        | core::ScreenOrientation::LandscapeLeft
                );
                if action == 0 && frame_landscape != orient_landscape {
                    if let Ok(fresh) = link.core.query_orientation().await {
                        orient = fresh;
                    }
                }
                    let p = core::display_to_physical(x, y, w, h, orient);
                    match fingers.update(id, action, p) {
                        Ok(report) if !report.is_empty() => link.core.contacts(&report).await,
                        Ok(_) => Ok(()),
                        Err(e) => Err(e),
                    }
                }
            }
            _ => Ok(()),
        };
        if let Err(e) = result {
            m.broadcast(&mirror::text(json!({"type":"log","msg":e})));
        }
    }
    Ok(())
}

fn metadata(m: &Mirror, codec: &str) -> Value {
    json!({"type":"meta","serial":m.serial,"kind":"ios","codec":codec,"audio":false})
}

async fn run(ctx: SourceCtx) -> Result<()> {
    let SourceCtx {
        state,
        mirror,
        opts,
        ready,
        mut stop,
        ctl,
    } = ctx;

    let mode = std::env::var("DROIDBRIDGE_IOS_VIDEO").unwrap_or_else(|_| "auto".into());
    let dev_info = state.mirrors.ios.find(&mirror.serial);

    let init = async {
        let total_ios = state.mirrors.ios.devices().len();
        // On macOS USB devices, starting CoreMediaIO causes iOSScreenCaptureAssistant
        // to switch the iPhone USB configuration (Valeria), which briefly resets usbmuxd.
        // Start CMIO before opening CoreDeviceProxy so the HID/control tunnel is not torn down.
        let cmio_first = match &dev_info {
            Ok(dev) if cmio::supported() && !dev.wireless => {
                let major = dev
                    .product
                    .split('.')
                    .next()
                    .and_then(|v| v.parse::<u32>().ok())
                    .unwrap_or(18);
                core::video_order(major, &mode, true).first() == Some(&core::VideoKind::Cmio)
            }
            _ => false,
        };
        if cmio_first
            && let Ok(dev) = &dev_info
        {
            let udid = &mirror.serial[4..];
            match try_start_cmio(udid, &dev.model, total_ios, &opts).await {
                Ok(src) => {
                    state.mirrors.ios.drop_slot(&mirror.serial);
                    let link = match state.mirrors.ios.open_with_retry(&mirror.serial).await {
                        Ok(l) => l,
                        Err(e) => {
                            src.stop().await;
                            return Err(e);
                        }
                    };
                    return Ok::<_, String>((link, src));
                }
                Err(e) => {
                    tracing::warn!("iOS CoreMediaIO unavailable: {e}");
                    if mode == "cmio" {
                        return Err(e);
                    }
                    state.mirrors.ios.drop_slot(&mirror.serial);
                }
            }
        }
        let link = state.mirrors.ios.open_with_retry(&mirror.serial).await?;
        let source = open_video(&link, total_ios, &opts, cmio_first)
            .await
            .map_err(core::setup_error)?;
        Ok::<_, String>((link, source))
    };
    let start = tokio::select! { _=&mut stop=>return Ok(()), v=init=>v };
    let (link, source) = match start {
        Ok(pair) => pair,
        Err(e) => {
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    };
    mirror.publish_meta(metadata(&mirror, source.codec()));
    let _ = ready.send(Ok(()));
    let hid_gate = if matches!(source, VideoSource::Display { .. }) {
        None
    } else {
        input::ensure_hid_gate(&link.core, link.major).await
    };
    let mut source = Some(source);
    let result = tokio::select! {
        _=&mut stop=>Ok(()),
        _=mirror::agent_events(mirror.clone(), state)=>Ok(()),
        _=mirror::idle_ticker(mirror.clone())=>Ok(()),
        _=input::watch_clipboard(&link.core, &mirror)=>Ok(()),
        _=input::watch_orientation(&link.core, &mirror)=>Ok(()),
        _=input::watch_fold_display(&link.core, &mirror)=>Ok(()),
        result=controls(&mirror,&link,ctl)=>result,
        result=video(&mirror,&link,&mut source,&opts)=>result,
    };
    link.core.close_keyboard().await;
    if let Some(gate) = hid_gate {
        gate.stop().await;
    }
    if let Some(active) = source {
        active.stop().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inventory_is_usb_only_and_selects_backend() {
        let mut v = json!({"DeviceClass":"iPhone","ConnectionType":"USB","UniqueDeviceID":"00008030-123456789ABCDEF0","ProductVersion":"27.1"});
        let d = parse_device(&v).unwrap();
        assert_eq!(d.device, "coredevice");
        assert_eq!(serde_json::to_value(&d).unwrap()["kind"], "ios");
        for version in ["17.4", "18.0", "26.6", "27.2"] {
            v["ProductVersion"] = json!(version);
            assert_eq!(parse_device(&v).unwrap().device, "coredevice");
        }
        v["ProductVersion"] = json!("17.3");
        assert!(parse_device(&v).is_none());
        v["ProductVersion"] = json!("16.7");
        assert!(parse_device(&v).is_none());
        v["ProductVersion"] = json!("26.6");
        v["ConnectionType"] = json!("Network");
        assert!(parse_device(&v).unwrap().wireless);
        v["ConnectionType"] = json!("Unknown");
        assert!(parse_device(&v).is_none());
        v["ConnectionType"] = json!("USB");
        v["UniqueDeviceID"] = json!("../not-a-device");
        assert!(parse_device(&v).is_none());
    }
}
