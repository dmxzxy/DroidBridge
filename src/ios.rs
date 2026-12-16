//! Optional USB backend. Only devices found by our local scanner are addressable.
//! CoreDevice sends HEVC access units. WDA returns standalone compressed screenshots.
use crate::{
    AppState,
    adb::{Device, DeviceKind},
    control::Ctl,
    mirror::{self, Cmd, Mirror, Source, SourceCtx},
};
mod core;
use bytes::{BufMut, BytesMut};
use futures_util::{StreamExt, stream};
use idevice::{
    IdeviceService,
    lockdown::LockdownClient,
    provider::UsbmuxdProvider,
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdDevice},
    wda::WdaClient,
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

fn parse_device(v: &Value, force_wda: bool) -> Option<Device> {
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
        device: if major >= 27 && !force_wda {
            "coredevice"
        } else {
            "wda"
        }
        .into(),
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
        if let Some(active) = link.upgrade()
            && !active.core.as_ref().is_some_and(core::Core::closed)
        {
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
async fn describe(dev: UsbmuxdDevice, old: Option<Device>, force: bool) -> Option<Device> {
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
        force,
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
        let force = mode == "wda";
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
                    timeout(Duration::from_secs(4), describe(dev, cached, force))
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
    provider: UsbmuxdProvider,
    session: Option<String>,
    core: Option<core::Core>,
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
        let (session, core) = if dev.device == "coredevice" {
            let core = core::Core::open(&provider).await.map_err(|e| {
                tr!(
                    "iOS 投屏启动失败，请检查信任、开发者模式和开发者磁盘映像。{e}",
                    "Check trust, Developer Mode and the developer disk image. {e}"
                )
            })?;
            (None, Some(core))
        } else {
            let mut wda = WdaClient::new(&provider).with_timeout(Duration::from_secs(10));
            let id = wda.start_session(None).await.map_err(|e| {
                tr!(
                    "请先在设备启动已签名的 WebDriverAgent（8100 端口）。{e}",
                    "Start signed WebDriverAgent on the phone (port 8100). {e}"
                )
            })?;
            if !valid_id(&id) {
                return Err("Invalid WDA session".into());
            }
            (Some(id), None)
        };
        Ok(Self {
            provider,
            session,
            core,
            input: AsyncMutex::new(()),
            last_call: Mutex::new(None),
        })
    }
    fn wda(&self) -> WdaClient<'_> {
        WdaClient::new(&self.provider).with_timeout(Duration::from_secs(10))
    }
    async fn image(&self) -> Result<Vec<u8>> {
        let bytes = if let Some(core) = &self.core {
            core.image().await?
        } else {
            self.wda()
                .screenshot(self.session.as_deref())
                .await
                .map_err(err)?
        };
        if bytes.len() > LIMIT {
            return Err("iOS screenshot too large".into());
        }
        Ok(bytes)
    }
    async fn gesture(&self, a: Point, b: Point, ms: u32) -> Result<()> {
        if let Some(core) = &self.core {
            return core.gesture(a, b, ms).await;
        }
        let session = self.session.as_deref();
        let client = self.wda();
        let dims = client.window_size(session).await.map_err(err)?;
        let size = |name: &str| {
            dims[name]
                .as_f64()
                .filter(|n| *n >= 1.)
                .ok_or("Invalid WDA window size")
        };
        let (w, h) = (size("width")?, size("height")?);
        let point = |(x, y): Point| {
            (
                (x.clamp(0., 1.) * (w - 1.)).round(),
                (y.clamp(0., 1.) * (h - 1.)).round(),
            )
        };
        let (x, y) = point(a);
        let (u, v) = point(b);
        if (x - u).abs().max((y - v).abs()) < 3. {
            if ms >= 500 {
                client
                    .touch_and_hold(ms as f64 / 1000., Some(x), Some(y), None, session)
                    .await
                    .map_err(err)
            } else {
                client
                    .tap(Some(x), Some(y), None, session)
                    .await
                    .map_err(err)
            }
        } else {
            client
                .swipe(
                    x as i64,
                    y as i64,
                    u as i64,
                    v as i64,
                    ms as f64 / 1000.,
                    session,
                )
                .await
                .map_err(err)
        }
    }
    async fn text(&self, s: &str) -> Result<()> {
        if s.len() > 65536 {
            return Err("iOS text too long".into());
        }
        if let Some(core) = &self.core {
            return core.text(s).await;
        }
        self.wda()
            .send_keys(s, self.session.as_deref())
            .await
            .map_err(err)
    }
    async fn key(&self, key: u32) -> Result<()> {
        if let Some(core) = &self.core {
            return core.key(key).await;
        }
        match key {
            3 => self
                .wda()
                .press_button("home", self.session.as_deref())
                .await
                .map_err(err),
            66 => self.text("\n").await,
            67 => self.text("\u{8}").await,
            _ => Err("WDA supports home, enter and backspace".into()),
        }
    }
}
pub async fn capture(st: &AppState, s: &str) -> Result<Vec<u8>> {
    st.mirrors.ios.agent(s).await?.image().await
}
pub async fn gesture(st: &AppState, s: &str, a: Point, b: Point, ms: u32) -> Result<()> {
    let link = st.mirrors.ios.agent(s).await?;
    let _guard = link.input.lock().await;
    link.gesture(a, b, ms).await
}
pub async fn key(st: &AppState, s: &str, code: u32) -> Result<()> {
    let link = st.mirrors.ios.agent(s).await?;
    let _guard = link.input.lock().await;
    link.key(code).await
}
pub async fn type_text(st: &AppState, s: &str, text: &str, submit: bool) -> Result<()> {
    let link = st.mirrors.ios.agent(s).await?;
    let _guard = link.input.lock().await;
    link.text(text).await?;
    if submit {
        link.key(66).await?;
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

async fn video(m: &Mirror, link: &Bridge, config: Value, fps: u32) -> Result<()> {
    let start = Instant::now();
    publish(m, start, 1, config.to_string().as_bytes());
    if let Some(core) = &link.core {
        return core.stream(m).await;
    }
    // No capture queue: at most one request in flight for the entire mirror.
    let mut tick = tokio::time::interval(Duration::from_millis(1000 / fps.clamp(1, 10) as u64));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last = (0, 0);
    loop {
        tick.tick().await;
        let image = link.image().await?;
        let size = image::ImageReader::new(std::io::Cursor::new(&image))
            .with_guessed_format()
            .map_err(err)?
            .into_dimensions()
            .map_err(err)?;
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
    let mut finger: Option<(i64, Point, Instant)> = None;
    while let Some(cmd) = ctl.recv().await {
        let _guard = link.input.lock().await;
        let result = match cmd {
            Cmd::ResetVideo => {
                if let Some(core) = &link.core {
                    core.reset();
                }
                Ok(())
            }
            Cmd::Ctl(Ctl::Text { text } | Ctl::Clipboard { text, .. }) => link.text(&text).await,
            Cmd::Ctl(Ctl::Key {
                code, action: 0, ..
            }) => link.key(code).await,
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
                if action == 0 && finger.is_none() {
                    finger = Some((id, p, Instant::now()));
                }
                let Some((down, from, at)) = finger else {
                    continue;
                };
                if down != id {
                    continue;
                }
                let end = matches!(action, 1 | 3);
                if end {
                    finger = None;
                }
                if let Some(core) = &link.core {
                    core.contact(end, p).await
                } else if action == 1 {
                    let ms = at.elapsed().as_millis().min(5000) as u32;
                    link.gesture(from, p, ms).await
                } else {
                    Ok(())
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
        let config = if link.session.is_some() {
            json!({"codec":"image"})
        } else {
            json!({"codec":"hev1.1.6.L93.B0"})
        };
        Ok::<_, String>((link, config))
    };
    let start = tokio::select! { _=&mut stop=>return Ok(()), v=init=>v };
    let (link, config) = match start {
        Ok(pair) => pair,
        Err(e) => {
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    };
    mirror.publish_meta(json!({"type":"meta","serial":mirror.serial,"kind":"ios","codec":config["codec"],"audio":false}));
    let _ = ready.send(Ok(()));
    tokio::select! {
        _=&mut stop=>Ok(()),
        _=mirror::agent_events(mirror.clone(), state)=>Ok(()),
        _=mirror::idle_ticker(mirror.clone())=>Ok(()),
        result=controls(&mirror,&link,ctl)=>result,
        result=video(&mirror,&link,config,opts.max_fps)=>result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inventory_is_usb_only_and_selects_backend() {
        let mut v = json!({"DeviceClass":"iPhone","ConnectionType":"USB","UniqueDeviceID":"00008030-123456789ABCDEF0","ProductVersion":"27.1"});
        let d = parse_device(&v, false).unwrap();
        assert_eq!(d.device, "coredevice");
        assert_eq!(serde_json::to_value(&d).unwrap()["kind"], "ios");
        assert_eq!(parse_device(&v, true).unwrap().device, "wda");
        v["ProductVersion"] = json!("16.7");
        assert_eq!(parse_device(&v, false).unwrap().device, "wda");
        v["ConnectionType"] = json!("Network");
        assert!(parse_device(&v, false).is_none());
        v["ConnectionType"] = json!("USB");
        v["UniqueDeviceID"] = json!("../not-a-device");
        assert!(parse_device(&v, false).is_none());
    }
}
