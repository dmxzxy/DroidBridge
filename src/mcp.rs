//! MCP 服务（Model Context Protocol，Streamable HTTP）：POST /mcp
//!
//! 让 Claude Code、Codex、Cursor 等 AI 客户端读取并操作所有电脑上的 Android 设备。
//! 设备 id：本机设备直接用 serial；远程电脑上的设备为 "<远程电脑 id>/<serial>"（list_devices 会列出）。
//! 工具在设备所在节点执行（远程设备转发到对方的 /api/agent/exec），投屏窗口会显示 AI 的每次操作。

use crate::{agent, peers, AppState};
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use futures_util::{stream, StreamExt};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

const PROTOCOL: &str = "2025-06-18";

fn instructions() -> String {
    "DroidBridge controls real Android devices attached to this and other computers. \
Typical loop: list_devices → read_screen (UI elements with text and coordinates; cheap and precise) or screenshot (for games, images or when read_screen fails) → tap / swipe / type_text / press_key → read again to verify. \
Coordinates are pixel coordinates of the screenshot image (read_screen uses the same coordinate space). \
A human may be watching the device live and can pause you; if a tool says the device is paused, stop and tell the user. \
Prefer read-only tools when unsure, and ask the user before destructive actions."
        .into()
}

static TOOLS: LazyLock<Value> = LazyLock::new(tools);

fn tools() -> Value {
    let dev = json!({"type": "string", "description": "Device id from list_devices. May be omitted when exactly one device is available."});
    let t = |name: &str, desc: &str, props: Value, required: &[&str], read_only: bool| {
        let mut p = props.as_object().cloned().unwrap_or_default();
        if name != "list_devices" {
            p.insert("device".into(), dev.clone());
        }
        json!({
            "name": name,
            "description": desc,
            "inputSchema": {"type": "object", "properties": p, "required": required},
            "annotations": {"readOnlyHint": read_only, "destructiveHint": !read_only && matches!(name, "stop_app" | "clear_app_data" | "install_apk" | "push_file" | "pull_file")},
        })
    };
    json!([
        t("list_devices", "List Android, HarmonyOS and iOS devices here and on connected computers. iOS supports screenshot, coordinate tap, swipe, type_text and press_key (home/enter/backspace).", json!({}), &[], true),
        t("read_screen", "Read the current UI as a compact list of elements: [index] class \"text\" desc id @(center x,y) flags (click, scroll, edit, checked…). Coordinates match screenshot pixels. Also returns the foreground activity. Fails on games / animations / secure screens — use screenshot then.", json!({}), &[], true),
        t("screenshot", "Capture the screen as a JPEG (scaled so the long side ≤ 1568 px). Use its pixel coordinates for tap / swipe.", json!({}), &[], true),
        t("tap", "Tap (or long-press) an element from the last read_screen by index, or a point in screenshot coordinates.", json!({
            "element": {"type": "integer", "description": "Element index from the last read_screen"},
            "x": {"type": "number"}, "y": {"type": "number"},
            "long": {"type": "boolean", "description": "Long press (≈0.8 s)"}
        }), &[], false),
        t("swipe", "Swipe by direction (scrolls content: 'up' moves the finger up, revealing content below) or between two points in screenshot coordinates.", json!({
            "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
            "distance": {"type": "number", "description": "Fraction of the screen for direction swipes, 0.1–0.9 (default 0.5)"},
            "x1": {"type": "number"}, "y1": {"type": "number"}, "x2": {"type": "number"}, "y2": {"type": "number"},
            "duration_ms": {"type": "integer", "description": "Default 300"}
        }), &[], false),
        t("type_text", "Type text into the focused input field (any language, via clipboard paste). Tap the field first. Optionally press Enter afterwards.", json!({
            "text": {"type": "string"},
            "submit": {"type": "boolean", "description": "Press Enter after typing"}
        }), &["text"], false),
        t("press_key", "Press a key: back, home, recents, enter, delete, tab, escape, menu, search, power, wakeup, volume_up, volume_down, dpad_up/down/left/right/center, space, page_up, page_down, select_all, or an Android keycode number.", json!({
            "key": {"type": "string"}
        }), &["key"], false),
        t("list_apps", "List installed apps (name — package). User apps only unless include_system.", json!({
            "query": {"type": "string", "description": "Filter by name or package"},
            "include_system": {"type": "boolean"}
        }), &[], true),
        t("launch_app", "Launch an app by package name (opens its launcher activity).", json!({"package": {"type": "string"}}), &["package"], false),
        t("stop_app", "Force-stop an app by package name.", json!({"package": {"type": "string"}}), &["package"], false),
        t("clear_app_data", "Clear all data and cache of an app (like a fresh install). Cannot be undone.", json!({"package": {"type": "string"}}), &["package"], false),
        t("install_apk", "Install an APK (or .hap/.hsp on HarmonyOS) file from this computer onto the device. Replaces an existing install, keeping its data. On a HarmonyOS device, .hap/.hsp installs directly via hdc; .apk requires an Android app compatibility app (such as 卓易通 / ZhuoyiTong) with the screen on and unlocked.", json!({
            "path": {"type": "string", "description": "Absolute path of the .apk / .hap / .hsp on this computer"},
            "grant": {"type": "boolean", "description": "Grant all runtime permissions"},
            "downgrade": {"type": "boolean", "description": "Allow installing an older version"}
        }), &["path"], false),
        t("push_file", "Copy a file or folder from this computer to the device.", json!({
            "local": {"type": "string", "description": "Absolute path on this computer"},
            "remote": {"type": "string", "description": "Destination path on the device, e.g. /sdcard/Download/"}
        }), &["local", "remote"], false),
        t("pull_file", "Copy a file from the device to this computer (overwrites the local file).", json!({
            "remote": {"type": "string", "description": "Path on the device"},
            "local": {"type": "string", "description": "Absolute destination path on this computer"}
        }), &["remote", "local"], false),
        t("logcat", "Read recent device logs (newest last).", json!({
            "lines": {"type": "integer", "description": "Default 200, max 2000"},
            "level": {"type": "string", "enum": ["V", "D", "I", "W", "E", "F"], "description": "Minimum level"},
            "package": {"type": "string", "description": "Only this running app"},
            "grep": {"type": "string", "description": "Case-insensitive text filter"}
        }), &[], true),
        t("perf", "Performance snapshot of the foreground app (≈1 s): FPS, app/device CPU, memory, CPU/battery temperature, battery level.", json!({}), &[], true),
        t("shell", "Run a read-only adb shell query (dumpsys, getprop, pm list, settings get, cat, ls, ps, top…, optionally piped to grep/head/tail). Commands that change the device are rejected.", json!({
            "command": {"type": "string"}
        }), &["command"], true),
        t("wait", "Wait for animations or loading to finish.", json!({"seconds": {"type": "number", "description": "0.1–30, default 1"}}), &[], true),
    ])
}

/// 本机插件注册的工具（名字为 `<插件id>__<名称>`）。
/// SPEC 7 之后插件能作用于所有电脑上的设备，插件工具只在本机执行，不再合并远程电脑的插件工具。
fn plugin_tools(st: &AppState) -> Vec<Value> {
    crate::plugins::mcp_tools(st).into_iter().map(|t| with_device(&t)).collect()
}

/// 插件工具也接受 `device` 参数（复用 list_devices 的设备 id）
fn with_device(tool: &Value) -> Value {
    let mut t = tool.clone();
    if !t.get("inputSchema").map(|s| s.is_object()).unwrap_or(false) {
        t["inputSchema"] = json!({"type": "object", "properties": {}, "required": []});
    }
    let schema = t["inputSchema"].as_object_mut().unwrap();
    if !schema.get("properties").map(|p| p.is_object()).unwrap_or(false) {
        schema.insert("properties".into(), json!({}));
    }
    schema["properties"].as_object_mut().unwrap().entry("device").or_insert(json!({
        "type": "string",
        "description": "Device id from list_devices. May be omitted when exactly one device is available."
    }));
    t
}

/// 完整工具列表：内置工具 + 本机插件工具
async fn all_tools(st: &AppState) -> Value {
    let mut base = TOOLS.clone();
    let extra = plugin_tools(st);
    if let (Some(arr), true) = (base.as_array_mut(), !extra.is_empty()) {
        arr.extend(extra);
    }
    base
}

/// 所有设备：(设备 id, 所在电脑名, 远程电脑 id, serial, model, state)
async fn all_devices(st: &AppState) -> (Vec<(String, String, Option<String>, String, String, String)>, Vec<String>) {
    let (local, remotes) = tokio::join!(crate::local_devices(st), async {
        // Bound fan-out, preserve the configured order even if nodes respond out of order.
        stream::iter(st.peers.list_all().await)
            .map(|p| async move {
                let result = peers::get_json(&p, "/api/devices").await;
                (p, result)
            })
            .buffered(12)
            .collect::<Vec<_>>()
            .await
    });
    let mut out = Vec::new();
    let mut errors = Vec::new();
    match local {
        Ok(list) => {
            for d in list {
                out.push((d.serial.clone(), st.cfg.name.clone(), None, d.serial, d.model, d.state));
            }
        }
        Err(e) => errors.push(format!("{}: {e}", st.cfg.name)),
    }
    for (p, result) in remotes {
        match result {
            Ok(v) => {
                for d in v.as_array().into_iter().flatten() {
                    let serial = d["serial"].as_str().unwrap_or("").to_string();
                    let model = d["model"].as_str().unwrap_or("").to_string();
                    let state = d["state"].as_str().unwrap_or("").to_string();
                    out.push((format!("{}/{serial}", p.id), p.name.clone(), Some(p.id.clone()), serial, model, state));
                }
            }
            Err(e) => errors.push(format!("{}: {e}", p.name)),
        }
    }
    (out, errors)
}

/// A local serial takes precedence over a remote alias. A qualified ID must only
/// contact its owner. Unknown bare serials still need global disambiguation.
async fn exact_device(st: &AppState, id: &str, require_ready: bool) -> Result<Option<(Option<String>, String)>, String> {
    let check = |state: &str| {
        if require_ready && state != "device" {
            Err(format!("Device {id} is not ready (state: {state})."))
        } else {
            Ok(())
        }
    };
    if let Ok(local) = crate::local_devices(st).await {
        if let Some(d) = local.into_iter().find(|d| d.serial == id) {
            check(&d.state)?;
            return Ok(Some((None, d.serial)));
        }
    }
    if let Some((host, serial)) = id.split_once('/') {
        if let Some(peer) = st.peers.get(host).await {
            let devices = peers::get_json(&peer, "/api/devices").await?;
            let d = devices.as_array().into_iter().flatten().find(|d| d["serial"] == serial)
                .ok_or_else(|| format!("Device {id} not found; call list_devices."))?;
            check(d["state"].as_str().unwrap_or(""))?;
            return Ok(Some((Some(peer.id), serial.into())));
        }
    }
    Ok(None)
}

/// 设备 id → (远程电脑 id, serial)
async fn resolve(st: &AppState, device: Option<&str>) -> Result<(Option<String>, String), String> {
    if let Some(id) = device.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(v) = exact_device(st, id, true).await? {
            return Ok(v);
        }
    }
    let (list, _) = all_devices(st).await;
    let ready: Vec<_> = list.iter().filter(|d| d.5 == "device").collect();
    match device.map(str::trim).filter(|s| !s.is_empty()) {
        None => match ready.as_slice() {
            [d] => Ok((d.2.clone(), d.3.clone())),
            [] => Err("No device is available. Connect a device and call list_devices.".into()),
            _ => Err("Several devices are available; pass `device` (see list_devices).".into()),
        },
        Some(id) => {
            if let Some(d) = list.iter().find(|d| d.0 == id || (d.2.is_none() && d.3 == id)) {
                return if d.5 == "device" { Ok((d.2.clone(), d.3.clone())) } else { Err(format!("Device {id} is not ready (state: {}).", d.5)) };
            }
            // 只给了 serial：在所有电脑中唯一匹配也可以
            let m: Vec<_> = list.iter().filter(|d| d.3 == id).collect();
            match m.as_slice() {
                [d] if d.5 == "device" => Ok((d.2.clone(), d.3.clone())),
                [d] => Err(format!("Device {id} is not ready (state: {}).", d.5)),
                _ => Err(format!("Device {id} not found; call list_devices.")),
            }
        }
    }
}

/// 插件工具的 `device` 参数 → SPEC 7.1 的设备标识（本机 serial，远程 `<peerId>/<serial>`）
async fn plugin_device(st: &AppState, device: Option<&str>) -> Result<Option<String>, String> {
    if let Some(id) = device.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(_) = exact_device(st, id, false).await? {
            return Ok(Some(id.to_owned()));
        }
    }
    let (list, _) = all_devices(st).await;
    let ready: Vec<_> = list.iter().filter(|d| d.5 == "device").collect();
    match device.map(str::trim).filter(|s| !s.is_empty()) {
        // 没给设备：只有一台在线设备时用它，否则由插件自己处理 nil
        None => Ok(match ready.as_slice() {
            [d] => Some(d.0.clone()),
            _ => None,
        }),
        Some(id) => {
            if let Some(d) = list.iter().find(|d| d.0 == id) {
                return Ok(Some(d.0.clone()));
            }
            // 只给了原始 serial：唯一匹配也可以
            let m: Vec<_> = list.iter().filter(|d| d.3 == id).collect();
            match m.as_slice() {
                [d] => Ok(Some(d.0.clone())),
                _ => Err(format!("Device {id} not found; call list_devices.")),
            }
        }
    }
}

async fn call(st: &AppState, name: &str, mut args: Value, manage: bool) -> Value {
    let err = |msg: String| json!({"content": [{"type": "text", "text": msg}], "isError": true});
    if !args.is_object() {
        args = json!({});
    }
    // 插件工具在 A（这台电脑）上执行，设备标识按 SPEC 7.1 传给插件（不转发到远程电脑）
    if crate::plugins::is_plugin_tool(st, name) {
        let device = args.get("device").and_then(|v| v.as_str()).map(String::from);
        let serial = match plugin_device(st, device.as_deref()).await {
            Ok(s) => s,
            Err(e) => return err(e),
        };
        args["serial"] = match serial {
            Some(s) => json!(s),
            None => Value::Null,
        };
        return match crate::plugins::mcp_call(st, name, &args).await {
            Ok(content) => Value::Object([("content".into(), Value::Array(content))].into_iter().collect()),
            Err(e) => err(e),
        };
    }
    if name == "list_devices" {
        let (list, errors) = all_devices(st).await;
        let mut lines: Vec<String> = list
            .iter()
            .map(|(id, host, _, _, model, state)| {
                let m = if model.is_empty() { String::new() } else { format!(" {model}") };
                let s = if state == "device" { String::new() } else { format!(" ({state})") };
                format!("- {id}{m} — on {host}{s}")
            })
            .collect();
        if lines.is_empty() {
            lines.push("No devices.".into());
        }
        for e in errors {
            lines.push(format!("(unreachable: {e})"));
        }
        return json!({"content": [{"type": "text", "text": lines.join("\n")}]});
    }
    if !TOOLS.as_array().unwrap().iter().any(|t| t["name"] == name) {
        return err(format!("Unknown tool: {name}"));
    }
    // 传文件 / 安装工具用的是这台电脑上的路径：需要这台电脑的管理权限（本机、--token、管理级授权）
    if needs_host_paths(name) && !manage {
        return err(tr!("需要这台电脑的管理权限才能传文件 / 安装 APK", "Managing this computer is required to transfer files or install APKs"));
    }
    let device = args.get("device").and_then(|v| v.as_str()).map(String::from);
    let (peer, serial) = match resolve(st, device.as_deref()).await {
        Ok(v) => v,
        Err(e) => return err(e),
    };
    args["serial"] = json!(serial);
    if needs_host_paths(name) {
        if crate::ios::matches(&serial) { return err("iOS does not support this tool".into()); }
        return file_tool(st, peer, &serial, name, &args).await;
    }
    run_on(st, peer, name, &args).await
}

/// 需要这台电脑上路径的工具（安装 / 传文件）
fn needs_host_paths(name: &str) -> bool {
    matches!(name, "install_apk" | "push_file" | "pull_file")
}

/// 安装 / 传文件：文件在这台电脑上，由这里直接传给设备（远程设备经对方电脑转发）
async fn file_tool(st: &AppState, peer: Option<String>, serial: &str, name: &str, args: &Value) -> Value {
    let err = |msg: String| json!({"content": [{"type": "text", "text": msg}], "isError": true});
    let s = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let file = |p: &str| std::path::Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let (op, label, q) = match name {
        "install_apk" => (
            "install",
            tr!("安装 {0}", "Install {0}", file(&s("path"))),
            json!({"path": s("path"), "replace": true, "grant": args["grant"].as_bool().unwrap_or(false), "downgrade": args["downgrade"].as_bool().unwrap_or(false)}),
        ),
        "push_file" => ("push", tr!("传到手机：{0}", "Send to device: {0}", file(&s("local"))), json!({"local": s("local"), "remote": s("remote")})),
        _ => ("pull", tr!("从手机取出：{0}", "Copy from device: {0}", file(&s("remote"))), json!({"local": s("local"), "remote": s("remote")})),
    };
    // 设备所在电脑检查暂停并在投屏窗口提示（旧版远程电脑没有这个工具，跳过）
    let a = run_on(st, peer.clone(), "announce", &json!({"serial": serial, "label": label})).await;
    if a["isError"] == true {
        let msg = a["content"][0]["text"].as_str().unwrap_or("");
        if !(msg.contains("announce") && (msg.starts_with("Unknown tool") || msg.starts_with("未知工具"))) {
            return a;
        }
    }
    let id = match &peer {
        Some(p) => format!("{p}/{serial}"),
        None => serial.to_string(),
    };
    let r = crate::plugins::file_op(st, &id, op, &q).await;
    match (name, r) {
        (_, Err(e)) => err(e),
        ("install_apk", Ok(Value::String(pkg))) => json!({"content": [{"type": "text", "text": format!("Installed {pkg}")}]}),
        ("install_apk", Ok(Value::Null)) => json!({"content": [{"type": "text", "text": "Installed (updated an existing app)"}]}),
        // 鸿蒙设备：经手机上的安卓应用兼容容器安装
        ("install_apk", Ok(_)) => json!({"content": [{"type": "text", "text": "Installed on the HarmonyOS device through its Android compatibility app"}]}),
        ("push_file", Ok(_)) => json!({"content": [{"type": "text", "text": format!("Copied to {}", s("remote"))}]}),
        (_, Ok(_)) => json!({"content": [{"type": "text", "text": format!("Saved to {}", s("local"))}]}),
    }
}

/// 在设备所在的电脑上执行一个 Agent 工具
async fn run_on(st: &AppState, peer: Option<String>, name: &str, args: &Value) -> Value {
    let err = |msg: String| json!({"content": [{"type": "text", "text": msg}], "isError": true});
    match peer {
        None => match agent::exec(st, name, args).await {
            Ok(content) => Value::Object([("content".into(), Value::Array(content))].into_iter().collect()),
            Err(e) => err(e),
        },
        Some(id) => {
            let Some(p) = st.peers.get(&id).await else { return err(format!("Remote computer {id} not found")) };
            let body = json!({"tool": name, "args": args}).to_string();
            match peers::forward(&p, "POST", if crate::i18n::is_en() { "/api/agent/exec?lang=en" } else { "/api/agent/exec?lang=zh" }, body.as_bytes(), Duration::from_secs(120)).await {
                Ok((200, b)) => serde_json::from_slice(&b).unwrap_or_else(|_| err("Invalid reply from the remote computer".into())),
                Ok((404, _)) => err(format!("{} runs an older DroidBridge without AI tools; update it first.", p.name)),
                Ok((code, b)) => err(format!("{} returned HTTP {code}: {}", p.name, String::from_utf8_lossy(&b))),
                Err(e) => err(e),
            }
        }
    }
}

async fn rpc(st: &AppState, msg: &Value, manage: bool) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    // 通知（没有 id）不需要回复
    let id = id?;
    let ok = |result: Value| {
        let mut reply = json!({"jsonrpc": "2.0", "id": id});
        reply["result"] = result;
        reply
    };
    let fail = |code: i32, m: &str| json!({"jsonrpc": "2.0", "id": id.clone(), "error": {"code": code, "message": m}});
    Some(match method {
        "initialize" => {
            let asked = msg["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL);
            let ver = if ["2024-11-05", "2025-03-26", "2025-06-18"].contains(&asked) { asked } else { PROTOCOL };
            ok(json!({
                "protocolVersion": ver,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "droidbridge", "title": "DroidBridge", "version": env!("CARGO_PKG_VERSION")},
                "instructions": instructions(),
            }))
        }
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({"tools": all_tools(st).await})),
        "tools/call" => {
            let p = &msg["params"];
            let name = p["name"].as_str().unwrap_or("");
            ok(call(st, name, p.get("arguments").cloned().unwrap_or(json!({})), manage).await)
        }
        "resources/list" => ok(json!({"resources": []})),
        "prompts/list" => ok(json!({"prompts": []})),
        _ => fail(-32601, &format!("Method not found: {method}")),
    })
}

pub async fn handle(State(st): State<Arc<AppState>>, ident: Option<axum::Extension<crate::access::Ident>>, body: axum::body::Bytes) -> Response {
    let manage = ident.as_ref().is_some_and(|e| e.0.manage);
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return Json(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}})).into_response();
    };
    let reply = if let Some(batch) = v.as_array() {
        let mut out = Vec::new();
        for m in batch {
            if let Some(r) = rpc(&st, m, manage).await {
                out.push(r);
            }
        }
        (!out.is_empty()).then_some(Value::Array(out))
    } else {
        rpc(&st, &v, manage).await
    };
    match reply {
        Some(r) => ([(header::CONTENT_TYPE, "application/json")], r.to_string()).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

/// 不提供服务端推送（SSE）与会话删除
pub async fn handle_get() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "POST")]).into_response()
}

// ============================================================================
// stdio 桥接（`--mcp`）：把 stdin/stdout 的 JSON-RPC 转发到运行中的 HTTP /mcp
// ============================================================================

const SERVER_INFO_FILE: &str = "server.json";

/// 自动唤醒时保留网络和安全模式限制。不要持久化令牌、完整命令行或 --open。
pub fn write_server_info(cfg: &crate::Config, port: u16) {
    let v = json!({
        "port": port, "pid": std::process::id(), "bind": cfg.bind,
        "https_port": cfg.https_port, "discovery": cfg.discovery,
        "no_plugins": cfg.no_plugins, "requires_token": cfg.token.is_some(),
        "ephemeral": cfg.port == 0
    });
    if let Err(e) = std::fs::write(cfg.data_dir.join(SERVER_INFO_FILE), v.to_string()) {
        tracing::warn!("save {SERVER_INFO_FILE}: {e}");
    }
}

fn read_server_info(data_dir: &std::path::Path) -> Option<Value> {
    let b = std::fs::read(data_dir.join(SERVER_INFO_FILE)).ok()?;
    serde_json::from_slice(&b).ok()
}

fn read_server_port(data_dir: &std::path::Path) -> Option<u16> {
    let port = read_server_info(data_dir)?.get("port")?.as_u64()?;
    u16::try_from(port).ok().filter(|&p| p > 0)
}

/// 自动重启用的目标端口：跳过上次因端口冲突回退的随机端口，避免与默认端口实例双开。
fn read_restart_port(data_dir: &std::path::Path) -> Option<u16> {
    let info = read_server_info(data_dir)?;
    if info["ephemeral"] == true {
        return None;
    }
    let port = info.get("port")?.as_u64()?;
    u16::try_from(port).ok().filter(|&p| p > 0)
}

/// 本机 stdio 桥接配置（给 `/api/info` 的本机请求展示和生成 AI 配置指令）
pub fn local_stdio_spec(data_dir: &std::path::Path, port: u16) -> Option<Value> {
    let exe = std::env::current_exe().ok()?;
    // 本机 Agent 在配置时用 pid 向系统查询路径，工作台和复制内容都无需包含目录。
    let cmd = exe.file_name()?.to_str()?;
    let mut args = vec!["--mcp".to_string()];
    let def_dir = crate::default_data_dir();
    let same_dir = data_dir == def_dir
        || (std::fs::canonicalize(data_dir).ok().zip(std::fs::canonicalize(&def_dir).ok()).is_some_and(|(a, b)| a == b));
    if !same_dir {
        args.push("--port".into());
        args.push(port.to_string());
    }
    Some(json!({ "pid": std::process::id(), "command": cmd, "args": args }))
}

const MCP_STDIO_HELP: &str = "DroidBridge MCP stdio bridge

Usage: droidbridge --mcp [options]

The desktop edition starts in the tray on the first local request if needed.
The server edition and explicit URLs require a running service.

  --url <url>      Target DroidBridge MCP URL (default: auto-discover local server)
  --port <port>    Target local DroidBridge HTTP port (default: from server.json or 8730)
  --token <token>  Access token (or DROIDBRIDGE_TOKEN env)
  --data <dir>     Data directory to read server.json from
  --lang <zh|en>   Response language (zh or en)
  -h, --help       Show this help
";

#[derive(Debug, Clone)]
struct StdioOpts {
    url: Option<String>,
    port: Option<u16>,
    token: Option<String>,
    data_dir: std::path::PathBuf,
    lang: Option<String>,
}

fn parse_stdio_args(args: &[String]) -> Result<Option<StdioOpts>, String> {
    let mut url = std::env::var("DROIDBRIDGE_URL").ok().filter(|s| !s.trim().is_empty());
    let mut port = None;
    let mut token = std::env::var("DROIDBRIDGE_TOKEN").ok().filter(|s| !s.trim().is_empty());
    let mut data_dir = None;
    let mut lang = None;

    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |flag: &str| it.next().cloned().ok_or_else(|| format!("{flag} requires a value"));
        match a.as_str() {
            "--mcp" => {}
            "--url" => url = Some(val("--url")?),
            "--port" => port = Some(val("--port")?.parse::<std::num::NonZeroU16>().map_err(|_| "Invalid --port".to_string())?.get()),
            "--token" => token = Some(val("--token")?).filter(|t| !t.is_empty()),
            "--data" => data_dir = Some(std::path::PathBuf::from(val("--data")?)),
            "--lang" => lang = Some(val("--lang")?),
            "-h" | "--help" => return Ok(None),
            other => return Err(format!("Unknown option for --mcp: {other}\n\n{MCP_STDIO_HELP}")),
        }
    }
    Ok(Some(StdioOpts {
        url,
        port,
        token,
        data_dir: data_dir.unwrap_or_else(crate::default_data_dir),
        lang,
    }))
}

/// 只有桌面版入口可以用当前可执行文件启动托盘，服务版即使带 desktop 特性也不能这样做。
pub fn stdio_hook(desktop: bool) -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if !args.iter().any(|a| a == "--mcp") {
        return None;
    }
    let opts = match parse_stdio_args(&args) {
        Ok(Some(o)) => o,
        Ok(None) => {
            eprint!("{MCP_STDIO_HELP}");
            return Some(0);
        }
        Err(e) => {
            eprintln!("{e}");
            return Some(2);
        }
    };
    let target = Arc::new(StdioTarget::new(opts, desktop));
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    run_stdio_io(target, stdin.lock(), stdout);
    Some(0)
}

/// 规范化用户传入的 `--url`：允许写 `http://host:8730` 或 `http://host:8730/mcp`
fn normalize_mcp_url(raw: &str) -> String {
    let s = raw.trim().trim_end_matches('/');
    if s.is_empty() {
        return format!("http://127.0.0.1:{}/mcp", peers::DEFAULT_PORT);
    }
    let after_scheme = s.find("://").map(|i| &s[i + 3..]).unwrap_or(s);
    if !after_scheme.contains('/') {
        format!("{s}/mcp")
    } else {
        s.to_string()
    }
}

fn is_loopback_url(url: &str) -> bool {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if let Some(h) = authority.strip_prefix('[') {
        h.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let host = host.to_ascii_lowercase();
    host == "127.0.0.1" || host == "localhost" || host == "::1"
}

fn ureq_agent(url: &str, connect_timeout: Duration, global_timeout: Duration) -> ureq::Agent {
    let mut b = ureq::Agent::config_builder()
        .timeout_connect(Some(connect_timeout))
        .timeout_global(Some(global_timeout))
        .http_status_as_error(false);
    if is_loopback_url(url) {
        b = b.proxy(None);
    }
    b.build().into()
}

/// 探测本机端口上是否在运行 DroidBridge
fn probe_local_sync(port: u16) -> bool {
    let url = format!("http://127.0.0.1:{port}/api/info");
    let agent = ureq_agent(&url, Duration::from_millis(800), Duration::from_millis(1500));
    let Ok(resp) = agent.get(&url).call() else {
        return false;
    };
    if resp.status().as_u16() != 200 {
        return false;
    }
    let Ok(body) = resp.into_body().read_to_string() else {
        return false;
    };
    serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("app").and_then(|a| a.as_str()).map(|a| a == "droidbridge"))
        .unwrap_or(false)
}

fn tray_command(opts: &StdioOpts, port: u16) -> Result<std::process::Command, String> {
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    cmd.arg("--start-in-tray").arg("--data").arg(&opts.data_dir)
        .arg("--port").arg(port.to_string())
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(last) = read_server_info(&opts.data_dir) {
        if last["requires_token"] == true {
            let token = opts.token.as_ref().ok_or("DroidBridge requires DROIDBRIDGE_TOKEN to restart.")?;
            cmd.env("DROIDBRIDGE_TOKEN", token);
        }
        if let Some(bind) = last["bind"].as_str() {
            if !matches!(bind, "127.0.0.1" | "0.0.0.0") {
                return Err("DroidBridge was not bound to IPv4 loopback. Start it manually.".into());
            }
            cmd.arg("--bind").arg(bind);
        }
        if let Some(https) = last["https_port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            cmd.arg("--https-port").arg(https.to_string());
        }
        if last["discovery"] == false {
            cmd.arg("--no-discovery");
        }
        if last["no_plugins"] == true {
            cmd.arg("--no-plugins");
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    Ok(cmd)
}

/// 多个客户端可能同时初始化。用数据目录内的系统文件锁串行启动，进程退出自动释放。
fn ensure_desktop(opts: &StdioOpts) -> Result<u16, String> {
    use std::fs::{File, TryLockError};
    use std::time::Instant;

    let find_running = || {
        if let Some(p) = opts.port {
            return probe_local_sync(p).then_some(p);
        }
        let mut ports = Vec::new();
        if let Some(p) = read_server_port(&opts.data_dir) {
            ports.push(p);
        }
        if !ports.contains(&peers::DEFAULT_PORT) {
            ports.push(peers::DEFAULT_PORT);
        }
        ports.into_iter().find(|&p| probe_local_sync(p))
    };
    if let Some(p) = find_running() {
        return Ok(p);
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    let pause = || {
        if Instant::now() >= deadline {
            return Err("Timed out waiting for DroidBridge to start. Check desktop.log and the local port.".to_string());
        }
        std::thread::sleep(Duration::from_millis(120));
        Ok(())
    };
    let io_error = |e| format!("Cannot start DroidBridge in the system tray: {e}");
    std::fs::create_dir_all(&opts.data_dir).map_err(io_error)?;
    let lock = File::options().create(true).truncate(false).write(true)
        .open(opts.data_dir.join("mcp-start.lock")).map_err(io_error)?;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => pause()?,
            Err(TryLockError::Error(e)) => return Err(io_error(e)),
        }
    }
    // 等锁期间另一个 Agent 可能已经启动了工作台。
    if let Some(p) = find_running() {
        return Ok(p);
    }
    let port = opts.port.or_else(|| read_restart_port(&opts.data_dir)).unwrap_or(peers::DEFAULT_PORT);
    let mut child = tray_command(opts, port)?.spawn().map_err(io_error)?;
    let mut compete_deadline: Option<Instant> = None;
    loop {
        pause()?;
        if probe_local_sync(port) {
            #[cfg(unix)]
            if compete_deadline.is_none() {
                std::thread::spawn(move || { let _ = child.wait(); });
            }
            return Ok(port);
        }
        if let Some(limit) = compete_deadline {
            if Instant::now() >= limit {
                return Err(format!("DroidBridge failed to start on port {port}. Check desktop.log and the local port."));
            }
        } else if let Some(status) = child.try_wait().map_err(io_error)? {
            if !status.success() {
                return Err(format!("DroidBridge failed to start on port {port}. Check desktop.log and the local port."));
            }
            // 托盘进程遇到 AddrInUse 时以 0 退出：可能是手动启动正在初始化，短暂等待原端口就绪。
            compete_deadline = Some((Instant::now() + Duration::from_secs(5)).min(deadline));
        }
    }
}

struct StdioTarget {
    opts: StdioOpts,
    desktop: bool,
    cached_url: std::sync::Mutex<Option<String>>,
}

impl StdioTarget {
    fn new(opts: StdioOpts, desktop: bool) -> Self {
        Self { opts, desktop, cached_url: std::sync::Mutex::new(None) }
    }

    fn is_auto(&self) -> bool {
        !self.desktop && self.opts.url.is_none() && self.opts.port.is_none()
    }

    fn resolve_url(&self, force_refresh: bool) -> Result<String, String> {
        if let Some(u) = &self.opts.url {
            return Ok(normalize_mcp_url(u));
        }
        // 在发送工具调用前确认服务可用，避免为了唤醒而重放已执行的操作。
        if self.desktop {
            let port = ensure_desktop(&self.opts)?;
            return Ok(format!("http://127.0.0.1:{port}/mcp"));
        }
        if let Some(p) = self.opts.port {
            return Ok(format!("http://127.0.0.1:{p}/mcp"));
        }
        if !force_refresh {
            if let Some(u) = self.cached_url.lock().unwrap().clone() {
                return Ok(u);
            }
        }
        let mut ports = Vec::new();
        if let Some(p) = read_server_port(&self.opts.data_dir) {
            ports.push(p);
        }
        if !ports.contains(&peers::DEFAULT_PORT) {
            ports.push(peers::DEFAULT_PORT);
        }
        for p in ports {
            if probe_local_sync(p) {
                let u = format!("http://127.0.0.1:{p}/mcp");
                *self.cached_url.lock().unwrap() = Some(u.clone());
                return Ok(u);
            }
        }
        *self.cached_url.lock().unwrap() = None;
        Err("DroidBridge is not running locally. Start DroidBridge and try again.".into())
    }

    fn post_once(&self, url: &str, payload: &str) -> Result<(u16, String), String> {
        let agent = ureq_agent(url, Duration::from_secs(5), Duration::from_secs(180));
        let mut req = agent.post(url).header("Content-Type", "application/json");
        if let Some(t) = &self.opts.token {
            req = req.header("Authorization", &format!("Bearer {t}"));
        }
        if let Some(lang) = &self.opts.lang {
            req = req.header("X-Lang", lang.as_str());
        }
        let resp = req.send(payload).map_err(|e| e.to_string())?;
        let code = resp.status().as_u16();
        let text = resp.into_body().read_to_string().map_err(|e| e.to_string())?;
        Ok((code, text))
    }

    fn forward_line(&self, line: &str) -> Option<String> {
        let parsed: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                return Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}).to_string());
            }
        };
        let ids = request_ids(&parsed);
        let url = match self.resolve_url(false) {
            Ok(u) => u,
            Err(e) => return error_for_ids(&ids, -32000, &e),
        };
        let res = match self.post_once(&url, line) {
            Ok(r) => Ok(r),
            Err(first_err) if self.is_auto() => match self.resolve_url(true) {
                Ok(new_url) => self.post_once(&new_url, line),
                Err(_) => Err(first_err),
            },
            Err(e) => Err(e),
        };
        match res {
            Ok((202, _)) => None,
            Ok((200, body)) => {
                let trimmed = body.trim();
                if trimmed.is_empty() {
                    return None;
                }
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(v) => Some(v.to_string()),
                    Err(_) => Some(trimmed.replace(['\r', '\n'], " ")),
                }
            }
            Ok((code, body)) => {
                let detail = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| body.trim().chars().take(240).collect());
                let rpc_code = if code == 401 || code == 403 { -32001 } else { -32000 };
                let msg = if detail.is_empty() {
                    format!("DroidBridge returned HTTP {code}")
                } else {
                    format!("DroidBridge returned HTTP {code}: {detail}")
                };
                error_for_ids(&ids, rpc_code, &msg)
            }
            Err(e) => error_for_ids(
                &ids,
                -32000,
                &format!("Cannot reach DroidBridge ({url}): {e}. Make sure DroidBridge is running."),
            ),
        }
    }
}

/// 提取需要响应的 JSON-RPC id 列表；通知返回空
fn request_ids(v: &Value) -> Vec<Value> {
    if let Some(arr) = v.as_array() {
        arr.iter().filter_map(|m| m.get("id").cloned()).collect()
    } else if let Some(id) = v.get("id") {
        vec![id.clone()]
    } else {
        Vec::new()
    }
}

fn error_for_ids(ids: &[Value], code: i32, message: &str) -> Option<String> {
    match ids {
        [] => None,
        [id] => Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()),
        many => {
            let arr: Vec<Value> = many
                .iter()
                .map(|id| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
                .collect();
            Some(Value::Array(arr).to_string())
        }
    }
}

fn run_stdio_io<R: std::io::BufRead, W: std::io::Write + Send + 'static>(target: Arc<StdioTarget>, mut reader: R, writer: W) {
    let out = Arc::new(std::sync::Mutex::new(writer));
    let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = buf.trim().to_string();
                if line.is_empty() {
                    continue;
                }
                handles.retain(|h| !h.is_finished());
                let t = target.clone();
                let w = out.clone();
                handles.push(std::thread::spawn(move || {
                    if let Some(reply) = t.forward_line(&line) {
                        let mut guard = w.lock().unwrap();
                        let _ = writeln!(guard, "{reply}");
                        let _ = guard.flush();
                    }
                }));
            }
        }
    }
    for h in handles {
        let _ = h.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_path_tools_need_manage() {
        assert!(needs_host_paths("install_apk") && needs_host_paths("push_file") && needs_host_paths("pull_file"));
        assert!(!needs_host_paths("tap") && !needs_host_paths("list_devices") && !needs_host_paths("read_screen"));
    }

    #[test]
    fn tool_schemas() {
        let t = tools();
        let names: Vec<&str> = t.as_array().unwrap().iter().map(|x| x["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"read_screen") && names.contains(&"tap") && names.contains(&"type_text"));
        for x in t.as_array().unwrap() {
            assert_eq!(x["inputSchema"]["type"], "object");
            let has_dev = x["inputSchema"]["properties"].get("device").is_some();
            assert_eq!(has_dev, x["name"] != "list_devices");
        }
    }

    #[test]
    fn normalize_url_and_loopback() {
        assert_eq!(normalize_mcp_url("http://127.0.0.1:8730"), "http://127.0.0.1:8730/mcp");
        assert_eq!(normalize_mcp_url("http://127.0.0.1:8730/"), "http://127.0.0.1:8730/mcp");
        assert_eq!(normalize_mcp_url("http://127.0.0.1:8730/mcp"), "http://127.0.0.1:8730/mcp");
        assert_eq!(normalize_mcp_url("https://db.example.com/custom/mcp"), "https://db.example.com/custom/mcp");
        assert!(is_loopback_url("http://127.0.0.1:8730/mcp"));
        assert!(is_loopback_url("http://localhost:8730/mcp"));
        assert!(is_loopback_url("http://[::1]:8730/mcp"));
        assert!(!is_loopback_url("http://192.168.1.5:8730/mcp"));
    }

    #[test]
    fn local_stdio_spec_omits_host_paths() {
        let dir = crate::default_data_dir();
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_str().unwrap();
        assert_eq!(local_stdio_spec(&dir, 9123).unwrap(), json!({
            "pid": std::process::id(), "command": name, "args": ["--mcp"]
        }));
        let custom = dir.join("private-profile");
        assert_eq!(local_stdio_spec(&custom, 9123).unwrap(), json!({
            "pid": std::process::id(), "command": name, "args": ["--mcp", "--port", "9123"]
        }));
    }

    #[test]
    fn tray_start_preserves_local_settings_without_saving_secrets() {
        let dir = std::env::temp_dir().join(format!("droidbridge-mcp-test-{}", crate::access::new_token()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_server_port(&dir), None);
        let cfg = crate::Config::from_args([
            "--data", dir.to_str().unwrap(), "--bind", "127.0.0.1", "--https-port", "0",
            "--no-plugins", "--token", "sensitive-test-token",
        ].map(String::from)).unwrap().unwrap();
        write_server_info(&cfg, 9123);
        assert_eq!(read_server_port(&dir), Some(9123));
        assert_eq!(read_restart_port(&dir), Some(9123));
        assert!(!read_server_info(&dir).unwrap().to_string().contains("sensitive-test-token"));
        let mut opts = StdioOpts { data_dir: dir.clone(), port: None, url: None, lang: None, token: None };
        assert!(tray_command(&opts, 9123).is_err());
        opts.token = cfg.token;
        let cmd = tray_command(&opts, 9123).unwrap();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(args, [
            "--start-in-tray", "--data", dir.to_str().unwrap(), "--port", "9123",
            "--bind", "127.0.0.1", "--https-port", "0", "--no-discovery", "--no-plugins",
        ]);
        // 端口冲突回退到随机端口（--port 0）时：运行期仍可发现，但自动重启应回到默认端口。
        let eph = crate::Config::from_args(["--data", dir.to_str().unwrap(), "--port", "0"].map(String::from)).unwrap().unwrap();
        write_server_info(&eph, 54321);
        assert_eq!(read_server_port(&dir), Some(54321));
        assert_eq!(read_restart_port(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stdio_bridge_forwards_and_discovers_port() {
        use axum::routing::{get, post};
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let dir = std::env::temp_dir().join(format!("droidbridge-mcp-bridge-{}", crate::access::new_token()));
        std::fs::create_dir_all(&dir).unwrap();

        let (port, shutdown_tx) = rt.block_on(async {
            let app = axum::Router::new()
                .route("/api/info", get(|| async { axum::Json(json!({"app": "droidbridge"})) }))
                .route("/mcp", post(|body: axum::body::Bytes| async move {
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    if v.get("id").is_none() {
                        return StatusCode::ACCEPTED.into_response();
                    }
                    let id = v["id"].clone();
                    let method = v["method"].as_str().unwrap_or("");
                    let result = match method {
                        "initialize" => json!({"protocolVersion": PROTOCOL, "serverInfo": {"name": "droidbridge"}}),
                        "ping" => json!({}),
                        _ => json!({"echo": method}),
                    };
                    ([(header::CONTENT_TYPE, "application/json")], json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()).into_response()
                }));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).with_graceful_shutdown(async { let _ = rx.await; }).await;
            });
            (port, tx)
        });

        // 兼容只有 port / pid 的旧版 server.json。
        std::fs::write(dir.join(SERVER_INFO_FILE), json!({"port":port,"pid":42}).to_string()).unwrap();
        let desktop = StdioTarget::new(StdioOpts {
            url: None, port: None, token: None, data_dir: dir.clone(), lang: None,
        }, true);
        assert_eq!(desktop.resolve_url(false).unwrap(), format!("http://127.0.0.1:{port}/mcp"));
        assert!(!dir.join("mcp-start.lock").exists());
        let target = Arc::new(StdioTarget::new(StdioOpts {
            url: None,
            port: None,
            token: None,
            data_dir: dir.clone(),
            lang: None,
        }, false));

        // 1. initialize + notification (no output) + ping + invalid json
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
            "not-json\n",
        );
        let shared_buf = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        struct BufWriter(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        run_stdio_io(target.clone(), std::io::Cursor::new(input.as_bytes()), BufWriter(shared_buf.clone()));

        let out = String::from_utf8(shared_buf.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = out.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        // notification must NOT emit a line, so 3 replies total
        assert_eq!(lines.len(), 3, "got: {out}");
        assert!(lines.iter().any(|v| v["id"] == 1 && v["result"]["serverInfo"]["name"] == "droidbridge"));
        assert!(lines.iter().any(|v| v["id"] == 2 && v["result"] == json!({})));
        assert!(lines.iter().any(|v| v["id"].is_null() && v["error"]["code"] == -32700));

        // 2. When server is down, request gets JSON-RPC error and notification stays silent
        let _ = shutdown_tx.send(());
        drop(rt);
        let dead_target = StdioTarget::new(StdioOpts {
            url: Some("http://127.0.0.1:1/mcp".into()),
            port: None,
            token: None,
            data_dir: dir.clone(),
            lang: None,
        }, true);
        assert!(dead_target.forward_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        let err_reply: Value = serde_json::from_str(&dead_target.forward_line(r#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#).unwrap()).unwrap();
        assert_eq!(err_reply["id"], 9);
        assert_eq!(err_reply["error"]["code"], -32000);
        assert!(!dir.join("mcp-start.lock").exists(), "explicit URL must not start the desktop");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
