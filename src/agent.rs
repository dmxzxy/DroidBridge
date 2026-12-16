//! AI Agent 的设备操作（MCP 工具在设备所在节点上的实现）。
//!
//! 坐标约定：与 Agent 交换的坐标都是“截图坐标”——screenshot 返回的图片的像素坐标。
//! 截图按固定规则缩小（长边 ≤ 1568、总像素 ≤ 115 万），read_screen 的坐标同样换算到这个尺寸，
//! tap / swipe 收到的坐标再换算回设备像素。
//!
//! 每次操作会通过 `events` 广播给正在投屏这台设备的窗口（显示“AI 操作中”和点击位置）；
//! 用户可以暂停某台设备，暂停后只允许读取类操作。

use crate::{adb, apps, control, hdc, logcat::valid_pkg, perf, util, AppState};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Cursor;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::broadcast;

const AGENT_JAR: &str = "/data/local/tmp/droidbridge-agent.jar";
const UI_XML: &str = "/data/local/tmp/droidbridge-ui.xml";
const MAX_SIDE: f64 = 1568.0;
const MAX_PIXELS: f64 = 1_150_000.0;

#[derive(Default, Clone)]
struct DevState {
    /// 当前方向下的设备屏幕尺寸（像素）
    screen: Option<(u32, u32)>,
    /// 上次 read_screen 的元素中心点（设备像素）和简述，tap {element} 用
    elements: Vec<(i32, i32, String)>,
    paused: bool,
}

pub struct AgentState {
    /// (serial, 事件 JSON)
    pub events: broadcast::Sender<(String, Value)>,
    devs: Mutex<HashMap<String, DevState>>,
    /// 每台设备一把锁：AI 客户端常常并行发多个工具调用，而 uiautomator 同一时间只能有一个
    /// （并发时设备端报 "UiAutomationService already registered" 并崩溃），输入事件也需要按顺序执行
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl Default for AgentState {
    fn default() -> Self {
        Self { events: broadcast::channel(64).0, devs: Mutex::new(HashMap::new()), locks: Mutex::new(HashMap::new()) }
    }
}

impl AgentState {
    fn lock_for(&self, serial: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks.lock().unwrap().entry(serial.to_string()).or_default().clone()
    }
}

impl AgentState {
    fn screen_size(&self, serial: &str) -> Option<(u32, u32)> {
        self.devs.lock().unwrap().get(serial)?.screen
    }
    fn element(&self, serial: &str, index: usize) -> Option<(i32, i32, String)> {
        self.devs.lock().unwrap().get(serial)?.elements.get(index).cloned()
    }
    fn update(&self, serial: &str, f: impl FnOnce(&mut DevState)) {
        f(self.devs.lock().unwrap().entry(serial.to_string()).or_default());
    }
    pub fn paused(&self, serial: &str) -> bool {
        self.devs.lock().unwrap().get(serial).is_some_and(|d| d.paused)
    }
    pub fn set_paused(&self, serial: &str, paused: bool) {
        self.update(serial, |d| d.paused = paused);
        self.emit(serial, json!({"action": if paused { "paused" } else { "resumed" }}));
    }
    fn emit(&self, serial: &str, mut v: Value) {
        v["type"] = json!("agent");
        let _ = self.events.send((serial.to_string(), v));
    }
}

/// 截图坐标与设备像素的比例（≤ 1）
fn scale_for(w: u32, h: u32) -> f64 {
    let (w, h) = (w as f64, h as f64);
    (MAX_SIDE / w.max(h)).min((MAX_PIXELS / (w * h)).sqrt()).min(1.0)
}

fn text(s: impl Into<String>) -> Value {
    json!({"type": "text", "text": s.into()})
}

fn arg_str<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty())
}
fn arg_f64(a: &Value, k: &str) -> Option<f64> {
    a.get(k).and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())))
}

/// 读取类工具（暂停时仍允许；shell 可能被组合滥用，暂停时一并禁止）
fn read_only(tool: &str) -> bool {
    matches!(tool, "screenshot" | "read_screen" | "list_apps" | "logcat" | "perf" | "wait")
}

/// 在设备所在节点执行一个工具，返回 MCP content 数组
pub async fn exec(st: &AppState, tool: &str, args: &Value) -> Result<Vec<Value>, String> {
    // 插件注册的 MCP 工具（名字形如 `<插件id>__<名称>`）：只在插件所在的电脑上执行（SPEC 7.3），
    // 设备用 SPEC 7.1 的标识（由 mcp.rs 解析好后放在 serial 里）
    if tool.contains("__") {
        if !crate::plugins::is_plugin_tool(st, tool) {
            return Err(tr!("未知工具：{tool}", "Unknown tool: {tool}"));
        }
        if let Some(s) = arg_str(args, "serial") {
            if st.agent.paused(s) {
                st.agent.emit(s, json!({"action": "blocked"}));
                return Err(tr!(
                    "用户已暂停 AI 对这台设备的操作。请告知用户，等待用户在 DroidBridge 中点“继续”后再操作。",
                    "The user has paused AI control of this device. Tell the user and wait until they click Resume in DroidBridge."
                ));
            }
        }
        return crate::plugins::mcp_call(st, tool, args).await;
    }
    let serial = arg_str(args, "serial").ok_or_else(|| tr!("缺少设备", "Missing device"))?.to_string();
    let s = serial.as_str();
    if !read_only(tool) && st.agent.paused(s) {
        st.agent.emit(s, json!({"action": "blocked"}));
        return Err(tr!(
            "用户已暂停 AI 对这台设备的操作。请告知用户，等待用户在 DroidBridge 中点“继续”后再操作；读取类工具（screenshot、read_screen 等）仍可使用。",
            "The user has paused AI control of this device. Tell the user and wait until they click Resume in DroidBridge; read-only tools (screenshot, read_screen, …) still work."
        ));
    }
    if tool == "wait" {
        let secs = arg_f64(args, "seconds").unwrap_or(1.0).clamp(0.1, 30.0);
        tokio::time::sleep(Duration::from_secs_f64(secs)).await;
        return Ok(vec![text(tr!("已等待 {secs} 秒", "Waited {secs} s"))]);
    }
    let lock = st.agent.lock_for(s);
    let _guard = match tokio::time::timeout(Duration::from_secs(90), lock.lock()).await {
        Ok(g) => g,
        Err(_) => return Err(tr!("这台设备上还有别的操作在执行，请稍后重试", "Another operation is still running on this device; try again shortly")),
    };
    if !read_only(tool) && st.agent.paused(s) {
        return Err(tr!("用户已暂停 AI 操作", "The user has paused AI control of this device"));
    }
    match tokio::time::timeout(Duration::from_secs(100), run_tool(st, s, &serial, tool, args)).await {
        Ok(r) => r,
        Err(_) => Err(tr!("操作超时（设备没有响应），请检查设备连接后重试", "The operation timed out (the device did not respond); check the connection and retry")),
    }
}

async fn run_tool(st: &AppState, s: &str, serial: &str, tool: &str, args: &Value) -> Result<Vec<Value>, String> {
    let serial = serial.to_string();
    if crate::ios::matches(s) && !matches!(tool, "screenshot" | "tap" | "swipe" | "press_key" | "type_text" | "wait") {
        return Err(tr!("iOS 支持截图、坐标点击、滑动、按键和文字输入", "iOS supports screenshots, coordinate taps, swipes, keys and text"));
    }
    match tool {
        "screenshot" => screenshot(st, s).await,
        "read_screen" => read_screen(st, s).await,
        "tap" => tap(st, s, args).await,
        "swipe" => swipe(st, s, args).await,
        "type_text" => type_text(st, s, args).await,
        "press_key" => press_key(st, s, args).await,
        "launch_app" | "stop_app" => {
            let pkg = arg_str(args, "package").ok_or_else(|| tr!("缺少 package", "Missing package"))?.to_string();
            let action = if tool == "launch_app" { "launch" } else { "stop" };
            let label = if tool == "launch_app" { tr!("启动 {pkg}", "Launch {pkg}") } else { tr!("停止 {pkg}", "Stop {pkg}") };
            st.agent.emit(s, json!({"action": "app", "label": label}));
            let r = apps::action(st, apps::ActionReq { serial: serial.clone(), pkg, action: action.into() }).await?;
            Ok(vec![text(r["msg"].as_str().unwrap_or("OK"))])
        }
        "clear_app_data" => {
            let pkg = arg_str(args, "package").ok_or_else(|| tr!("缺少 package", "Missing package"))?.to_string();
            st.agent.emit(s, json!({"action": "app", "label": tr!("清除 {pkg} 的数据", "Clear data of {pkg}")}));
            let r = apps::action(st, apps::ActionReq { serial: serial.clone(), pkg, action: "clear".into() }).await?;
            Ok(vec![text(r["msg"].as_str().unwrap_or("OK"))])
        }
        // 文件类工具在 MCP 所在电脑上执行，执行前经这里检查暂停并在投屏窗口提示
        "announce" => {
            st.agent.emit(s, json!({"action": "app", "label": arg_str(args, "label").unwrap_or("")}));
            Ok(vec![text("OK")])
        }
        "list_apps" => list_apps(st, s, args).await,
        "logcat" => logcat(st, s, args).await,
        "perf" => {
            st.agent.emit(s, json!({"action": "look", "label": tr!("读取性能数据", "Reading performance")}));
            Ok(vec![text(format_perf(&perf::snapshot(st, s).await?))])
        }
        "shell" => shell(st, s, args).await,
        other => Err(tr!("未知工具：{other}", "Unknown tool: {other}")),
    }
}

// ---------------------------------------------------------------- 读取

async fn capture_bytes(st: &AppState, s: &str) -> Result<Vec<u8>, String> {
    if crate::ios::matches(s) { return crate::ios::capture(st, s).await; }
    if crate::is_harmony(st, s).await {
        return screencap_harmony_bytes(st, s).await;
    }
    adb::run_bytes(&st.cfg.adb, &["-s", s, "exec-out", "screencap", "-p"], Duration::from_secs(20)).await
}

// Bound raw images and scratch buffers even when different devices are captured at once.
// The permit stays with the blocking task if the RPC is cancelled.
static IMAGE_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

async fn process_image<T: Send + 'static>(raw: Vec<u8>, f: impl FnOnce(image::DynamicImage) -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let permit = IMAGE_SLOTS.acquire().await.unwrap();
    let en = crate::i18n::is_en();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let img = image::load_from_memory(&raw).map_err(|e| if en {
            format!("Screenshot failed (the device may be locked or showing a secure screen): {e}")
        } else {
            format!("截图失败（设备可能锁屏或处于安全界面）：{e}")
        })?;
        drop(raw);
        f(img)
    }).await.map_err(|e| e.to_string())?
}

/// 鸿蒙截图：通过 `snapshot_display` 截到设备临时目录再拉回本机
async fn screencap_harmony_bytes(st: &AppState, s: &str) -> Result<Vec<u8>, String> {
    let hdc_path = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
    let id = util::random_scid();
    let dir = st.cfg.data_dir.join("uploads");
    let _ = tokio::fs::create_dir_all(&dir).await;
    let local = dir.join(format!("hshot-{id:08x}.jpeg"));
    let local_s = local.to_string_lossy().into_owned();
    let mut last_err = String::new();
    for ext in ["jpeg", "png"] {
        let remote = format!("/data/local/tmp/droidbridge-shot-{id:08x}.{ext}");
        let snap = hdc::shell(&hdc_path, s, &format!("snapshot_display -f {remote}"), Duration::from_secs(15)).await;
        if let Err(e) = snap {
            last_err = e;
            continue;
        }
        let recv = hdc::file_recv(&hdc_path, s, &remote, &local_s, Duration::from_secs(20)).await;
        let _ = hdc::shell(&hdc_path, s, &format!("rm -f {remote}"), Duration::from_secs(8)).await;
        match recv {
            Ok(()) => {
                let bytes = tokio::fs::read(&local).await.map_err(|e| e.to_string());
                let _ = tokio::fs::remove_file(&local).await;
                if let Ok(b) = bytes {
                    if !b.is_empty() {
                        return Ok(b);
                    }
                }
                last_err = tr!("截图文件为空", "Screenshot file is empty");
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&local).await;
                last_err = e;
            }
        }
    }
    Err(tr!("截图失败（设备可能锁屏或处于安全界面）：{last_err}", "Screenshot failed (the device may be locked or showing a secure screen): {last_err}"))
}

/// 截屏并返回 PNG 字节（供插件 `dev:screenshot()` 使用）
pub(crate) async fn screencap_png(st: &AppState, s: &str) -> Result<Vec<u8>, String> {
    if crate::ios::matches(s) { return crate::ios::capture(st, s).await; }
    if !crate::is_harmony(st, s).await {
        return adb::run_bytes(&st.cfg.adb, &["-s", s, "exec-out", "screencap", "-p"], Duration::from_secs(30)).await;
    }
    let raw = screencap_harmony_bytes(st, s).await?;
    // 如果设备已经输出 PNG 直接返回，否则转成 PNG
    if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok(raw);
    }
    process_image(raw, |img| {
        let mut png = Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png).map_err(|e| e.to_string())?;
        Ok(png.into_inner())
    }).await
}

fn encode_screenshot(img: image::DynamicImage) -> Result<(u32, u32, u32, u32, String), String> {
    use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
    let (w, h) = (img.width(), img.height());
    let k = scale_for(w, h);
    let (sw, sh) = (((w as f64 * k).round() as u32).max(1), ((h as f64 * k).round() as u32).max(1));
    let small = if (w, h) == (sw, sh) {
        img
    } else {
        let mut dst = if img.color() == image::ColorType::Rgba8 {
            image::DynamicImage::new_rgba8(sw, sh)
        } else {
            image::DynamicImage::new_rgb8(sw, sh)
        };
        let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear)).use_alpha(false);
        if Resizer::new().resize(&img, &mut dst, &opts).is_err() {
            dst = img.resize_exact(sw, sh, image::imageops::FilterType::Triangle);
        }
        dst
    };
    let mut jpg = Vec::new();
    small.into_rgb8()
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 80))
        .map_err(|e| e.to_string())?;
    Ok((w, h, sw, sh, util::base64(&jpg)))
}

async fn screenshot(st: &AppState, s: &str) -> Result<Vec<Value>, String> {
    st.agent.emit(s, json!({"action": "look", "label": tr!("查看屏幕", "Looking at the screen")}));
    let (w, h, sw, sh, data) = process_image(capture_bytes(st, s).await?, encode_screenshot).await?;
    st.agent.update(s, |d| d.screen = Some((w, h)));
    let mut picture = json!({"type":"image", "mimeType":"image/jpeg"});
    picture["data"] = Value::String(data);
    Ok(vec![
        text(tr!(
            "截图 {sw}×{sh}（设备 {w}×{h}）。tap / swipe 的坐标请用这张截图的像素坐标。",
            "Screenshot {sw}×{sh} (device {w}×{h}). Use pixel coordinates of this screenshot for tap / swipe."
        )),
        picture,
    ])
}

/// 解析 uiautomator dump 的 XML：返回 (属性表) 列表
fn parse_nodes(xml: &str) -> Vec<HashMap<String, String>> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<node ") {
        rest = &rest[i + 6..];
        let end = rest.find('>').unwrap_or(rest.len());
        let tag = &rest[..end];
        let mut attrs = HashMap::new();
        let mut t = tag;
        while let Some(eq) = t.find("=\"") {
            let key = t[..eq].trim().to_string();
            let after = &t[eq + 2..];
            let Some(close) = after.find('"') else { break };
            attrs.insert(key, unescape(&after[..close]));
            t = &after[close + 1..];
        }
        out.push(attrs);
        rest = &rest[end..];
    }
    out
}

/// 解码 XML 实体：命名实体与数字实体（&#128512; / &#x1F600;，emoji 等）；换行显示为空格
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(end) = rest.find(';').filter(|e| *e <= 12) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..end];
        let ch = match ent {
            "quot" => Some('"'),
            "apos" => Some('\''),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            _ => ent
                .strip_prefix("#x")
                .or_else(|| ent.strip_prefix("#X"))
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some('\n') => out.push(' '),
            Some('\r') => {}
            Some(c) => out.push(c),
            None => out.push_str(&rest[..=end]),
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// "[0,0][1080,2400]" → (x1, y1, x2, y2)
fn bounds(s: &str) -> Option<(i32, i32, i32, i32)> {
    let v: Vec<i32> = s.split(|c: char| !c.is_ascii_digit() && c != '-').filter(|x| !x.is_empty()).filter_map(|x| x.parse().ok()).collect();
    (v.len() == 4).then(|| (v[0], v[1], v[2], v[3]))
}

/// 从 uiautomator 的节点中挑出有意义的元素，生成紧凑的文字描述
fn describe(nodes: &[HashMap<String, String>], k: f64) -> (Vec<String>, Vec<(i32, i32, String)>) {
    let mut lines = Vec::new();
    let mut elems = Vec::new();
    for n in nodes {
        let g = |key: &str| n.get(key).map(String::as_str).unwrap_or("");
        let Some((x1, y1, x2, y2)) = bounds(g("bounds")) else { continue };
        if x2 <= x1 || y2 <= y1 {
            continue;
        }
        let class = g("class").rsplit('.').next().unwrap_or("");
        let (txt, desc) = (g("text").trim(), g("content-desc").trim());
        let editable = class.contains("EditText") || class.contains("TextInput") || class.contains("TextArea") || class.contains("Search");
        let click = g("clickable") == "true" || g("long-clickable") == "true";
        let scroll = g("scrollable") == "true";
        if txt.is_empty() && desc.is_empty() && !click && !scroll && !editable {
            continue;
        }
        let (cx, cy) = ((x1 + x2) / 2, (y1 + y2) / 2);
        let i = elems.len();
        let mut line = format!("[{i}] {class}");
        let short = |s: &str| -> String { if s.chars().count() > 80 { s.chars().take(80).collect::<String>() + "…" } else { s.to_string() } };
        if !txt.is_empty() {
            line += &format!(" \"{}\"", short(txt));
        }
        if !desc.is_empty() && desc != txt {
            line += &format!(" desc=\"{}\"", short(desc));
        }
        if let Some(id) = g("resource-id").split(":id/").nth(1).filter(|s| !s.is_empty()) {
            line += &format!(" id={id}");
        }
        line += &format!(" @({},{})", ((cx as f64) * k).round(), ((cy as f64) * k).round());
        for (on, flag) in [(click, "click"), (scroll, "scroll"), (editable, "edit"), (g("checked") == "true", "checked"), (g("selected") == "true", "selected"), (g("focused") == "true", "focused"), (g("enabled") == "false", "disabled")] {
            if on {
                line += " ";
                line += flag;
            }
        }
        let label = if !txt.is_empty() { txt } else if !desc.is_empty() { desc } else { class };
        elems.push((cx, cy, short(label)));
        lines.push(line);
        if lines.len() >= 400 {
            lines.push(tr!("…（元素过多，已截断）", "… (truncated)"));
            break;
        }
    }
    (lines, elems)
}

pub(crate) async fn foreground(st: &AppState, s: &str) -> String {
    if crate::is_harmony(st, s).await {
        let Some(hdc_path) = hdc::path() else { return String::new() };
        let out = hdc::shell(&hdc_path, s, "aa dump -a", Duration::from_secs(15)).await.unwrap_or_default();
        return crate::logcat::foreground_harmony(&out).unwrap_or_default();
    }
    let out = adb::run(&st.cfg.adb, &["-s", s, "shell", "dumpsys activity activities | grep -m1 -E 'topResumedActivity|mResumedActivity'"]).await.unwrap_or_default();
    out.split_whitespace().find(|t| t.contains('/') && t.contains('.')).map(|t| t.trim_matches(|c| c == '{' || c == '}').to_string()).unwrap_or_default()
}

/// 解析鸿蒙 `uitest dumpLayout` 的 JSON 树为统一的节点属性列表
fn parse_harmony_nodes(root: &Value) -> Vec<HashMap<String, String>> {
    fn walk(node: &Value, out: &mut Vec<HashMap<String, String>>) {
        if let Some(attrs) = node.get("attributes").and_then(Value::as_object) {
            let get = |k: &str| attrs.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let mut m = HashMap::new();
            m.insert("class".into(), get("type"));
            m.insert("text".into(), get("text"));
            m.insert("content-desc".into(), get("description"));
            m.insert("resource-id".into(), get("id"));
            m.insert("package".into(), get("bundleName"));
            m.insert("bounds".into(), get("bounds"));
            m.insert("clickable".into(), get("clickable"));
            m.insert("long-clickable".into(), get("longClickable"));
            m.insert("scrollable".into(), get("scrollable"));
            m.insert("checked".into(), get("checked"));
            m.insert("selected".into(), get("selected"));
            m.insert("focused".into(), get("focused"));
            m.insert("enabled".into(), get("enabled"));
            out.push(m);
        }
        for child in node.get("children").and_then(Value::as_array).into_iter().flatten() {
            walk(child, out);
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out
}

/// uiautomator / uitest dump 出的节点（失败时重试一次）
async fn dump_ui(st: &AppState, s: &str) -> Result<Vec<HashMap<String, String>>, String> {
    if crate::is_harmony(st, s).await {
        let hdc_path = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
        let file = format!("/data/local/tmp/droidbridge-ui-{:08x}.json", util::random_scid());
        let cmd = format!("uitest dumpLayout -p {file} >/dev/null 2>&1 && cat {file}; rm -f {file}");
        for attempt in 0..2 {
            if let Ok(raw) = hdc::output(&hdc_path, &["-t", s, "shell", &cmd], Duration::from_secs(25)).await {
                if let Ok(root) = serde_json::from_slice::<Value>(&raw) {
                    let nodes = parse_harmony_nodes(&root);
                    if !nodes.is_empty() {
                        return Ok(nodes);
                    }
                }
            }
            if attempt == 0 {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
        }
        return Err(tr!(
            "无法读取界面结构（画面一直在变化、游戏或安全界面时常见）。请改用 screenshot。",
            "Cannot read the UI structure (common with animations, games or secure screens). Use screenshot instead."
        ));
    }
    let file = format!("{UI_XML}.{:08x}", util::random_scid());
    let cmd = format!("uiautomator dump --compressed {file} >/dev/null 2>&1; cat {file} 2>/dev/null; rm -f {file}");
    for attempt in 0..2 {
        let xml = adb::run_timeout(&st.cfg.adb, &["-s", s, "shell", &cmd], Duration::from_secs(25)).await.unwrap_or_default();
        let nodes = parse_nodes(&xml);
        if !nodes.is_empty() {
            return Ok(nodes);
        }
        if attempt == 0 {
            // 上一个 uiautomator 刚退出时偶尔会失败，稍等再试一次
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
    }
    Err(tr!(
        "无法读取界面结构（画面一直在变化、游戏或安全界面时常见）。请改用 screenshot。",
        "Cannot read the UI structure (common with animations, games or secure screens). Use screenshot instead."
    ))
}

/// 当前方向下的屏幕尺寸（根节点的范围）
fn screen_of(nodes: &[HashMap<String, String>]) -> (u32, u32) {
    nodes.iter().filter_map(|n| n.get("bounds").and_then(|b| bounds(b))).map(|(_, _, x2, y2)| (x2.max(1) as u32, y2.max(1) as u32)).fold((1, 1), |a, b| (a.0.max(b.0), a.1.max(b.1)))
}

/// 界面结构（插件 `dev:ui()`），坐标为设备像素：`{width, height, nodes:[...]}`
pub(crate) async fn ui_tree(st: &AppState, s: &str) -> Result<Value, String> {
    let lock = st.agent.lock_for(s);
    let _guard = tokio::time::timeout(Duration::from_secs(90), lock.lock())
        .await
        .map_err(|_| tr!("这台设备上还有别的操作在执行，请稍后重试", "Another operation is still running on this device; try again shortly"))?;
    let nodes = dump_ui(st, s).await?;
    let (w, h) = screen_of(&nodes);
    Ok(json!({"width": w, "height": h, "nodes": ui_nodes(&nodes)}))
}

fn ui_nodes(nodes: &[HashMap<String, String>]) -> Vec<Value> {
    nodes
        .iter()
        .filter_map(|n| {
            let g = |k: &str| n.get(k).map(String::as_str).unwrap_or("");
            let on = |k: &str| g(k) == "true";
            let (x1, y1, x2, y2) = bounds(g("bounds"))?;
            Some(json!({
                "text": g("text"),
                "desc": g("content-desc"),
                "id": g("resource-id"),
                "class": g("class"),
                "package": g("package"),
                "bounds": [x1, y1, x2, y2],
                "x": (x1 + x2) / 2,
                "y": (y1 + y2) / 2,
                "clickable": on("clickable") || on("long-clickable"),
                "scrollable": on("scrollable"),
                "checked": on("checked"),
                "selected": on("selected"),
                "focused": on("focused"),
                "enabled": g("enabled") != "false",
            }))
        })
        .collect()
}

async fn read_screen(st: &AppState, s: &str) -> Result<Vec<Value>, String> {
    st.agent.emit(s, json!({"action": "look", "label": tr!("读取界面", "Reading the screen")}));
    let (nodes, fg) = tokio::join!(dump_ui(st, s), foreground(st, s));
    let nodes = nodes?;
    let (w, h) = screen_of(&nodes);
    let k = scale_for(w, h);
    let (lines, elems) = describe(&nodes, k);
    st.agent.update(s, |d| {
        d.screen = Some((w, h));
        d.elements = elems;
    });
    let (sw, sh) = (((w as f64) * k).round(), ((h as f64) * k).round());
    let head = tr!(
        "前台：{fg}\n屏幕：{sw}×{sh}（截图坐标）\n元素（[编号] 类型 \"文字\" desc=说明 id=资源ID @(中心坐标) 状态）：",
        "Foreground: {fg}\nScreen: {sw}×{sh} (screenshot coordinates)\nElements ([index] class \"text\" desc=description id=resource-id @(center) flags):"
    );
    Ok(vec![text(format!("{head}\n{}", lines.join("\n")))])
}

// ---------------------------------------------------------------- 操作

/// 当前屏幕尺寸；还不知道时截一次图
async fn screen(st: &AppState, s: &str) -> Result<(u32, u32), String> {
    if let Some(v) = st.agent.screen_size(s) {
        return Ok(v);
    }
    let raw = capture_bytes(st, s).await?;
    let v = image::ImageReader::new(Cursor::new(raw)).with_guessed_format()
        .map_err(|e| e.to_string())?.into_dimensions().map_err(|e| e.to_string())?;
    st.agent.update(s, |d| d.screen = Some(v));
    Ok(v)
}

/// 截图坐标 → 设备像素
fn to_device(x: f64, y: f64, (w, h): (u32, u32)) -> (i32, i32) {
    let k = scale_for(w, h);
    (((x / k).round() as i32).clamp(0, w as i32 - 1), ((y / k).round() as i32).clamp(0, h as i32 - 1))
}

async fn input(st: &AppState, s: &str, cmd: &str) -> Result<(), String> {
    if crate::is_harmony(st, s).await {
        let hdc_path = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
        return hdc::shell(&hdc_path, s, cmd, Duration::from_secs(20)).await.map(|_| ());
    }
    adb::run_timeout(&st.cfg.adb, &["-s", s, "shell", cmd], Duration::from_secs(20)).await.map(|_| ())
}

async fn tap(st: &AppState, s: &str, a: &Value) -> Result<Vec<Value>, String> {
    let scr = screen(st, s).await?;
    let (x, y, what) = if let Some(i) = arg_f64(a, "element") {
        let (x, y, label) = st.agent.element(s, i as usize).ok_or_else(|| tr!("元素编号 {i} 不存在，请先调用 read_screen", "Element {i} not found; call read_screen first"))?;
        (x, y, format!("“{label}”"))
    } else {
        let (x, y) = (arg_f64(a, "x"), arg_f64(a, "y"));
        let (Some(x), Some(y)) = (x, y) else { return Err(tr!("需要 element，或 x 和 y", "Provide element, or x and y")) };
        let (dx, dy) = to_device(x, y, scr);
        (dx, dy, format!("({x}, {y})"))
    };
    let long = a.get("long").and_then(|v| v.as_bool()).unwrap_or(false);
    let label = if long { tr!("长按 {what}", "Long press {what}") } else { tr!("点击 {what}", "Tap {what}") };
    st.agent.emit(s, json!({"action": "tap", "x": x as f64 / scr.0 as f64, "y": y as f64 / scr.1 as f64, "label": label}));
    if crate::ios::matches(s) {
        let p = (x as f64 / scr.0 as f64, y as f64 / scr.1 as f64);
        crate::ios::gesture(st, s, p, p, if long { 800 } else { 0 }).await?;
        return Ok(vec![text(tr!("已{label}", "Done: {label}"))]);
    }
    if !long && st.mirrors.get(s).is_some_and(|m| m.agent_tap(x, y, scr)) {
        return Ok(vec![text(tr!("已{label}", "Done: {label}"))]);
    }
    if crate::is_harmony(st, s).await {
        let cmd = if long { format!("uitest uiInput longClick {x} {y}") } else { format!("uitest uiInput click {x} {y}") };
        input(st, s, &cmd).await?;
    } else if long {
        input(st, s, &format!("input swipe {x} {y} {x} {y} 800")).await?;
    } else {
        input(st, s, &format!("input tap {x} {y}")).await?;
    }
    Ok(vec![text(tr!("已{label}", "Done: {label}"))])
}

async fn swipe(st: &AppState, s: &str, a: &Value) -> Result<Vec<Value>, String> {
    let scr = screen(st, s).await?;
    let (w, h) = (scr.0 as f64, scr.1 as f64);
    let (x1, y1, x2, y2) = if let Some(dir) = arg_str(a, "direction") {
        let d = arg_f64(a, "distance").unwrap_or(0.5).clamp(0.1, 0.9);
        let (cx, cy) = (w / 2.0, h / 2.0);
        match dir {
            "up" => (cx, cy + h * d / 2.0, cx, cy - h * d / 2.0),
            "down" => (cx, cy - h * d / 2.0, cx, cy + h * d / 2.0),
            "left" => (cx + w * d / 2.0, cy, cx - w * d / 2.0, cy),
            "right" => (cx - w * d / 2.0, cy, cx + w * d / 2.0, cy),
            _ => return Err(tr!("direction 应为 up / down / left / right", "direction must be up / down / left / right")),
        }
    } else {
        let v: Vec<f64> = ["x1", "y1", "x2", "y2"].iter().filter_map(|k| arg_f64(a, k)).collect();
        if v.len() != 4 {
            return Err(tr!("需要 direction，或 x1、y1、x2、y2", "Provide direction, or x1, y1, x2, y2"));
        }
        let (a1, b1) = to_device(v[0], v[1], scr);
        let (a2, b2) = to_device(v[2], v[3], scr);
        (a1 as f64, b1 as f64, a2 as f64, b2 as f64)
    };
    let ms = arg_f64(a, "duration_ms").unwrap_or(300.0).clamp(50.0, 5000.0) as u32;
    let label = tr!("滑动", "Swipe");
    st.agent.emit(s, json!({"action": "swipe", "x": x1 / w, "y": y1 / h, "x2": x2 / w, "y2": y2 / h, "label": label}));
    if crate::ios::matches(s) {
        crate::ios::gesture(st, s, (x1 / w, y1 / h), (x2 / w, y2 / h), ms).await?;
    } else if crate::is_harmony(st, s).await {
        let dist = (x2 - x1).hypot(y2 - y1).max(1.0);
        let speed = ((dist / (ms as f64 / 1000.0)).round() as u32).clamp(200, 15000);
        input(st, s, &format!("uitest uiInput swipe {} {} {} {} {speed}", x1 as i32, y1 as i32, x2 as i32, y2 as i32)).await?;
    } else {
        input(st, s, &format!("input swipe {} {} {} {} {ms}", x1 as i32, y1 as i32, x2 as i32, y2 as i32)).await?;
    }
    Ok(vec![text(tr!("已滑动", "Swiped"))])
}

/// 名字 → Android keycode（供插件 `dev:key` 使用）
pub(crate) fn key_code(name: &str) -> Option<u32> {
    KEYS.iter().find(|(n, _)| *n == name).map(|(_, c)| *c).or_else(|| name.parse().ok())
}

/// Android keycode → 名字（供插件输入事件还原按键名）
pub(crate) fn key_name(code: u32) -> Option<&'static str> {
    KEYS.iter().find(|(_, c)| *c == code && *c != 0).map(|(n, _)| *n)
}

const KEYS: &[(&str, u32)] = &[
    ("back", 4), ("home", 3), ("recents", 187), ("enter", 66), ("delete", 67), ("backspace", 67), ("forward_delete", 112), ("tab", 61), ("escape", 111),
    ("menu", 82), ("search", 84), ("power", 26), ("wakeup", 224), ("sleep", 223), ("volume_up", 24), ("volume_down", 25), ("volume_mute", 164),
    ("dpad_up", 19), ("dpad_down", 20), ("dpad_left", 21), ("dpad_right", 22), ("dpad_center", 23), ("space", 62), ("page_up", 92), ("page_down", 93),
    ("move_home", 122), ("move_end", 123), ("camera", 27), ("media_play_pause", 85), ("select_all", 0),
];

async fn press_key(st: &AppState, s: &str, a: &Value) -> Result<Vec<Value>, String> {
    let key = arg_str(a, "key").ok_or_else(|| tr!("缺少 key", "Missing key"))?.to_ascii_lowercase();
    let label = tr!("按键 {key}", "Key {key}");
    st.agent.emit(s, json!({"action": "key", "label": label}));
    if crate::ios::matches(s) {
        let code = key_code(&key).ok_or_else(|| tr!("不支持的 iOS 按键", "Unsupported iOS key"))?;
        crate::ios::key(st, s, code).await?;
        return Ok(vec![text(tr!("已按 {key}", "Pressed {key}"))]);
    }
    if crate::is_harmony(st, s).await {
        match key.as_str() {
            "wakeup" => input(st, s, "power-shell wakeup").await?,
            "sleep" => input(st, s, "power-shell suspend").await?,
            // OpenHarmony KEYCODE_CTRL_LEFT = 2072, KEYCODE_A = 2017
            "select_all" => input(st, s, "uinput -K -d 2072 -d 2017 -u 2017 -u 2072").await?,
            _ => {
                let android = KEYS.iter().find(|(n, _)| *n == key).map(|(_, c)| *c).or_else(|| key.parse().ok()).ok_or_else(|| {
                    let names: Vec<&str> = KEYS.iter().map(|(n, _)| *n).collect();
                    let names = names.join(", ");
                    tr!("未知按键 {key}，可用：{names}，或直接写 Android keycode 数字", "Unknown key {key}; use one of {names}, or an Android keycode number")
                })?;
                let oh = crate::harmony::input::key_code(android).ok_or_else(|| tr!("鸿蒙设备不支持按键 {key}", "HarmonyOS devices do not support key {key}"))?;
                input(st, s, &format!("uinput -K -d {oh} -i 60 -u {oh}")).await?;
            }
        }
        return Ok(vec![text(tr!("已按 {key}", "Pressed {key}"))]);
    }
    if key == "select_all" {
        input(st, s, "input keycombination 113 29 2>/dev/null || input keyevent --longpress 29").await?;
    } else {
        let code = KEYS.iter().find(|(n, _)| *n == key).map(|(_, c)| *c).or_else(|| key.parse().ok()).ok_or_else(|| {
            let names: Vec<&str> = KEYS.iter().map(|(n, _)| *n).collect();
            let names = names.join(", ");
            tr!("未知按键 {key}，可用：{names}，或直接写 Android keycode 数字", "Unknown key {key}; use one of {names}, or an Android keycode number")
        })?;
        input(st, s, &format!("input keyevent {code}")).await?;
    }
    Ok(vec![text(tr!("已按 {key}", "Pressed {key}"))])
}

async fn type_text(st: &AppState, s: &str, a: &Value) -> Result<Vec<Value>, String> {
    let t = a.get("text").and_then(|v| v.as_str()).unwrap_or("");
    if t.is_empty() {
        return Err(tr!("缺少 text", "Missing text"));
    }
    let preview: String = t.chars().take(30).collect();
    let label = tr!("输入 “{preview}”", "Type “{preview}”");
    st.agent.emit(s, json!({"action": "type", "label": label}));
    if crate::ios::matches(s) {
        crate::ios::type_text(st, s, t, a["submit"].as_bool().unwrap_or(false)).await?;
        return Ok(vec![text(tr!("已输入", "Typed"))]);
    }
    paste_text(st, s, t).await?;
    if a.get("submit").and_then(|v| v.as_bool()).unwrap_or(false) {
        if crate::is_harmony(st, s).await {
            input(st, s, "uinput -K -d 2054 -i 60 -u 2054").await?;
        } else {
            input(st, s, "input keyevent 66").await?;
        }
    }
    Ok(vec![text(tr!("已输入（粘贴到当前输入框）", "Typed (pasted into the focused field)"))])
}

/// 通过一个只有控制通道的 scrcpy-server 会话输入文字（支持中文等任意文字）：
/// 和界面输入一样先保存手机剪贴板，粘贴后恢复；读不到剪贴板时照常粘贴（手机剪贴板会被替换）。
/// 鸿蒙设备通过 `uinput -K -t` 直接注入文字。
pub(crate) async fn paste_text(st: &AppState, s: &str, t: &str) -> Result<(), String> {
    if crate::is_harmony(st, s).await {
        let escaped = t.replace('\'', "'\\''");
        return input(st, s, &format!("uinput -K -t '{escaped}'")).await;
    }
    let text = t.to_owned();
    let pasted = with_control(st, s, |mut ctl| async move {
        send_ctl(&mut ctl, control::Ctl::GetClipboard).await?;
        // A timed-out read may leave a partial packet. Reconnect before sending any input.
        let Ok(Some(saved)) = tokio::time::timeout(Duration::from_millis(600), device_msg(&mut ctl, 0)).await else {
            return Ok(false);
        };
        write_clipboard(&mut ctl, text, true, 1).await?;
        let _ = write_clipboard(&mut ctl, saved, false, 2).await;
        Ok(true)
    }).await?;
    if pasted { Ok(()) } else { set_clipboard(st, s, t, true).await }
}

async fn write_clipboard(ctl: &mut TcpStream, text: String, paste: bool, seq: u64) -> Result<(), String> {
    send_ctl(ctl, control::Ctl::Clipboard { text, paste, seq }).await?;
    device_msg(ctl, seq).await.map(|_| ()).ok_or_else(|| tr!("设备没有确认输入", "The device did not confirm the input"))
}

/// 设置设备剪贴板（paste 时同时粘贴到当前输入框）
pub(crate) async fn set_clipboard(st: &AppState, s: &str, t: &str, paste: bool) -> Result<(), String> {
    if crate::is_harmony(st, s).await {
        if paste {
            let escaped = t.replace('\'', "'\\''");
            return input(st, s, &format!("uinput -K -t '{escaped}'")).await;
        }
        return Err(tr!("鸿蒙设备不支持直接设置剪贴板", "Setting the clipboard directly is not supported on HarmonyOS devices"));
    }
    let t = t.to_string();
    with_control(st, s, |mut ctl| async move {
        write_clipboard(&mut ctl, t, paste, 1).await
    })
    .await
}

/// 读取设备剪贴板
pub(crate) async fn get_clipboard(st: &AppState, s: &str) -> Result<String, String> {
    if crate::is_harmony(st, s).await {
        return Err(tr!("鸿蒙设备不支持读取剪贴板", "Reading the clipboard is not supported on HarmonyOS devices"));
    }
    with_control(st, s, |mut ctl| async move {
        send_ctl(&mut ctl, control::Ctl::GetClipboard).await?;
        device_msg(&mut ctl, 0).await.ok_or_else(|| tr!("读取设备剪贴板失败", "Cannot read the device clipboard"))
    })
    .await
}

/// 展开通知栏 / 快捷设置、收起面板、旋转屏幕
pub(crate) async fn device_cmd(st: &AppState, s: &str, name: &str) -> Result<(), String> {
    if !matches!(name, "notif" | "settings" | "collapse" | "rotate") {
        return Err(tr!("未知命令：{name}", "Unknown command: {name}"));
    }
    if crate::is_harmony(st, s).await {
        match name {
            "notif" | "settings" => {
                let (w, h) = screen(st, s).await.unwrap_or((1080, 2400));
                let x = if name == "notif" { w / 4 } else { w * 3 / 4 };
                let y2 = (h / 2).max(400);
                input(st, s, &format!("uitest uiInput swipe {x} 10 {x} {y2} 2500")).await?;
            }
            "collapse" => {
                input(st, s, "uinput -K -d 2 -i 60 -u 2").await?;
            }
            _ => return Err(tr!("鸿蒙设备不支持旋转屏幕指令", "Rotating the screen is not supported on HarmonyOS devices")),
        }
        return Ok(());
    }
    let name = name.to_string();
    with_control(st, s, |mut ctl| async move {
        send_ctl(&mut ctl, control::Ctl::Cmd { name }).await?;
        // 这类指令没有回复：留一点时间让设备端执行完再结束会话
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(())
    })
    .await
}

async fn send_ctl(ctl: &mut TcpStream, c: control::Ctl) -> Result<(), String> {
    for m in control::encode(&c)? {
        ctl.write_all(&m).await.map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 等剪贴板内容（0）或指定序号的确认，最多 5 秒
async fn device_msg(ctl: &mut TcpStream, want: u64) -> Option<String> {
    let read = async {
        loop {
            match ctl.read_u8().await.ok()? {
                0 => {
                    let n = ctl.read_u32().await.ok()?;
                    if n > 1 << 20 { return None; }
                    let mut buf = vec![0u8; n as usize];
                    ctl.read_exact(&mut buf).await.ok()?;
                    if want == 0 {
                        return Some(String::from_utf8_lossy(&buf).into_owned());
                    }
                }
                1 => {
                    let seq = ctl.read_u64().await.ok()?;
                    if want != 0 && want == seq {
                        return Some(String::new());
                    }
                }
                _ => return None,
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), read).await.ok().flatten()
}

/// 开一个只有控制通道的 scrcpy-server 会话，用它执行 f 后结束
async fn with_control<T, F, Fut>(st: &AppState, s: &str, f: F) -> Result<T, String>
where
    F: FnOnce(TcpStream) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let adb_path = &st.cfg.adb;
    let jar = st.cfg.server_jar.to_string_lossy().into_owned();
    adb::run_timeout(adb_path, &["-s", s, "push", &jar, AGENT_JAR], Duration::from_secs(30)).await?;
    let scid = util::random_scid();
    let local = format!("localabstract:scrcpy_{scid:08x}");
    let port: u16 = adb::run(adb_path, &["-s", s, "forward", "tcp:0", &local])
        .await?
        .trim()
        .parse()
        .map_err(|_| tr!("adb forward 未返回端口", "adb forward returned no port"))?;
    let result = async {
        let mut child = adb::command(adb_path)
            .args(["-s", s, "shell", &format!("CLASSPATH={AGENT_JAR}"), "app_process", "/", "com.genymobile.scrcpy.Server", crate::scrcpy_version()])
            .args([
                format!("scid={scid:08x}"),
                "log_level=warn".into(),
                "tunnel_forward=true".into(),
                "video=false".into(),
                "audio=false".into(),
                "control=true".into(),
                "send_device_meta=false".into(),
                "send_dummy_byte=true".into(),
                "cleanup=false".into(),
                "clipboard_autosync=false".into(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut ctl = None;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            let conn = tokio::time::timeout(Duration::from_secs(1), TcpStream::connect(("127.0.0.1", port))).await;
            if let Ok(Ok(mut c)) = conn {
                let mut b = [0u8; 1];
                if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(2), c.read_exact(&mut b)).await {
                    ctl = Some(c);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let ctl = ctl.ok_or_else(|| tr!("无法启动输入通道（scrcpy-server）", "Cannot start the input channel (scrcpy-server)"))?;
        let _ = ctl.set_nodelay(true);
        let r = f(ctl).await;
        let _ = child.kill().await;
        r
    }
    .await;
    let _ = adb::run(adb_path, &["-s", s, "forward", "--remove", &format!("tcp:{port}")]).await;
    result
}

// ---------------------------------------------------------------- 其他

async fn list_apps(st: &AppState, s: &str, a: &Value) -> Result<Vec<Value>, String> {
    let r = apps::list(st, apps::ListReq { serial: s.to_string() }).await?;
    let q = arg_str(a, "query").map(str::to_lowercase);
    let sys = a.get("include_system").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut lines: Vec<String> = r["apps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|x| sys || !x["system"].as_bool().unwrap_or(false))
        .filter(|x| {
            q.as_ref().is_none_or(|q| {
                x["pkg"].as_str().unwrap_or("").to_lowercase().contains(q) || x["name"].as_str().unwrap_or("").to_lowercase().contains(q)
            })
        })
        .map(|x| {
            let (n, p) = (x["name"].as_str().unwrap_or(""), x["pkg"].as_str().unwrap_or(""));
            let run = if x["running"].as_bool().unwrap_or(false) { tr!("（运行中）", " (running)") } else { String::new() };
            if n.is_empty() { format!("{p}{run}") } else { format!("{n} — {p}{run}") }
        })
        .collect();
    lines.sort();
    let n = lines.len();
    Ok(vec![text(format!("{}\n{}", tr!("{n} 个应用：", "{n} apps:"), lines.join("\n")))])
}

pub(crate) async fn logcat(st: &AppState, s: &str, a: &Value) -> Result<Vec<Value>, String> {
    let lines = arg_f64(a, "lines").unwrap_or(200.0).clamp(10.0, 2000.0) as u32;
    let level = arg_str(a, "level").map(|l| l.chars().next().unwrap_or('V').to_ascii_uppercase()).filter(|c| "VDIWEF".contains(*c)).unwrap_or('V');
    let out = if crate::is_harmony(st, s).await {
        let hdc_path = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
        let mut cmd = "hilog -x".to_string();
        let levels = match level {
            'D' => Some("D,I,W,E,F"),
            'I' => Some("I,W,E,F"),
            'W' => Some("W,E,F"),
            'E' => Some("E,F"),
            'F' => Some("F"),
            _ => None,
        };
        if let Some(lv) = levels {
            cmd += &format!(" -L {lv}");
        }
        if let Some(pkg) = arg_str(a, "package") {
            if !valid_pkg(pkg) || pkg.contains(':') {
                return Err(tr!("包名格式不正确", "Invalid package name"));
            }
            let pid = hdc::shell(&hdc_path, s, &format!("pidof {pkg}"), Duration::from_secs(10)).await.unwrap_or_default();
            let Some(pid) = pid.split_whitespace().next() else { return Ok(vec![text(tr!("{pkg} 没有在运行", "{pkg} is not running"))]) };
            cmd += &format!(" -P {pid}");
        }
        hdc::shell(&hdc_path, s, &cmd, Duration::from_secs(20)).await?
    } else {
        let mut cmd = format!("logcat -d -v threadtime -t {} *:{level}", if arg_str(a, "grep").is_some() { lines * 5 } else { lines });
        if let Some(pkg) = arg_str(a, "package") {
            if !valid_pkg(pkg) || pkg.contains(':') {
                return Err(tr!("包名格式不正确", "Invalid package name"));
            }
            let pid = adb::run(&st.cfg.adb, &["-s", s, "shell", &format!("pidof {pkg}")]).await.unwrap_or_default();
            let Some(pid) = pid.split_whitespace().next() else { return Ok(vec![text(tr!("{pkg} 没有在运行", "{pkg} is not running"))]) };
            cmd += &format!(" --pid={pid}");
        }
        adb::run_timeout(&st.cfg.adb, &["-s", s, "shell", &cmd], Duration::from_secs(20)).await?
    };
    let grep = arg_str(a, "grep").map(str::to_lowercase);
    let mut v: Vec<&str> = out.lines().filter(|l| grep.as_ref().is_none_or(|g| l.to_lowercase().contains(g))).collect();
    if v.len() > lines as usize {
        v.drain(..v.len() - lines as usize);
    }
    let mut body = v.join("\n");
    if body.len() > 60_000 {
        let cut = body.len() - 60_000;
        let cut = (cut..body.len()).find(|i| body.is_char_boundary(*i)).unwrap_or(cut);
        body = body[cut..].to_string();
    }
    Ok(vec![text(if body.is_empty() { tr!("（没有匹配的日志）", "(no matching log lines)") } else { body })])
}

fn format_perf(m: &Value) -> String {
    let f = |k: &str| m[k].as_f64().map(|v| format!("{v:.1}")).unwrap_or_else(|| "-".into());
    let i = |k: &str| m[k].as_u64().map(|v| v.to_string()).unwrap_or_else(|| "-".into());
    tr!(
        "前台应用：{}\n帧率：{} fps\nCPU：应用 {}%，整机 {}%\n内存：应用 {} MB，整机已用 {} / {} MB\n温度：CPU {}°C，电池 {}°C\n电量：{}%{}",
        "Foreground app: {}\nFPS: {}\nCPU: app {}%, device {}%\nMemory: app {} MB, device {} / {} MB used\nTemperature: CPU {}°C, battery {}°C\nBattery: {}%{}",
        m["pkg"].as_str().unwrap_or("-"), f("fps"), f("app_cpu"), f("cpu"), i("app_mem"), i("mem_used"), i("mem_total"), f("cpu_temp"), f("batt_temp"), i("level"),
        if m["charging"].as_bool().unwrap_or(false) { tr!("（充电中）", " (charging)") } else { String::new() }
    )
}

/// 按 sh 的规则拆分命令：去掉引号，未加引号的 | 分隔管道各段；引号不成对时返回 None
fn shell_words(cmd: &str) -> Option<Vec<Vec<String>>> {
    let (mut segs, mut words, mut cur) = (Vec::new(), Vec::new(), String::new());
    let (mut quote, mut in_word) = (None::<char>, false);
    for c in cmd.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => { quote = Some(c); in_word = true; }
            (None, '|') => {
                if in_word { words.push(std::mem::take(&mut cur)); in_word = false; }
                segs.push(std::mem::take(&mut words));
            }
            (None, c) if c.is_whitespace() => if in_word { words.push(std::mem::take(&mut cur)); in_word = false; },
            (None, c) => { cur.push(c); in_word = true; }
        }
    }
    if quote.is_some() { return None; }
    if in_word { words.push(cur); }
    segs.push(words);
    Some(segs)
}

/// dumpsys 的参数里不能出现会改动设备状态的子命令
fn dumpsys_arg_ok(a: &str) -> bool {
    let w = a.trim_start_matches('-').to_ascii_lowercase();
    !a.starts_with('+') && !matches!(
        w.as_str(),
        "set" | "reset" | "enable" | "disable" | "unplug" | "unforce" | "force-idle" | "step" | "clear" | "write"
            | "whitelist" | "tempwhitelist" | "except-idle-whitelist" | "sys-whitelist" | "add" | "remove" | "put" | "delete" | "kill"
    )
}

/// logcat 只允许 -d 加读取类参数，不能清空日志或写文件
fn logcat_args_ok(args: &[&str]) -> bool {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "-d" | "-s" | "-g" | "-S" | "-D" | "--dividers" => {}
            "-t" | "-T" | "-v" | "-b" | "-e" | "--pid" | "--format" | "--buffer" | "--regex" => if it.next().is_none() { return false },
            a if a.starts_with("--pid=") || a.starts_with("--format=") || a.starts_with("--buffer=") || a.starts_with("--regex=") => {}
            a if a.starts_with('-') => return false,
            _ => {}
        }
    }
    true
}

/// hilog 只允许 -x（一次性导出缓冲区），不能清空/写盘/改配置
fn hilog_args_ok(args: &[&str]) -> bool {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "-x" | "-z" => {}
            "-L" | "-P" | "-T" | "-D" | "-t" | "-e" | "-v" | "--head" | "--tail" => if it.next().is_none() { return false },
            a if a.starts_with('-') => return false,
            _ => {}
        }
    }
    true
}

/// hidumper 只允许查询，不允许写文件或压缩落盘
fn hidumper_args_ok(args: &[&str]) -> bool {
    !args.iter().any(|a| matches!(*a, "--zip" | "-f" | "--file" | "-o"))
}

/// 只读 shell：只允许纯查询类命令，不允许管道以外的组合、转义与重定向，并剔除可执行子命令或写文件的工具
fn shell_allowed(cmd: &str) -> bool {
    if cmd.chars().any(|c| (c.is_control() && c != '\t') || [';', '&', '>', '<', '`', '$', '\\'].contains(&c)) {
        return false;
    }
    let Some(segs) = shell_words(cmd) else { return false };
    segs.iter().all(|seg| {
        let w: Vec<&str> = seg.iter().map(String::as_str).collect();
        match w.as_slice() {
            [] => false,
            ["dumpsys", rest @ ..] => rest.iter().all(|a| dumpsys_arg_ok(a)),
            ["logcat", "-d", rest @ ..] => logcat_args_ok(rest),
            ["hilog", "-x", rest @ ..] => hilog_args_ok(rest),
            ["hidumper", rest @ ..] => hidumper_args_ok(rest),
            ["getprop", ..]
            | ["param", "get", ..]
            | ["bm", "dump", ..]
            | ["aa", "dump", ..]
            | ["ls", ..]
            | ["cat", ..]
            | ["ps", ..]
            | ["top", ..]
            | ["df", ..]
            | ["uptime"]
            | ["id"]
            | ["whoami"]
            | ["pidof", ..]
            | ["grep", ..]
            | ["head", ..]
            | ["tail", ..]
            | ["wc", ..]
            | ["uniq", ..]
            | ["cut", ..]
            | ["uname", ..]
            | ["free", ..]
            | ["stat", ..]
            | ["du", ..]
            | ["nproc"] => true,
            ["pm", sub, ..] => matches!(*sub, "list" | "path" | "dump"),
            ["cmd", "package", sub, ..] => matches!(*sub, "list" | "resolve-activity" | "query-activities"),
            ["wm", sub] => matches!(*sub, "size" | "density"),
            ["settings", "get", ..] | ["settings", "list", ..] => true,
            ["am", "stack", "list"] | ["am", "get-current-user"] => true,
            _ => false,
        }
    })
}

async fn shell(st: &AppState, s: &str, a: &Value) -> Result<Vec<Value>, String> {
    let cmd = arg_str(a, "command").ok_or_else(|| tr!("缺少 command", "Missing command"))?;
    if !shell_allowed(cmd) {
        return Err(tr!(
            "只允许只读的查询命令（dumpsys、getprop、pm list、settings get、param get、bm dump、aa dump、hidumper、cat、ls、ps、top 等，可用 | 接 grep/head/tail）。修改设备请用其他工具。",
            "Only read-only commands are allowed (dumpsys, getprop, pm list, settings get, param get, bm dump, aa dump, hidumper, cat, ls, ps, top, …, optionally piped to grep/head/tail). Use the other tools to change the device."
        ));
    }
    let out = if crate::is_harmony(st, s).await {
        let hdc_path = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
        hdc::shell(&hdc_path, s, cmd, Duration::from_secs(30)).await.unwrap_or_else(|e| e)
    } else {
        adb::run_timeout(&st.cfg.adb, &["-s", s, "shell", cmd], Duration::from_secs(30)).await.unwrap_or_else(|e| e)
    };
    let mut out = out.trim_end().to_string();
    if out.len() > 60_000 {
        let end = (0..=60_000).rev().find(|i| out.is_char_boundary(*i)).unwrap_or(0);
        out.truncate(end);
        out += "\n…";
    }
    Ok(vec![text(if out.is_empty() { tr!("（无输出）", "(no output)") } else { out })])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_and_coords() {
        assert_eq!(scale_for(720, 1600), 0.98); // 1568 / 1600
        let k = scale_for(2800, 2000);
        assert!((k - 0.4532).abs() < 0.001, "{k}");
        // 截图坐标 → 设备像素：往返一致
        let (x, y) = to_device(634.0, 453.0, (2800, 2000));
        assert!((x - 1399).abs() <= 1 && (y - 1000).abs() <= 1, "{x},{y}");
        assert_eq!(to_device(99999.0, -5.0, (1080, 2400)), (1079, 0));
    }

    #[test]
    fn ui_xml() {
        let xml = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation="0"><node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.x" content-desc="" clickable="false" enabled="true" scrollable="false" bounds="[0,0][1080,2400]"><node index="0" text="登录 &amp; 注册" resource-id="com.x:id/login" class="android.widget.Button" package="com.x" content-desc="" clickable="true" enabled="true" bounds="[100,1500][980,1640]" /><node index="1" text="" resource-id="com.x:id/user" class="android.widget.EditText" content-desc="用户名" clickable="true" focused="true" bounds="[100,1200][980,1300]" /><node index="2" text="" class="android.view.View" clickable="false" bounds="[0,0][10,10]" /></node></hierarchy>"#;
        let nodes = parse_nodes(xml);
        assert_eq!(nodes.len(), 4);
        let (lines, elems) = describe(&nodes, scale_for(1080, 2400));
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("[0] Button \"登录 & 注册\" id=login @("), "{}", lines[0]);
        assert!(lines[0].ends_with("click"));
        assert!(lines[1].contains("desc=\"用户名\"") && lines[1].contains("edit") && lines[1].contains("focused"), "{}", lines[1]);
        assert_eq!(elems[0], (540, 1570, "登录 & 注册".to_string()));

        // 插件用的结构：保留所有有范围的节点，坐标为设备像素
        assert_eq!(screen_of(&nodes), (1080, 2400));
        let ui = ui_nodes(&nodes);
        assert_eq!(ui.len(), 4);
        assert_eq!(ui[1]["text"], json!("登录 & 注册"));
        assert_eq!(ui[1]["id"], json!("com.x:id/login"));
        assert_eq!((ui[1]["x"].as_i64(), ui[1]["y"].as_i64()), (Some(540), Some(1570)));
        assert_eq!(ui[1]["bounds"], json!([100, 1500, 980, 1640]));
        assert_eq!(ui[1]["clickable"], json!(true));
        assert_eq!(ui[2]["desc"], json!("用户名"));
        assert_eq!(ui[2]["focused"], json!(true));
        assert_eq!(ui[0]["enabled"], json!(true));
    }

    #[tokio::test]
    async fn per_device_lock_serializes() {
        let st = AgentState::default();
        let (a, b) = (st.lock_for("dev1"), st.lock_for("dev1"));
        assert!(Arc::ptr_eq(&a, &b), "same device → same lock");
        assert!(!Arc::ptr_eq(&a, &st.lock_for("dev2")), "different devices run independently");
        let g = a.lock().await;
        assert!(b.try_lock().is_err(), "second call on the same device waits");
        drop(g);
        assert!(b.try_lock().is_ok());
    }

    #[test]
    fn entities() {
        assert_eq!(unescape("hi 你好&#128512;"), "hi 你好😀");
        assert_eq!(unescape("&#x1F600;&lt;a&gt; &amp;&quot;x&apos;"), "😀<a> &\"x'");
        assert_eq!(unescape("line&#10;two&#13;"), "line two");
        assert_eq!(unescape("AT&T & co"), "AT&T & co");
    }

    #[test]
    fn shell_rules() {
        assert!(shell_allowed("dumpsys battery"));
        assert!(shell_allowed("getprop ro.build.version.release"));
        assert!(shell_allowed("dumpsys package com.x | grep version"));
        assert!(shell_allowed("pm list packages -3"));
        assert!(!shell_allowed("pm uninstall com.x"));
        assert!(!shell_allowed("rm -rf /sdcard"));
        assert!(!shell_allowed("cat /a > /b"));
        assert!(!shell_allowed("ls; reboot"));
        assert!(!shell_allowed("find /sdcard -delete"));
        assert!(!shell_allowed("find /sdcard\t-delete"));
        assert!(!shell_allowed("awk 'BEGIN{system(\"reboot\")}'"));
        assert!(!shell_allowed("sed -n '1e reboot'"));
        assert!(!shell_allowed("sort -o /sdcard/x /etc/hosts"));
        assert!(!shell_allowed("ifconfig wlan0 down"));
        assert!(!shell_allowed("dumpsys battery set level 1"));
        assert!(!shell_allowed("settings put global x 1"));
        assert!(!shell_allowed("echo $(reboot)"));
        assert!(shell_allowed("dumpsys package com.x | grep \"versionName|versionCode\""));
        assert!(shell_allowed("logcat -d -t 200 -v time ActivityManager:I *:S"));
        assert!(!shell_allowed("dumpsys battery 'set' level 1"));
        assert!(!shell_allowed("dumpsys battery s\"\"et ac 1"));
        assert!(!shell_allowed("dumpsys batterystats --reset"));
        assert!(!shell_allowed("dumpsys deviceidle whitelist +com.x"));
        assert!(!shell_allowed("dumpsys procstats --clear"));
        assert!(!shell_allowed("logcat -d -c"));
        assert!(!shell_allowed("logcat -d '-c'"));
        assert!(!shell_allowed("logcat -d -f /sdcard/x"));
        assert!(!shell_allowed("cat 'unterminated"));
        assert!(!read_only("shell"));
        // 鸿蒙只读查询命令
        assert!(shell_allowed("param get const.product.name"));
        assert!(shell_allowed("bm dump -a | grep com.huawei"));
        assert!(shell_allowed("aa dump -a"));
        assert!(shell_allowed("hidumper -s 3302 -a -i"));
        assert!(shell_allowed("hilog -x -L W,E,F"));
        assert!(!shell_allowed("param set const.x 1"));
        assert!(!shell_allowed("bm uninstall -n com.x"));
        assert!(!shell_allowed("hilog -x -r"));
        assert!(!shell_allowed("hidumper --zip"));
    }

    #[test]
    fn harmony_ui_json() {
        let root = json!({
            "attributes": {"type": "root", "bounds": "[0,0][1216,2688]", "bundleName": "com.example.hmos", "clickable": "false", "enabled": "true"},
            "children": [
                {"attributes": {"type": "Button", "text": "确定", "id": "ok_btn", "bounds": "[100,1000][500,1120]", "clickable": "true", "enabled": "true"}, "children": []},
                {"attributes": {"type": "TextInput", "text": "", "description": "搜索", "bounds": "[50,200][1100,300]", "clickable": "true", "focused": "true", "enabled": "true"}, "children": []}
            ]
        });
        let nodes = parse_harmony_nodes(&root);
        assert_eq!(nodes.len(), 3);
        assert_eq!(screen_of(&nodes), (1216, 2688));
        let (lines, elems) = describe(&nodes, scale_for(1216, 2688));
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("Button") && lines[0].contains("确定") && lines[0].contains("click"), "{}", lines[0]);
        assert!(lines[1].contains("TextInput") && lines[1].contains("edit") && lines[1].contains("focused"), "{}", lines[1]);
        assert_eq!(elems[0], (300, 1060, "确定".to_string()));
    }
}
