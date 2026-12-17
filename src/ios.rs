//! Optional USB backend. Only devices found by our local scanner are addressable.
use crate::{
    AppState,
    adb::{Device, DeviceKind},
    control::Ctl,
    mirror::{self, Cmd, Mirror, Source, SourceCtx},
};
pub(crate) mod apps;
mod client;
mod cmio;
mod core;
mod ddi;
pub(crate) mod files;
mod input;
pub(crate) mod logs;
pub(crate) mod setup;
pub(crate) mod sidecar;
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
    sidecar: std::sync::OnceLock<Arc<sidecar::Sidecar>>,
}
impl Hub {
    pub(super) fn init_sidecar(&self, data_dir: &std::path::Path) {
        let _ = self.sidecar.set(Arc::new(sidecar::Sidecar::new(data_dir)));
    }
    fn sidecar(&self) -> Option<Arc<sidecar::Sidecar>> {
        self.sidecar.get().cloned()
    }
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
    state.mirrors.ios.init_sidecar(&state.cfg.data_dir);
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
    link.core.gesture(a, b, ms).await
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
            } if matches!(*code, 3 | 24 | 25 | 26) || input::android_key_to_hid(*code).is_some() => {
                Ok(())
            }
            Ctl::Clipboard { text, .. } | Ctl::Text { text } if text.len() <= 65536 => Ok(()),
            Ctl::GetClipboard => Ok(()),
            Ctl::Cmd { name } if matches!(name.as_str(), "rotate" | "reset_video") => Ok(()),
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

enum VideoSource {
    Display(Box<core::Media>),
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
            Self::Display(_) => "hev1.1.6.L93.B0",
            Self::Cmio { codec, .. } => codec,
            Self::Images(_) => "image",
        }
    }
    async fn stop(self) {
        match self {
            Self::Display(mut media) => media.stop().await,
            Self::Cmio { stream, .. } => stream.stop().await,
            Self::Images(_) => {}
        }
    }
}

async fn open_video(
    link: &Bridge,
    total_ios: usize,
    opts: &crate::mirror::StreamOpts,
) -> Result<VideoSource> {
    let mode = std::env::var("DROIDBRIDGE_IOS_VIDEO").unwrap_or_else(|_| "auto".into());
    let order = core::video_order(
        link.major,
        &mode,
        cmio::supported() && !link.wireless,
        false,
    );
    if order.is_empty() {
        return Err(format!("Unsupported DROIDBRIDGE_IOS_VIDEO={mode} on this host"));
    }
    let mut last_err = String::from("No iOS video source available");
    for kind in order {
        match kind {
            core::VideoKind::Sidecar => continue,
            core::VideoKind::Display => {
                if !link.core.services().display {
                    last_err = "DDI service unavailable: com.apple.coredevice.displayservice".into();
                    continue;
                }
                match link.core.display_media().await {
                    Ok(media) => return Ok(VideoSource::Display(Box::new(media))),
                    Err(e) => {
                        tracing::warn!("iOS DisplayService unavailable: {e}");
                        last_err = e;
                    }
                }
            }
            core::VideoKind::Cmio => {
                match cmio::Stream::start(&link.udid, &link.model, total_ios, opts).await {
                    Ok(mut stream) => {
                        match timeout(Duration::from_secs(6), stream.recv()).await {
                            Ok(Ok(frame)) => {
                                let codec = frame.codec.clone();
                                return Ok(VideoSource::Cmio {
                                    stream,
                                    first: Some(frame),
                                    codec,
                                });
                            }
                            Ok(Err(e)) => {
                                tracing::warn!("iOS CoreMediaIO failed before first frame: {e}");
                                stream.stop().await;
                                last_err = e;
                            }
                            Err(_) => {
                                tracing::warn!("iOS CoreMediaIO timed out waiting for first frame");
                                stream.stop().await;
                                last_err = "macOS CoreMediaIO timed out waiting for first frame".into();
                            }
                        }
                    }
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

async fn video(m: &Mirror, link: &Bridge, source: &mut Option<VideoSource>, fps: u32) -> Result<()> {
    let start = Instant::now();
    let codec = source
        .as_ref()
        .map(|s| s.codec().to_string())
        .unwrap_or_else(|| "image".into());
    let config = json!({"codec": codec});
    publish(m, start, 1, config.to_string().as_bytes());
    match source.as_mut() {
        Some(VideoSource::Display(media)) => {
            let result = link.core.stream(m, media).await;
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
    let mut tick = tokio::time::interval(Duration::from_millis(1000 / fps.clamp(1, 10) as u64));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last = (0, 0);
    loop {
        tick.tick().await;
        let (image, size) = capture.next(&link.core).await?;
        if size != last {
            m.publish_session(size.0, size.1);
            last = size;
        }
        publish(m, start, 2, &image);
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
            Cmd::Ctl(Ctl::Cmd { name }) if name == "rotate" => {
                input::rotate(&link.core, true).await.map(|_| ())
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
                let p = (x as f64 / w.max(1) as f64, y as f64 / h.max(1) as f64);
                match fingers.update(id, action, p) {
                    Ok(report) if !report.is_empty() => link.core.contacts(&report).await,
                    Ok(_) => Ok(()),
                    Err(e) => Err(e),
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

fn norm_u16(v: f64) -> u16 {
    (65535.0 * v.clamp(0.0, 1.0)).round() as u16
}

fn touch_json(kind: &str, x: u16, y: u16) -> Vec<u8> {
    json!({"type": kind, "x": x, "y": y})
        .to_string()
        .into_bytes()
}

struct SidecarCodec {
    codec: String,
    description: String,
    rotation: i64,
    width: u32,
    height: u32,
}

async fn wait_sidecar_codec(port: u16) -> Result<SidecarCodec> {
    for _ in 0..100 {
        match client::request(port, "GET", "/codec", &[], Duration::from_secs(8)).await {
            Ok(r) if r.status == 200 => {
                if let Ok(v) = serde_json::from_slice::<Value>(&r.body) {
                    let codec = v
                        .get("codec")
                        .and_then(Value::as_str)
                        .unwrap_or("avc1.42001f")
                        .to_string();
                    let description = v
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let disp = v.get("display");
                    let rotation = disp
                        .and_then(|d| d.get("rotation"))
                        .or_else(|| v.get("rotation"))
                        .and_then(Value::as_i64)
                        .map(|n| n.rem_euclid(360))
                        .unwrap_or(0);
                    let width = disp
                        .and_then(|d| d.get("width"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32;
                    let height = disp
                        .and_then(|d| d.get("height"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as u32;
                    return Ok(SidecarCodec {
                        codec,
                        description,
                        rotation,
                        width,
                        height,
                    });
                }
            }
            Ok(_) => {}
            Err(e) => tracing::debug!("ios sidecar /codec not ready: {e}"),
        }
        sleep(Duration::from_millis(200)).await;
    }
    Err(tr!(
        "iPhone 没有给出视频参数，请重插数据线后重试",
        "The iPhone did not provide video parameters; reconnect the cable and retry"
    ))
}

async fn pump_sidecar(m: &Mirror, port: u16, initial_codec: &str, initial_desc: &str) -> Result<()> {
    let start = Instant::now();
    let mut cfg = json!({"codec": initial_codec});
    if !initial_desc.is_empty() {
        cfg["description"] = json!(initial_desc);
    }
    publish(m, start, 1, cfg.to_string().as_bytes());

    let mut stream = None;
    for _ in 0..60 {
        match client::Stream::open(port).await {
            Ok((200, Some(s))) => {
                stream = Some(s);
                break;
            }
            Ok((code, _)) => tracing::debug!("ios sidecar /stream.bin HTTP {code}, retrying"),
            Err(e) => tracing::debug!("ios sidecar /stream.bin connect error: {e}"),
        }
        sleep(Duration::from_millis(250)).await;
    }
    let mut stream = stream.ok_or_else(|| {
        tr!(
            "无法连接 iOS 高速视频流，请重试",
            "Could not connect to the iOS video stream; please retry"
        )
    })?;

    let mut acc = Vec::with_capacity(128 * 1024);
    let mut pts: u64 = 0;
    loop {
        match stream.next_chunk().await? {
            Some(chunk) => {
                acc.extend_from_slice(&chunk);
                loop {
                    match client::take_frame(&mut acc)? {
                        Some((4, payload)) => {
                            if let Ok(v) = serde_json::from_slice::<Value>(&payload)
                                && let Some(rot) = v.get("rotation").and_then(Value::as_i64)
                            {
                                let deg = rot.rem_euclid(360);
                                m.broadcast(&mirror::text(
                                    json!({"type": "rotation", "rotation": deg}),
                                ));
                            }
                        }
                        Some((3, payload)) => {
                            use base64::Engine as _;
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&payload);
                            let upd = json!({"codec": initial_codec, "description": b64});
                            publish_pts(m, pts, 1, upd.to_string().as_bytes());
                        }
                        Some((ty, payload)) => {
                            pts += 16_666;
                            let flag = if ty != 1 { 2 } else { 0 };
                            publish_pts(m, pts, flag, &payload);
                        }
                        None => break,
                    }
                }
                if acc.len() > client::MAX_FRAME {
                    acc.clear();
                }
            }
            None => return Err(tr!("iPhone 的画面流已中断", "The iPhone video stream stopped")),
        }
    }
}

async fn sidecar_send_key(port: u16, usages: &[u16]) -> Result<()> {
    let down = json!({"usages": usages}).to_string().into_bytes();
    client::post_json(port, "/key", &down).await?;
    sleep(Duration::from_millis(20)).await;
    let up = json!({"usages": []}).to_string().into_bytes();
    client::post_json(port, "/key", &up).await
}

async fn sidecar_controls(
    m: &Mirror,
    port: u16,
    mut ctl: tokio::sync::mpsc::Receiver<Cmd>,
) -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Vec<u8>)>();
    let move_slot: Arc<Mutex<Option<(u16, u16)>>> = Arc::new(Mutex::new(None));
    let move_queued = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let w_slot = move_slot.clone();
    let w_queued = move_queued.clone();
    let writer = tokio::spawn(async move {
        while let Some((path, body)) = rx.recv().await {
            let body = if path == "/touch" && body.is_empty() {
                w_queued.store(false, std::sync::atomic::Ordering::SeqCst);
                match w_slot.lock().unwrap().take() {
                    Some((x, y)) => touch_json("contact", x, y),
                    None => continue,
                }
            } else {
                body
            };
            if let Err(e) = client::post_json(port, &path, &body).await {
                tracing::debug!("ios sidecar ctl {path}: {e}");
            }
        }
    });

    while let Some(cmd) = ctl.recv().await {
        match cmd {
            Cmd::ResetVideo => {
                let _ = tx.send(("/pli".into(), Vec::new()));
            }
            Cmd::Ctl(Ctl::Cmd { name }) => match name.as_str() {
                "reset_video" => {
                    let _ = tx.send(("/pli".into(), Vec::new()));
                }
                "rotate" => {
                    let _ = tx.send(("/rotate".into(), Vec::new()));
                }
                _ => {}
            },
            Cmd::Ctl(Ctl::Touch {
                action,
                x,
                y,
                w,
                h,
                ..
            }) => {
                let ux = norm_u16(x as f64 / w.max(1) as f64);
                let uy = norm_u16(y as f64 / h.max(1) as f64);
                match action {
                    0 => {
                        let _ = tx.send(("/touch".into(), touch_json("contact", ux, uy)));
                    }
                    2 => {
                        *move_slot.lock().unwrap() = Some((ux, uy));
                        if !move_queued.swap(true, std::sync::atomic::Ordering::SeqCst) {
                            let _ = tx.send(("/touch".into(), Vec::new()));
                        }
                    }
                    1 | 3 => {
                        if let Some((mx, my)) = move_slot.lock().unwrap().take() {
                            let _ = tx.send(("/touch".into(), touch_json("contact", mx, my)));
                        }
                        let _ = tx.send(("/touch".into(), touch_json("release", ux, uy)));
                    }
                    _ => {}
                }
            }
            Cmd::Ctl(Ctl::Scroll { x, y, w, h, hs, vs }) => {
                let cx = (x as f64 / w.max(1) as f64).clamp(0.05, 0.95);
                let cy = (y as f64 / h.max(1) as f64).clamp(0.05, 0.95);
                let dx = (hs as f64 * 0.08).clamp(-0.35, 0.35);
                let dy = (vs as f64 * 0.08).clamp(-0.35, 0.35);
                let ex = (cx + dx).clamp(0.05, 0.95);
                let ey = (cy + dy).clamp(0.05, 0.95);
                let steps = 6;
                for i in 0..=steps {
                    let t = i as f64 / steps as f64;
                    let px = norm_u16(cx + (ex - cx) * t);
                    let py = norm_u16(cy + (ey - cy) * t);
                    let _ = tx.send(("/touch".into(), touch_json("contact", px, py)));
                }
                let _ = tx.send(("/touch".into(), touch_json("release", norm_u16(ex), norm_u16(ey))));
            }
            Cmd::Ctl(Ctl::Key {
                code,
                action: 0,
                meta,
                ..
            }) => {
                let button = match code {
                    3 => Some("home"),
                    24 => Some("volume_up"),
                    25 => Some("volume_down"),
                    26 => Some("lock"),
                    _ => None,
                };
                if let Some(name) = button {
                    let body = json!({"name": name, "state": "press"})
                        .to_string()
                        .into_bytes();
                    let _ = tx.send(("/button".into(), body));
                } else if let Some(usage) = input::android_key_to_hid(code) {
                    let mut usages = input::android_meta_to_hid(meta);
                    usages.push(usage);
                    if let Err(e) = sidecar_send_key(port, &usages).await {
                        m.broadcast(&mirror::text(json!({"type":"log","msg":e})));
                    }
                }
            }
            Cmd::Ctl(Ctl::Text { text }) | Cmd::Ctl(Ctl::Clipboard { text, paste: true, .. }) => {
                if text.chars().all(|c| input::ascii_to_hid(c).is_some()) {
                    for ch in text.chars() {
                        if let Some((shift, usage)) = input::ascii_to_hid(ch) {
                            let usages: Vec<u16> = if shift { vec![225, usage] } else { vec![usage] };
                            if let Err(e) = sidecar_send_key(port, &usages).await {
                                m.broadcast(&mirror::text(json!({"type":"log","msg":e})));
                                break;
                            }
                        }
                    }
                } else {
                    m.broadcast(&mirror::text(json!({
                        "type": "log",
                        "msg": tr!(
                            "高速投屏模式暂仅支持直接输入英文/数字字符",
                            "Direct typing in high-FPS sidecar mode currently supports ASCII characters"
                        )
                    })));
                }
            }
            _ => {}
        }
    }
    drop(tx);
    writer.abort();
    Ok(())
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
    let sidecar = state.mirrors.ios.sidecar();
    let try_sidecar = match &dev_info {
        Ok(dev) => {
            let major = dev
                .product
                .split('.')
                .next()
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(18);
            let can_sidecar = sidecar
                .as_ref()
                .is_some_and(|s| mode == "sidecar" || s.can_try());
            // On macOS, CoreMediaIO may be unavailable in headless SSH/launchd sessions or before
            // Camera permission is granted; probe it first so Sidecar can act as a real fallback.
            let cmio_ready = if cmio::supported() && !dev.wireless && can_sidecar && mode == "auto" {
                let u = mirror.serial[4..].to_string();
                let n = dev.model.clone();
                let total = state.mirrors.ios.devices().len().max(1);
                tokio::task::spawn_blocking(move || cmio::probe(&u, &n, total).is_ok())
                    .await
                    .unwrap_or(false)
            } else {
                cmio::supported() && !dev.wireless
            };
            let order = core::video_order(major, &mode, cmio_ready, can_sidecar);
            order.first() == Some(&core::VideoKind::Sidecar)
        }
        Err(_) => false,
    };

    let mut sidecar_err: Option<String> = None;
    if try_sidecar
        && let (Ok(dev), Some(sc)) = (&dev_info, sidecar.clone())
    {
        let udid = mirror.serial[4..].to_string();
        let started = tokio::select! {
            _ = &mut stop => return Ok(()),
            r = sc.start_session(&udid, dev.wireless) => r,
        };
        match started {
            Ok(sess) => {
                let codec_res = tokio::select! {
                    _ = &mut stop => {
                        sc.stop_session(&sess.session).await;
                        return Ok(());
                    }
                    r = wait_sidecar_codec(sess.port) => r,
                };
                match codec_res {
                    Ok(info) => {
                        mirror.publish_meta(metadata(&mirror, &info.codec));
                        if info.width > 0 && info.height > 0 {
                            mirror.publish_session(info.width, info.height);
                        }
                        let _ = ready.send(Ok(()));
                        if info.rotation != 0 {
                            mirror.broadcast(&mirror::text(
                                json!({"type": "rotation", "rotation": info.rotation}),
                            ));
                        }
                        let result = tokio::select! {
                            _ = &mut stop => Ok(()),
                            _ = mirror::agent_events(mirror.clone(), state) => Ok(()),
                            _ = mirror::idle_ticker(mirror.clone()) => Ok(()),
                            result = sidecar_controls(&mirror, sess.port, ctl) => result,
                            result = pump_sidecar(&mirror, sess.port, &info.codec, &info.description) => result,
                        };
                        sc.stop_session(&sess.session).await;
                        return result;
                    }
                    Err(e) => {
                        sc.stop_session(&sess.session).await;
                        if mode == "sidecar" {
                            let _ = ready.send(Err(e.clone()));
                            return Err(e);
                        }
                        tracing::warn!("iOS sidecar codec failed, falling back to native: {e}");
                        sidecar_err = Some(e);
                    }
                }
            }
            Err(e) => {
                if mode == "sidecar" {
                    let msg = e.msg;
                    let _ = ready.send(Err(msg.clone()));
                    return Err(msg);
                }
                if !e.is_env_missing() {
                    tracing::warn!("iOS sidecar session failed, falling back to native: {}", e.msg);
                    sidecar_err = Some(e.msg);
                } else {
                    tracing::debug!("iOS sidecar unavailable ({}), using native backend", e.code);
                }
            }
        }
    }

    let init = async {
        let total_ios = state.mirrors.ios.devices().len();
        let link = state.mirrors.ios.open(&mirror.serial).await?;
        let source = open_video(&link, total_ios, &opts)
            .await
            .map_err(core::setup_error)?;
        Ok::<_, String>((link, source))
    };
    let start = tokio::select! { _=&mut stop=>return Ok(()), v=init=>v };
    let (link, source) = match start {
        Ok(pair) => pair,
        Err(e) => {
            let msg = if let Some(se) = sidecar_err {
                format!("{se}\n({e})")
            } else {
                e
            };
            let _ = ready.send(Err(msg.clone()));
            return Err(msg);
        }
    };
    mirror.publish_meta(metadata(&mirror, source.codec()));
    let _ = ready.send(Ok(()));
    let hid_gate = if matches!(source, VideoSource::Display(_)) {
        None
    } else {
        input::ensure_hid_gate(&link.core).await
    };
    let mut source = Some(source);
    let result = tokio::select! {
        _=&mut stop=>Ok(()),
        _=mirror::agent_events(mirror.clone(), state)=>Ok(()),
        _=mirror::idle_ticker(mirror.clone())=>Ok(()),
        _=input::watch_clipboard(&link.core, &mirror)=>Ok(()),
        result=controls(&mirror,&link,ctl)=>result,
        result=video(&mirror,&link,&mut source,opts.max_fps)=>result,
    };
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
