//! 鸿蒙设备的操作：触摸走系统测试工具的控制通道（一条常驻的 TCP 连接），按键和文字走 `uinput`。

use crate::{control, hdc};
use serde_json::json;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;

/// 控制通道只认这个模块名
const MODULE: &str = "com.ohos.devicetest.hypiumApiHelper";
const HEAD: &[u8] = b"_uitestkit_rpc_message_head_";
const TAIL: &[u8] = b"_uitestkit_rpc_message_tail_";
/// 按键按住多久再松开（毫秒）
const KEY_HOLD_MS: u32 = 60;

/// 一次触摸
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Touch {
    Down(i32, i32),
    Move(i32, i32),
    Up(i32, i32),
}

/// 这条指令这台鸿蒙设备能否执行；不能时返回给界面的原因
pub(crate) fn validate(ctl: &control::Ctl) -> Result<(), String> {
    match ctl {
        control::Ctl::Touch { .. }
        | control::Ctl::Back { .. }
        | control::Ctl::Text { .. }
        | control::Ctl::Scroll { .. }
        | control::Ctl::Power { .. }
        | control::Ctl::StartApp { .. } => Ok(()),
        control::Ctl::Clipboard { paste: true, .. } => Ok(()),
        control::Ctl::Cmd { name } if matches!(name.as_str(), "notif" | "settings" | "collapse" | "reset_video") => Ok(()),
        control::Ctl::Key { code, .. } if key_code(*code).is_some() => Ok(()),
        _ => Err(tr!("鸿蒙设备不支持这个操作", "HarmonyOS devices do not support this action")),
    }
}

/// 安卓键码 → 鸿蒙键码（OpenHarmony 的 `oh_key_code.h`）；没有对应按键时为 None
pub(crate) fn key_code(android: u32) -> Option<u32> {
    Some(match android {
        3 => 1,     // 主页 (KEYCODE_HOME)
        4 => 2,     // 返回 (KEYCODE_BACK)
        7..=16 => 2000 + android - 7, // 数字 0–9
        19 => 2012, // 方向上
        20 => 2013, // 方向下
        21 => 2014, // 方向左
        22 => 2015, // 方向右
        23 => 2016, // 方向确认
        24 => 16,   // 音量 +
        25 => 17,   // 音量 −
        26 => 18,   // 电源
        27 => 19,   // 相机 (KEYCODE_CAMERA)
        29..=54 => 2017 + android - 29, // 字母 a–z
        61 => 2049, // Tab
        62 => 2050, // 空格
        66 => 2054, // 回车
        67 => 2055, // 退格
        82 => 2067, // 菜单 (KEYCODE_MENU)
        84 => 9,    // 搜索 (KEYCODE_SEARCH)
        85 => 10,   // 播放/暂停 (KEYCODE_MEDIA_PLAY_PAUSE)
        92 => 2068, // Page Up
        93 => 2069, // Page Down
        111 => 2070, // Esc
        112 => 2071, // Delete
        122 => 2081, // Move Home
        123 => 2082, // Move End
        164 => 22,   // 静音 (KEYCODE_VOLUME_MUTE)
        187 => 2720, // 最近任务
        _ => return None,
    })
}

/// 把一条控制指令发给设备。`pointer` 记录着当前按下的那个触点，`screen` 是设备的屏幕尺寸
pub(crate) fn apply(hdc: &Path, key: &str, ctl: &control::Ctl, touch: &mpsc::Sender<Touch>, pointer: &mut Option<i64>, screen: Option<(u32, u32)>) {
    match ctl {
        control::Ctl::Touch { action, id, x, y, w, h, .. } => {
            // 控制通道一次只认一个触点：只跟第一个按下的
            let (x, y) = to_screen((*x, *y, *w, *h), screen);
            let event = match action {
                0 if pointer.is_none() => {
                    *pointer = Some(*id);
                    Touch::Down(x, y)
                }
                2 if *pointer == Some(*id) => Touch::Move(x, y),
                1 | 3 if *pointer == Some(*id) => {
                    *pointer = None;
                    Touch::Up(x, y)
                }
                _ => return,
            };
            let _ = touch.try_send(event);
        }
        // 按键和文字每次要起一个 hdc 进程（约 0.2 秒），放到后台执行，免得挡住触摸
        control::Ctl::Back { action: 0, .. } => spawn_shell(hdc, key, format!("uinput -K -d 2 -i {KEY_HOLD_MS} -u 2")),
        control::Ctl::Key { action: 0, code, repeat, .. } => {
            let Some(code) = key_code(*code) else { return };
            let mut cmd = String::new();
            for i in 0..=(*repeat).min(30) {
                if i > 0 {
                    cmd.push_str("; ");
                }
                cmd.push_str(&format!("uinput -K -d {code} -i {KEY_HOLD_MS} -u {code}"));
            }
            spawn_shell(hdc, key, cmd);
        }
        control::Ctl::Text { text } if !text.is_empty() => {
            spawn_shell(hdc, key, format!("uinput -K -t '{}'", text.replace('\'', "'\\''")));
        }
        control::Ctl::Clipboard { text, paste: true, .. } if !text.is_empty() => {
            spawn_shell(hdc, key, format!("uinput -K -t '{}'", text.replace('\'', "'\\''")));
        }
        control::Ctl::Scroll { x, y, w, h, hs, vs } => {
            let (sx, sy) = to_screen((*x, *y, *w, *h), screen);
            let (sw, sh) = screen.map(|(a, b)| (a as i32, b as i32)).unwrap_or(((*w).max(1) as i32, (*h).max(1) as i32));
            let dx = (*hs * 120.0).round() as i32;
            let dy = (*vs * 120.0).round() as i32;
            if dx != 0 || dy != 0 {
                let ex = (sx + dx).clamp(0, sw.saturating_sub(1).max(0));
                let ey = (sy + dy).clamp(0, sh.saturating_sub(1).max(0));
                spawn_shell(hdc, key, format!("uitest uiInput swipe {sx} {sy} {ex} {ey} 1200"));
            }
        }
        control::Ctl::Power { on } => {
            let cmd = if *on { "power-shell wakeup" } else { "power-shell suspend" };
            spawn_shell(hdc, key, cmd.to_string());
        }
        control::Ctl::Cmd { name } => match name.as_str() {
            "notif" | "settings" => {
                let (sw, sh) = screen.unwrap_or((1080, 2400));
                let x = if name == "notif" { sw / 4 } else { sw * 3 / 4 };
                let y2 = (sh / 2).max(400);
                spawn_shell(hdc, key, format!("uitest uiInput swipe {x} 10 {x} {y2} 2500"));
            }
            "collapse" => {
                spawn_shell(hdc, key, format!("uinput -K -d 2 -i {KEY_HOLD_MS} -u 2"));
            }
            _ => {}
        },
        control::Ctl::StartApp { name } => {
            let pkg = name.trim();
            if crate::logcat::valid_pkg(pkg) && !pkg.contains(':') {
                spawn_shell(hdc, key, format!("aa start -b {pkg} -a EntryAbility"));
            }
        }
        _ => {}
    }
}

/// 在后台执行一条设备端命令，失败只记日志
fn spawn_shell(hdc: &Path, key: &str, cmd: String) {
    let (hdc, key) = (hdc.to_path_buf(), key.to_string());
    tokio::spawn(async move {
        if let Err(e) = hdc::shell(&hdc, &key, &cmd, Duration::from_secs(10)).await {
            tracing::warn!("[{key}] input failed: {e}");
        }
    });
}

/// 把视频画面上的坐标换算成屏幕坐标（两者尺寸相同时原样返回）
fn to_screen((x, y, w, h): (i32, i32, u16, u16), screen: Option<(u32, u32)>) -> (i32, i32) {
    match screen {
        Some((sw, sh)) if w > 0 && h > 0 && (u32::from(w) != sw || u32::from(h) != sh) => {
            let sx = (f64::from(x) * f64::from(sw) / f64::from(w)).round() as i32;
            let sy = (f64::from(y) * f64::from(sh) / f64::from(h)).round() as i32;
            (sx.clamp(0, sw as i32 - 1), sy.clamp(0, sh as i32 - 1))
        }
        _ => (x, y),
    }
}

/// 连接设备的控制通道，把收到的触摸事件逐条发过去；连接断开时返回错误
pub(crate) async fn pump(mut rx: mpsc::Receiver<Touch>, port: u16) -> Result<(), String> {
    let io = TcpStream::connect(("127.0.0.1", port)).await.map_err(|e| tr!("连接设备控制通道失败：{e}", "Cannot connect to the device input channel: {e}"))?;
    let _ = io.set_nodelay(true);
    let (mut rd, mut wr) = io.into_split();
    // 设备对每个事件都有回包：持续读掉，避免它在缓冲区写满后停止响应
    let mut reader = tokio::spawn(async move {
        let mut sink = [0u8; 4096];
        loop {
            match rd.read(&mut sink).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    });
    let closed = || tr!("设备控制通道已断开", "The device input channel closed");
    let result = loop {
        tokio::select! {
            ev = rx.recv() => {
                let Some(ev) = ev else { break Ok(()); };
                if wr.write_all(&frame(ev)).await.is_err() {
                    break Err(closed());
                }
            }
            _ = &mut reader => break Err(closed()),
        }
    };
    reader.abort();
    result
}

/// 一个触摸事件的请求：头标记 + 8 字节大端长度 + JSON + 尾标记
fn frame(ev: Touch) -> Vec<u8> {
    let (api, x, y) = match ev {
        Touch::Down(x, y) => ("touchDown", x, y),
        Touch::Move(x, y) => ("touchMove", x, y),
        Touch::Up(x, y) => ("touchUp", x, y),
    };
    let body = json!({"module": MODULE, "method": "Gestures", "params": {"api": api, "args": {"x": x, "y": y}}}).to_string();
    let mut buf = Vec::with_capacity(HEAD.len() + 8 + body.len() + TAIL.len());
    buf.extend_from_slice(HEAD);
    buf.extend_from_slice(&(body.len() as u64).to_be_bytes());
    buf.extend_from_slice(body.as_bytes());
    buf.extend_from_slice(TAIL);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_mapping() {
        assert_eq!(key_code(4), Some(2));
        assert_eq!(key_code(3), Some(1));
        assert_eq!(key_code(26), Some(18));
        assert_eq!(key_code(29), Some(2017));
        assert_eq!(key_code(54), Some(2042));
        assert_eq!(key_code(7), Some(2000));
        assert_eq!(key_code(16), Some(2009));
        assert_eq!(key_code(59), None);
    }

    #[test]
    fn supported_controls() {
        assert!(validate(&control::Ctl::Touch { action: 0, id: -2, x: 1, y: 2, w: 3, h: 4, p: 1.0, buttons: 0 }).is_ok());
        assert!(validate(&control::Ctl::Key { action: 0, code: 4, repeat: 0, meta: 0 }).is_ok());
        assert!(validate(&control::Ctl::Key { action: 0, code: 82, repeat: 0, meta: 0 }).is_ok());
        assert!(validate(&control::Ctl::Key { action: 0, code: 59, repeat: 0, meta: 0 }).is_err());
        assert!(validate(&control::Ctl::Cmd { name: "notif".into() }).is_ok());
        assert!(validate(&control::Ctl::Cmd { name: "settings".into() }).is_ok());
        assert!(validate(&control::Ctl::Cmd { name: "collapse".into() }).is_ok());
        assert!(validate(&control::Ctl::Cmd { name: "rotate".into() }).is_err());
        assert!(validate(&control::Ctl::Scroll { x: 0, y: 0, w: 0, h: 0, hs: 0.0, vs: 1.0 }).is_ok());
        assert!(validate(&control::Ctl::Clipboard { text: "hi".into(), paste: true, seq: 0 }).is_ok());
        assert!(validate(&control::Ctl::Clipboard { text: "hi".into(), paste: false, seq: 0 }).is_err());
        assert!(validate(&control::Ctl::Power { on: true }).is_ok());
    }

    #[test]
    fn frame_layout() {
        let f = frame(Touch::Down(100, 200));
        assert_eq!(&f[..HEAD.len()], HEAD);
        let len = u64::from_be_bytes(f[HEAD.len()..HEAD.len() + 8].try_into().unwrap());
        assert_eq!(len as usize, f.len() - HEAD.len() - 8 - TAIL.len());
        let body = String::from_utf8_lossy(&f[HEAD.len() + 8..f.len() - TAIL.len()]).into_owned();
        assert_eq!(body, "{\"method\":\"Gestures\",\"module\":\"com.ohos.devicetest.hypiumApiHelper\",\"params\":{\"api\":\"touchDown\",\"args\":{\"x\":100,\"y\":200}}}");
        assert_eq!(&f[f.len() - TAIL.len()..], TAIL);
    }

    #[test]
    fn coordinates_follow_the_screen() {
        assert_eq!(to_screen((100, 200, 1216, 2688), Some((1216, 2688))), (100, 200));
        assert_eq!(to_screen((100, 200, 608, 1344), Some((1216, 2688))), (200, 400));
        assert_eq!(to_screen((100, 200, 608, 1344), None), (100, 200));
    }
}
