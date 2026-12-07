//! iOS 的 AI / MCP 工具。
//!
//! 与 Android 的 `agent.rs` 是并列关系（互不依赖），由 `mcp.rs` 在工具表里合并、
//! 在 dispatch 里按 `ios_` 前缀分流。工具名一律 `ios_` 开头，不会与内置 Android 工具冲突。
//!
//! 一个已知限制：iOS 没有可用的「UI 元素树」服务（`AXAudit` 只给审计信息、没有坐标），
//! 所以这里**没有 `ios_read_screen`**——AI 用「截图 + 看图估坐标 + 点按」这条链路，
//! 坐标空间就是截图像素，与 Android 的 `screenshot → tap` 一致。
//!
//! 远程节点上的 iPhone 目前不参与 AI 工具（`ios_list_devices` 只列本机），
//! 因为输入要经过会话的仲裁通道，跨节点需要额外接口；界面投屏的远程代理不受影响。

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// 最近一次截图的像素尺寸（udid → (w, h)）：把 AI 给的截图像素坐标换算成 HID 的 0–65535
static SIZES: Mutex<Option<HashMap<String, (u32, u32)>>> = Mutex::new(None);

fn remember_size(udid: &str, w: u32, h: u32) {
    let mut g = SIZES.lock().unwrap();
    g.get_or_insert_with(HashMap::new).insert(udid.to_string(), (w, h));
}

fn known_size(udid: &str) -> Option<(u32, u32)> {
    SIZES.lock().unwrap().as_ref().and_then(|m| m.get(udid).copied())
}

/// 工具清单（在 `mcp.rs` 的 `all_tools()` 里追加）
pub fn tools() -> Vec<Value> {
    let dev = json!({"type": "string", "description": "iPhone udid from ios_list_devices. May be omitted when exactly one iPhone is connected."});
    let t = |name: &str, desc: &str, props: Value, required: &[&str], read_only: bool| {
        let mut p = props.as_object().cloned().unwrap_or_default();
        p.insert("device".into(), dev.clone());
        json!({
            "name": name,
            "description": desc,
            "inputSchema": {"type": "object", "properties": p, "required": required},
            "annotations": {"readOnlyHint": read_only, "destructiveHint": false},
        })
    };
    vec![
        t(
            "ios_list_devices",
            "List iPhones/iPads attached to this computer (iOS 17.4+ with Developer Mode, or paired over Wi-Fi), with udid, model and whether they can be mirrored.",
            json!({}),
            &[],
            true,
        ),
        t(
            "ios_screenshot",
            "Capture the iPhone screen as a PNG. Its pixel size is also returned; use those pixel coordinates for ios_tap / ios_swipe.",
            json!({}),
            &[],
            true,
        ),
        t(
            "ios_tap",
            "Tap (or long-press) a point on the iPhone, in screenshot pixel coordinates. Call ios_screenshot first so the coordinate space is known.",
            json!({
                "x": {"type": "number"},
                "y": {"type": "number"},
                "long": {"type": "boolean", "description": "Long press (≈0.8 s)"}
            }),
            &["x", "y"],
            false,
        ),
        t(
            "ios_swipe",
            "Swipe by direction ('up' moves the finger up, revealing content below) or between two points in screenshot pixels.",
            json!({
                "direction": {"type": "string", "enum": ["up", "down", "left", "right"]},
                "distance": {"type": "number", "description": "Fraction of the screen, 0.1–0.9 (default 0.5)"},
                "x1": {"type": "number"}, "y1": {"type": "number"}, "x2": {"type": "number"}, "y2": {"type": "number"},
                "duration_ms": {"type": "integer", "description": "Default 300"}
            }),
            &[],
            false,
        ),
        t(
            "ios_button",
            "Press a physical button on the iPhone: home, lock, volume-up, volume-down, mute, siri.",
            json!({"name": {"type": "string", "enum": ["home", "lock", "volume-up", "volume-down", "mute", "siri"]}}),
            &["name"],
            false,
        ),
        t(
            "ios_type_text",
            "Type text into the focused field on the iPhone (any language, via the device clipboard + Cmd+V). Tap the field first.",
            json!({"text": {"type": "string"}}),
            &["text"],
            false,
        ),
    ]
}

fn err(msg: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": msg.into()}], "isError": true})
}

fn ok_text(msg: impl Into<String>) -> Value {
    json!({"content": [{"type": "text", "text": msg.into()}]})
}

/// 这次调用是不是 iOS 工具
pub fn is_ios_tool(name: &str) -> bool {
    name.starts_with("ios_") && tools().iter().any(|t| t["name"] == name)
}

fn s(args: &Value, k: &str) -> String {
    args.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string()
}

/// `device` 参数 → udid；不给而只有一台在线设备时用它
async fn resolve(device: Option<&str>) -> Result<String, String> {
    let Some(ios) = crate::ios::get() else { return Err(crate::ios::unavailable_detail().to_string()) };
    let list = ios.backend.list().await.map_err(|e| e.msg)?;
    let ready: Vec<_> = list.iter().filter(|d| d.blocked_reason().is_none()).collect();
    match device.map(str::trim).filter(|d| !d.is_empty()) {
        None => match ready.as_slice() {
            [d] => Ok(d.udid.clone()),
            [] => Err(tr!(
                "没有可用的 iPhone。检查数据线、信任本机、开发者模式",
                "No usable iPhone. Check the cable, Trust and Developer Mode"
            )
            .to_string()),
            _ => Err(tr!("连接了多台 iPhone，请传 device（见 ios_list_devices）", "Several iPhones are connected; pass `device`").to_string()),
        },
        Some(id) => {
            if let Some(d) = list.iter().find(|d| d.udid == id) {
                return match d.blocked_reason() {
                    None => Ok(d.udid.clone()),
                    Some(r) => Err(r.to_string()),
                };
            }
            Err(format!("{id}: unknown iPhone; call ios_list_devices"))
        }
    }
}

/// PNG 的 IHDR 里拿宽高（偏移 16..24，大端 u32）
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || &png[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    if w == 0 || h == 0 {
        None
    } else {
        Some((w, h))
    }
}

/// 截图像素 → HID 的 0–65535
fn to_hid(v: f64, total: u32) -> u16 {
    let t = total.max(1) as f64;
    ((v.clamp(0.0, t) / t) * 65535.0).round().clamp(0.0, 65535.0) as u16
}

fn touch_json(kind: &str, x: u16, y: u16) -> Vec<u8> {
    json!({"type": kind, "x": x, "y": y}).to_string().into_bytes()
}

pub async fn call(name: &str, args: Value) -> Value {
    let device = args.get("device").and_then(|v| v.as_str()).map(String::from);
    match name {
        "ios_list_devices" => {
            let Some(ios) = crate::ios::get() else { return err(crate::ios::unavailable_detail()) };
            match ios.backend.list().await {
                Ok(list) => {
                    if list.is_empty() {
                        return ok_text(tr!("没有检测到 iPhone。", "No iPhone detected."));
                    }
                    let lines: Vec<String> = list
                        .iter()
                        .map(|d| {
                            let blocked = d.blocked_reason().map(|r| format!(" — {r}")).unwrap_or_default();
                            let conn = if d.connection.is_empty() { String::new() } else { format!(" ({})", d.connection) };
                            let ver = if d.ios_version.is_empty() { String::new() } else { format!(" iOS {}", d.ios_version) };
                            format!("- {}{ver}{conn} — {}{blocked}", d.udid, d.display_name())
                        })
                        .collect();
                    ok_text(lines.join("\n"))
                }
                Err(e) => err(e.msg),
            }
        }
        "ios_screenshot" => {
            let udid = match resolve(device.as_deref()).await {
                Ok(u) => u,
                Err(e) => return err(e),
            };
            let Some(ios) = crate::ios::get() else { return err(crate::ios::unavailable_detail()) };
            match ios.sessions.screenshot(&udid).await {
                Ok(png) => {
                    let size = png_size(&png);
                    if let Some((w, h)) = size {
                        remember_size(&udid, w, h);
                    }
                    let note = match size {
                        Some((w, h)) => format!("{w}×{h}"),
                        None => "unknown size".to_string(),
                    };
                    json!({"content": [
                        {"type": "image", "data": base64_encode(&png), "mimeType": "image/png"},
                        {"type": "text", "text": format!("iPhone screen, {note}. Use these pixel coordinates for ios_tap / ios_swipe.")}
                    ]})
                }
                Err(e) => err(e.msg),
            }
        }
        "ios_tap" => {
            let udid = match resolve(device.as_deref()).await {
                Ok(u) => u,
                Err(e) => return err(e),
            };
            let Some((w, h)) = known_size(&udid) else {
                return err(tr!("先调用 ios_screenshot，我才能把像素坐标换算到屏幕", "Call ios_screenshot first so pixel coordinates can be mapped"));
            };
            let (x, y) = (args["x"].as_f64().unwrap_or(0.0), args["y"].as_f64().unwrap_or(0.0));
            let (hx, hy) = (to_hid(x, w), to_hid(y, h));
            let long = args["long"].as_bool().unwrap_or(false);
            let Some(ios) = crate::ios::get() else { return err(crate::ios::unavailable_detail()) };
            let steps: Vec<(String, Vec<u8>)> = if long {
                vec![
                    ("/touch".into(), touch_json("contact", hx, hy)),
                    ("/touch".into(), touch_json("release", hx, hy)),
                ]
            } else {
                vec![("/touch".into(), touch_json("tap", hx, hy))]
            };
            for (path, body) in steps {
                if long {
                    tokio::time::sleep(Duration::from_millis(800)).await;
                }
                if let Err(e) = ios.sessions.send(&udid, &path, body).await {
                    return err(e.msg);
                }
            }
            ok_text(if long { format!("Long-pressed ({x:.0}, {y:.0})") } else { format!("Tapped ({x:.0}, {y:.0})") })
        }
        "ios_swipe" => {
            let udid = match resolve(device.as_deref()).await {
                Ok(u) => u,
                Err(e) => return err(e),
            };
            let (w, h) = match known_size(&udid) {
                Some(s) => s,
                None => {
                    return err(tr!("先调用 ios_screenshot，我才能把像素坐标换算到屏幕", "Call ios_screenshot first so pixel coordinates can be mapped"))
                }
            };
            let (x1, y1, x2, y2);
            if let Some(dir) = args.get("direction").and_then(|v| v.as_str()) {
                let d = args["distance"].as_f64().unwrap_or(0.5).clamp(0.1, 0.9);
                let (fx, fy) = ((w as f64) / 2.0, (h as f64) / 2.0);
                let dx = (w as f64) * d / 2.0;
                let dy = (h as f64) * d / 2.0;
                match dir {
                    "up" => (x1, y1, x2, y2) = (fx, fy + dy, fx, fy - dy),
                    "down" => (x1, y1, x2, y2) = (fx, fy - dy, fx, fy + dy),
                    "left" => (x1, y1, x2, y2) = (fx + dx, fy, fx - dx, fy),
                    "right" => (x1, y1, x2, y2) = (fx - dx, fy, fx + dx, fy),
                    _ => return err("direction must be up/down/left/right".to_string()),
                }
            } else {
                x1 = args["x1"].as_f64().unwrap_or(0.0);
                y1 = args["y1"].as_f64().unwrap_or(0.0);
                x2 = args["x2"].as_f64().unwrap_or(0.0);
                y2 = args["y2"].as_f64().unwrap_or(0.0);
            }
            let ms = args["duration_ms"].as_u64().unwrap_or(300).clamp(50, 5000);
            let Some(ios) = crate::ios::get() else { return err(crate::ios::unavailable_detail()) };
            let mut path_pts = Vec::new();
            let steps = 8;
            for i in 0..=steps {
                let t = i as f64 / steps as f64;
                path_pts.push((x1 + (x2 - x1) * t, y1 + (y2 - y1) * t));
            }
            if let Err(e) = ios.sessions.send(&udid, "/touch", touch_json("contact", to_hid(x1, w), to_hid(y1, h))).await {
                return err(e.msg);
            }
            for (x, y) in path_pts.iter().skip(1) {
                tokio::time::sleep(Duration::from_millis((ms / steps as u64).max(8))).await;
                if let Err(e) = ios.sessions.send(&udid, "/touch", touch_json("contact", to_hid(*x, w), to_hid(*y, h))).await {
                    return err(e.msg);
                }
            }
            if let Err(e) = ios.sessions.send(&udid, "/touch", touch_json("release", to_hid(x2, w), to_hid(y2, h))).await {
                return err(e.msg);
            }
            ok_text("Swiped")
        }
        "ios_button" => {
            let udid = match resolve(device.as_deref()).await {
                Ok(u) => u,
                Err(e) => return err(e),
            };
            let name = s(&args, "name");
            if name.is_empty() {
                return err("name is required");
            }
            let Some(ios) = crate::ios::get() else { return err(crate::ios::unavailable_detail()) };
            match ios.sessions.button(&udid, &name, "press").await {
                Ok(()) => ok_text(format!("Pressed {name}")),
                Err(e) => err(e.msg),
            }
        }
        "ios_type_text" => {
            let udid = match resolve(device.as_deref()).await {
                Ok(u) => u,
                Err(e) => return err(e),
            };
            let text = s(&args, "text");
            if text.is_empty() {
                return err("text is required");
            }
            let Some(ios) = crate::ios::get() else { return err(crate::ios::unavailable_detail()) };
            // 1) 写设备剪贴板；2) Cmd+V（HID：0xe3 = 左 GUI，0x19 = 'v'）；3) 全松
            let steps: Vec<(&str, Vec<u8>)> = vec![
                ("/clipboard", json!({"text": text}).to_string().into_bytes()),
                ("/key", json!({"usages": [0xe3, 0x19]}).to_string().into_bytes()),
                ("/key", json!({"usages": []}).to_string().into_bytes()),
            ];
            for (path, body) in steps {
                if let Err(e) = ios.sessions.send(&udid, path, body).await {
                    return err(e.msg);
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
            }
            ok_text(format!("Typed {} characters", text.chars().count()))
        }
        other => err(format!("Unknown tool: {other}")),
    }
}

/// 标准 base64（MCP 的图片内容要 base64；项目里没有 base64 crate）
fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_reference() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(b"\x89PNG\r\n\x1a\n"), "iVBORw0KGgo=");
    }

    #[test]
    fn ihdr_size() {
        // 一个最小的「PNG 头 + IHDR 长度/类型 + 宽高」
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1179u32.to_be_bytes());
        png.extend_from_slice(&2556u32.to_be_bytes());
        assert_eq!(png_size(&png), Some((1179, 2556)));
        assert_eq!(png_size(b"not a png"), None);
    }

    #[test]
    fn hid_mapping() {
        assert_eq!(to_hid(0.0, 100), 0);
        assert_eq!(to_hid(100.0, 100), 65535);
        assert_eq!(to_hid(50.0, 100), 32768);
        // 越界会被夹住
        assert_eq!(to_hid(999.0, 100), 65535);
        assert_eq!(to_hid(-5.0, 100), 0);
    }

    #[test]
    fn tool_names_are_prefixed_and_unique() {
        let mut seen = std::collections::HashSet::new();
        for t in tools() {
            let n = t["name"].as_str().unwrap();
            assert!(n.starts_with("ios_"), "{n}");
            assert!(seen.insert(n.to_string()), "duplicate {n}");
            assert_eq!(t["inputSchema"]["type"], "object");
        }
    }
}