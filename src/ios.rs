//! Optional USB backend. Only devices found by our local scanner are addressable.
use crate::{
    AppState,
    adb::{Device, DeviceKind},
    control::Ctl,
    mirror::{self, Cmd, Mirror, Source, SourceCtx},
};
mod core;
mod ddi;
pub(crate) mod setup;
use bytes::{BufMut, BytesMut};
use futures_util::{StreamExt, stream};
use idevice::{
    IdeviceService,
    lockdown::LockdownClient,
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
    if !valid_id(id)
        || v["ConnectionType"] != "USB"
        || !matches!(v["DeviceClass"].as_str(), Some("iPhone" | "iPad"))
    {
        return None;
    }
    let version = v["ProductVersion"].as_str()?;
    let major = version.split('.').next()?.parse::<u32>().ok()?;
    if major < 18 {
        return None;
    }
    let serial = format!("ios:{id}");
    Some(Device {
        serial: serial.clone(),
        uid: serial,
        state: "device".into(),
        wireless: false,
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
}

fn address() -> UsbmuxdAddr {
    UsbmuxdAddr::from_env_var().unwrap_or_default()
}

// Query lockdown only for newly attached USB devices. The mux device id changes
// across unplug/replug, even when both happen inside one polling interval.
async fn describe(dev: UsbmuxdDevice, old: Option<Device>) -> Option<Device> {
    if let Some(cached) = old
        && cached.transport_id == dev.device_id.to_string()
    {
        return Some(cached);
    }
    let provider = dev.to_provider(address(), "DroidBridge");
    let mut client = LockdownClient::connect(&provider).await.ok()?;
    let info = client.get_value(None, None).await.ok()?;
    let values = info.as_dictionary()?;
    let field = |name: &str| values.get(name).and_then(|v| v.as_string());
    let mut d = parse_device(
        &json!({"Identifier":dev.udid,"ConnectionType":"USB","DeviceClass":field("DeviceClass"),
        "ProductVersion":field("ProductVersion"),"DeviceName":field("DeviceName"),"ProductType":field("ProductType")}),
    )?;
    d.transport_id = dev.device_id.to_string();
    Some(d)
}

pub fn start(state: &Arc<AppState>) {
    let mode = std::env::var("DROIDBRIDGE_IOS_MODE").unwrap_or_default();
    if mode == "off" {
        return;
    }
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
            let devices = stream::iter(
                found
                    .into_iter()
                    .filter(|d| d.connection_type == Connection::Usb && valid_id(&d.udid)),
            )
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
    core: core::Core,
    input: AsyncMutex<()>,
    last_call: Mutex<Option<Instant>>,
}
impl Bridge {
    async fn launch(dev: &Device) -> Result<Self> {
        let device_id = dev.transport_id.parse().map_err(err)?;
        let provider = UsbmuxdDevice {
            udid: dev.serial[4..].into(),
            device_id,
            connection_type: Connection::Usb,
        }
        .to_provider(address(), "DroidBridge");
        let core = core::Core::open(&provider)
            .await
            .map_err(core::setup_error)?;
        Ok(Self {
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
            Ctl::Key {
                code: 3 | 24 | 25 | 26 | 66 | 67,
                action: 0 | 1,
                ..
            } => Ok(()),
            Ctl::Clipboard {
                text, paste: true, ..
            }
            | Ctl::Text { text }
                if text.len() <= 65536 =>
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

fn publish(m: &Mirror, origin: Instant, flag: u8, data: &[u8]) {
    let mut frame = BytesMut::with_capacity(9 + data.len());
    frame.put_u8(flag);
    frame.put_u64(origin.elapsed().as_micros() as u64);
    frame.extend_from_slice(data);
    m.publish_video(frame.freeze(), flag == 1, flag == 2);
}

async fn video(m: &Mirror, link: &Bridge, source: &mut core::Source, fps: u32) -> Result<()> {
    let start = Instant::now();
    let config = json!({"codec":source.codec()});
    publish(m, start, 1, config.to_string().as_bytes());
    if let core::Source::Display(media) = source {
        let result = link.core.stream(m, media).await;
        if result.is_ok() || !link.core.services().capture {
            return result;
        }
        tracing::warn!("Display stream failed, switching to screenshots: {result:?}");
        media.stop().await;
        *source = core::Source::Images(Box::new(link.core.capture().await?));
        m.publish_meta(metadata(m, source.codec()));
        publish(m, start, 1, br#"{"codec":"image"}"#);
    }
    let core::Source::Images(capture) = source else {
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
            Cmd::Ctl(Ctl::Text { text } | Ctl::Clipboard { text, .. }) => {
                link.core.text(&text).await
            }
            Cmd::Ctl(Ctl::Key {
                code, action: 0, ..
            }) => link.core.key(code).await,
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

async fn run(ctx: SourceCtx) -> Result<()> {
    let SourceCtx {
        state,
        mirror,
        opts,
        ready,
        mut stop,
        ctl,
    } = ctx;
    let init = async {
        let link = state.mirrors.ios.open(&mirror.serial).await?;
        let source = link.core.source().await.map_err(core::setup_error)?;
        Ok::<_, String>((link, source))
    };
    let start = tokio::select! { _=&mut stop=>return Ok(()), v=init=>v };
    let (link, mut source) = match start {
        Ok(pair) => pair,
        Err(e) => {
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    };
    mirror.publish_meta(metadata(&mirror, source.codec()));
    let _ = ready.send(Ok(()));
    let result = tokio::select! {
        _=&mut stop=>Ok(()),
        _=mirror::agent_events(mirror.clone(), state)=>Ok(()),
        _=mirror::idle_ticker(mirror.clone())=>Ok(()),
        result=controls(&mirror,&link,ctl)=>result,
        result=video(&mirror,&link,&mut source,opts.max_fps)=>result,
    };
    if let core::Source::Display(media) = &mut source {
        media.stop().await;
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
        for version in ["18.0", "26.6", "27.2"] {
            v["ProductVersion"] = json!(version);
            assert_eq!(parse_device(&v).unwrap().device, "coredevice");
        }
        v["ProductVersion"] = json!("16.7");
        assert!(parse_device(&v).is_none());
        v["ProductVersion"] = json!("26.6");
        v["ConnectionType"] = json!("Network");
        assert!(parse_device(&v).is_none());
        v["ConnectionType"] = json!("USB");
        v["UniqueDeviceID"] = json!("../not-a-device");
        assert!(parse_device(&v).is_none());
    }
}
