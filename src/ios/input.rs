//! iOS CoreDevice keyboard, smart typing, scroll, orientation, clipboard, and HID auth-gate helpers.
use super::{
    Point, Result,
    core::{Core, ScreenOrientation, display_to_physical_norm},
    err,
};
use idevice::{
    ReadWrite,
    core_device::{self as cd, display_stream as dsp},
};
use serde_json::json;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

type Wire = Box<dyn ReadWrite>;

const HID_LEFT_SHIFT: u16 = 225;
const HID_LEFT_ALT: u16 = 226;
const HID_LEFT_GUI: u16 = 227;

const META_SHIFT_MASK: u32 = 0x01 | 0x40 | 0x80;
const META_ALT_MASK: u32 = 0x02 | 0x10 | 0x20;
const META_CMD_MASK: u32 = 0x1000 | 0x2000 | 0x4000 | 0x10000 | 0x20000 | 0x40000;

const DIRECT_TYPE_MAX_LEN: usize = 64;
const SCROLL_DRAG_SCALE: f64 = 0.08;
const SCROLL_DRAG_MAX: f64 = 0.35;
const SCROLL_SAFE_MARGIN: f64 = 0.05;
const CLIPBOARD_INLINE_MAX_BYTES: i64 = 65_536;
const TEXT_UTIS: [&str; 3] = ["public.utf8-plain-text", "public.plain-text", "public.text"];

/// Map common Android `KeyEvent` keycodes to USB HID Keyboard/Keypad page (`0x07`) usage IDs.
pub(super) fn android_key_to_hid(code: u32) -> Option<u16> {
    match code {
        29..=54 => Some((code - 29 + 0x04) as u16),
        7 => Some(0x27),
        8..=16 => Some((code - 8 + 0x1E) as u16),
        66 | 160 => Some(0x28), // Enter / Numpad Enter
        111 => Some(0x29),      // Escape
        67 => Some(0x2A),       // Backspace (KEYCODE_DEL)
        61 => Some(0x2B),       // Tab
        62 => Some(0x2C),       // Space
        69 => Some(0x2D),       // -
        70 => Some(0x2E),       // =
        71 => Some(0x2F),       // [
        72 => Some(0x30),       // ]
        73 => Some(0x31),       // \
        74 => Some(0x33),       // ;
        75 => Some(0x34),       // '
        68 => Some(0x35),       // `
        55 => Some(0x36),       // ,
        56 => Some(0x37),       // .
        76 => Some(0x38),       // /
        124 => Some(0x49),      // Insert
        122 => Some(0x4A),      // Home
        92 => Some(0x4B),       // Page Up
        112 => Some(0x4C),      // Delete Forward
        123 => Some(0x4D),      // End
        93 => Some(0x4E),       // Page Down
        22 => Some(0x4F),       // Right Arrow
        21 => Some(0x50),       // Left Arrow
        20 => Some(0x51),       // Down Arrow
        19 => Some(0x52),       // Up Arrow
        _ => None,
    }
}

/// Map Android `KeyEvent` meta flags to USB HID modifier usage IDs.
/// Ctrl and Meta both map to Left GUI (Command) so PC Ctrl+C/X/V/A/Z feel native on iOS.
pub(super) fn android_meta_to_hid(meta: u32) -> Vec<u16> {
    let mut mods = Vec::with_capacity(3);
    if meta & META_SHIFT_MASK != 0 {
        mods.push(HID_LEFT_SHIFT);
    }
    if meta & META_ALT_MASK != 0 {
        mods.push(HID_LEFT_ALT);
    }
    if meta & META_CMD_MASK != 0 {
        mods.push(HID_LEFT_GUI);
    }
    mods
}

/// Map printable US-QWERTY ASCII characters (`0x20..=0x7E`) to `(need_shift, hid_usage)`.
pub(super) fn ascii_to_hid(ch: char) -> Option<(bool, u16)> {
    match ch {
        'a'..='z' => Some((false, (ch as u16 - b'a' as u16) + 0x04)),
        'A'..='Z' => Some((true, (ch as u16 - b'A' as u16) + 0x04)),
        '1'..='9' => Some((false, (ch as u16 - b'1' as u16) + 0x1E)),
        '0' => Some((false, 0x27)),
        '!' => Some((true, 0x1E)),
        '@' => Some((true, 0x1F)),
        '#' => Some((true, 0x20)),
        '$' => Some((true, 0x21)),
        '%' => Some((true, 0x22)),
        '^' => Some((true, 0x23)),
        '&' => Some((true, 0x24)),
        '*' => Some((true, 0x25)),
        '(' => Some((true, 0x26)),
        ')' => Some((true, 0x27)),
        ' ' => Some((false, 0x2C)),
        '-' => Some((false, 0x2D)),
        '_' => Some((true, 0x2D)),
        '=' => Some((false, 0x2E)),
        '+' => Some((true, 0x2E)),
        '[' => Some((false, 0x2F)),
        '{' => Some((true, 0x2F)),
        ']' => Some((false, 0x30)),
        '}' => Some((true, 0x30)),
        '\\' => Some((false, 0x31)),
        '|' => Some((true, 0x31)),
        ';' => Some((false, 0x33)),
        ':' => Some((true, 0x33)),
        '\'' => Some((false, 0x34)),
        '"' => Some((true, 0x34)),
        '`' => Some((false, 0x35)),
        '~' => Some((true, 0x35)),
        ',' => Some((false, 0x36)),
        '<' => Some((true, 0x36)),
        '.' => Some((false, 0x37)),
        '>' => Some((true, 0x37)),
        '/' => Some((false, 0x38)),
        '?' => Some((true, 0x38)),
        _ => None,
    }
}

/// Send an Android keycode with optional modifiers over Indigo hardware buttons or Universal HID keyboard.
pub(super) async fn send_key(core: &Core, code: u32, meta: u32) -> Result<()> {
    if code == 4 {
        // iOS 返回：从左边缘向右滑动返回手势
        let disp = core.display_id();
        if disp != 1 {
            let id = disp as u64;
            core.touch_display(0, 0.02, 0.5, id).await?;
            for i in 1..=6 {
                sleep(Duration::from_millis(16)).await;
                let x = 0.02 + 0.55 * (i as f64 / 6.0);
                core.touch_display(2, x, 0.5, id).await?;
            }
            return core.touch_display(1, 0.57, 0.5, id).await;
        }
        return core.gesture((0.02, 0.5), (0.57, 0.5), 110).await;
    }
    if code == 187 {
        // iOS 最近任务：双击 Home 键呼出多任务切换器
        core.key(3).await?;
        sleep(Duration::from_millis(80)).await;
        return core.key(3).await;
    }
    if matches!(code, 3 | 24 | 25 | 26) {
        return core.key(code).await;
    }
    let usage = android_key_to_hid(code)
        .ok_or_else(|| crate::tr!("不支持的 iOS 按键：{code}", "Unsupported iOS key: {code}"))?;
    let mut usages = android_meta_to_hid(meta);
    usages.push(usage);
    core.keyboard_usages(&usages).await
}

fn can_type_direct(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= DIRECT_TYPE_MAX_LEN
        && text.chars().all(|c| ascii_to_hid(c).is_some())
}

/// Type short pure-ASCII strings directly via one `UniversalHidService` keyboard session
/// (avoiding clipboard overwrite), falling back to pasteboard + Cmd+V for longer or non-ASCII text.
pub(super) async fn type_smart(core: &Core, text: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    if !can_type_direct(text) {
        return core.text(text).await;
    }
    let shift_usage = cd::KeyboardUsage::new(HID_LEFT_SHIFT).map_err(err)?;
    let mut keys = Vec::with_capacity(text.len());
    for ch in text.chars() {
        let Some((shift, code)) = ascii_to_hid(ch) else {
            return core.text(text).await;
        };
        keys.push((shift, cd::KeyboardUsage::new(code).map_err(err)?));
    }

    let mut slot = core.touch.lock().await;
    for attempt in 0..2 {
        let reused = slot
            .as_ref()
            .is_some_and(|s| s.keyboard.as_ref().is_some_and(|kb| kb.is_active()));
        let (hid, kb) = core.ensure_keyboard(&mut slot).await?;
        let res = async {
            for &(shift, key) in &keys {
                if shift {
                    hid.set_main_keyboard_usages(kb, [shift_usage])
                        .await
                        .map_err(err)?;
                    sleep(Duration::from_millis(8)).await;
                    hid.set_main_keyboard_usages(kb, [shift_usage, key])
                        .await
                        .map_err(err)?;
                    sleep(Duration::from_millis(14)).await;
                    hid.set_main_keyboard_usages(kb, [shift_usage])
                        .await
                        .map_err(err)?;
                    sleep(Duration::from_millis(8)).await;
                } else {
                    hid.set_main_keyboard_usages(kb, [key]).await.map_err(err)?;
                    sleep(Duration::from_millis(14)).await;
                }
                hid.set_main_keyboard_usages(kb, std::iter::empty())
                    .await
                    .map_err(err)?;
                sleep(Duration::from_millis(12)).await;
            }
            Ok(())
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
            "iOS direct keyboard typing failed, reconnecting HID once: {:?}",
            res.as_ref().err()
        );
    }
    unreachable!()
}

fn sanitize_scroll(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(-16.0, 16.0)
    } else {
        0.0
    }
}

/// Compute normalized `(from, to)` touch-drag endpoints centered near `(x/w, y/h)` for a scroll delta.
fn scroll_drag_points(x: i32, y: i32, w: u16, h: u16, hs: f32, vs: f32) -> Option<(Point, Point)> {
    let hs = sanitize_scroll(hs);
    let vs = sanitize_scroll(vs);
    if hs == 0.0 && vs == 0.0 {
        return None;
    }
    let dx = (f64::from(hs) * SCROLL_DRAG_SCALE).clamp(-SCROLL_DRAG_MAX, SCROLL_DRAG_MAX);
    let dy = (f64::from(vs) * SCROLL_DRAG_SCALE).clamp(-SCROLL_DRAG_MAX, SCROLL_DRAG_MAX);
    let raw_cx = if w > 0 {
        (f64::from(x) / f64::from(w)).clamp(0.0, 1.0)
    } else {
        0.5
    };
    let raw_cy = if h > 0 {
        (f64::from(y) / f64::from(h)).clamp(0.0, 1.0)
    } else {
        0.5
    };
    let margin_x = (SCROLL_SAFE_MARGIN + dx.abs() * 0.5).min(0.5);
    let margin_y = (SCROLL_SAFE_MARGIN + dy.abs() * 0.5).min(0.5);
    let cx = raw_cx.clamp(margin_x, 1.0 - margin_x);
    let cy = raw_cy.clamp(margin_y, 1.0 - margin_y);
    let from = (
        (cx - dx * 0.5).clamp(SCROLL_SAFE_MARGIN, 1.0 - SCROLL_SAFE_MARGIN),
        (cy - dy * 0.5).clamp(SCROLL_SAFE_MARGIN, 1.0 - SCROLL_SAFE_MARGIN),
    );
    let to = (
        (cx + dx * 0.5).clamp(SCROLL_SAFE_MARGIN, 1.0 - SCROLL_SAFE_MARGIN),
        (cy + dy * 0.5).clamp(SCROLL_SAFE_MARGIN, 1.0 - SCROLL_SAFE_MARGIN),
    );
    if (from.0 - to.0).abs() < 1e-6 && (from.1 - to.1).abs() < 1e-6 {
        return None;
    }
    Some((from, to))
}

/// Scroll at `(x, y)` on a `w x h` canvas: try `IndigoHidClient::send_scroll` first,
/// falling back to a proportional 120ms touch drag when Indigo is unavailable or fails.
pub(super) async fn scroll(
    core: &Core,
    x: i32,
    y: i32,
    w: u16,
    h: u16,
    hs: f32,
    vs: f32,
) -> Result<()> {
    let hs = sanitize_scroll(hs);
    let vs = sanitize_scroll(vs);
    if hs == 0.0 && vs == 0.0 {
        return Ok(());
    }
    if core.services().buttons {
        let mut buttons = core.buttons.lock().await;
        if buttons
            .as_ref()
            .is_some_and(|(_, last)| last.elapsed() >= Duration::from_secs(45))
        {
            *buttons = None;
        }
        if buttons.is_none()
            && let Ok(client) = core.service::<cd::IndigoHidClient<Wire>>().await
        {
            *buttons = Some((client, Instant::now()));
        }
        if let Some((indigo, last_used)) = buttons.as_mut() {
            let dx = f64::from(hs);
            let dy = f64::from(vs);
            let sent = async {
                indigo
                    .send_scroll(
                        (0.0, 0.0, 0.0),
                        cd::scroll_phase::BEGAN,
                        cd::scroll_momentum::UNDEFINED,
                        cd::ScrollTarget::Dial,
                    )
                    .await?;
                indigo
                    .send_scroll(
                        (dx, dy, 0.0),
                        cd::scroll_phase::CHANGED,
                        cd::scroll_momentum::UNDEFINED,
                        cd::ScrollTarget::Dial,
                    )
                    .await?;
                indigo
                    .send_scroll(
                        (0.0, 0.0, 0.0),
                        cd::scroll_phase::ENDED,
                        cd::scroll_momentum::UNDEFINED,
                        cd::ScrollTarget::Dial,
                    )
                    .await
            }
            .await;
            match sent {
                Ok(()) => {
                    *last_used = Instant::now();
                    return Ok(());
                }
                Err(e) => {
                    tracing::debug!("iOS Indigo scroll failed, falling back to touch drag: {e}");
                    *buttons = None;
                }
            }
        }
    }
    if let Some((from, to)) = scroll_drag_points(x, y, w, h, hs, vs) {
        let orient = core.orientation();
        let p_from = display_to_physical_norm(from, w, h, orient);
        let p_to = display_to_physical_norm(to, w, h, orient);
        core.gesture(p_from, p_to, 120).await?;
    }
    Ok(())
}

fn orientation_name(o: &cd::Orientation) -> String {
    match o {
        cd::Orientation::Portrait => "portrait".into(),
        cd::Orientation::PortraitUpsideDown => "portraitUpsideDown".into(),
        cd::Orientation::LandscapeLeft => "landscapeLeft".into(),
        cd::Orientation::LandscapeRight => "landscapeRight".into(),
        cd::Orientation::FaceUp => "faceUp".into(),
        cd::Orientation::FaceDown => "faceDown".into(),
        cd::Orientation::Unknown(s) => s.clone(),
    }
}

/// Rotate the iOS device 90 degrees via `com.apple.coredevice.devicecontrol`.
/// Returns `(orientation_name, locked)`.
pub(super) async fn rotate(core: &Core, clockwise: bool) -> Result<(String, bool)> {
    let mut client: cd::OrientationServiceClient<Wire> = core.service().await?;
    let dir = if clockwise {
        cd::RotationDirection::Right
    } else {
        cd::RotationDirection::Left
    };
    let state = timeout(Duration::from_secs(5), client.rotate(dir))
        .await
        .map_err(err)?
        .map_err(err)?;
    let target = match state.orientation {
        cd::Orientation::FaceUp | cd::Orientation::FaceDown => &state.non_flat_orientation,
        _ => &state.orientation,
    };
    let mapped = ScreenOrientation::from_device_orientation(target);
    if mapped != ScreenOrientation::Unknown {
        core.set_orientation(mapped);
    }
    Ok((orientation_name(target), state.locked))
}

/// Poll the active UI interface orientation periodically so landscape games / auto-rotation
/// keep physical touchscreen coordinate mapping accurate without user intervention.
pub(super) async fn watch_orientation(core: &Core, mirror: &crate::mirror::Mirror) {
    let mut failures = 0u32;
    let mut last_deg: Option<i32> = None;
    loop {
        match core.query_orientation().await {
            Ok(orient) => {
                failures = 0;
                let deg = match orient {
                    ScreenOrientation::LandscapeLeft => 90,
                    ScreenOrientation::PortraitUpsideDown => 180,
                    ScreenOrientation::LandscapeRight => 270,
                    _ => 0,
                };
                if last_deg != Some(deg) {
                    last_deg = Some(deg);
                    mirror.broadcast(&crate::mirror::text(serde_json::json!({
                        "type": "rotation",
                        "rotation": deg
                    })));
                }
                sleep(Duration::from_millis(600)).await;
            }
            Err(e) => {
                tracing::debug!("iOS orientation poll failed: {e}");
                failures += 1;
                if failures >= 5 {
                    sleep(Duration::from_secs(5)).await;
                } else {
                    sleep(Duration::from_secs(2)).await;
                }
            }
        }
    }
}

/// Listen to `SpringBoard(BackBoardServices)` display-state blocks on foldable iPhones (iPhone Duo)
/// via `syslog_relay` and automatically switch between outer (`Display 1`, `<main>`) and inner
/// (`Display 2`, non-`<main>`) displays without hardcoding device-specific display IDs.
pub(super) async fn watch_fold_display(core: &Core, _mirror: &crate::mirror::Mirror) {
    let Ok(mut client) = core.service::<idevice::syslog_relay::SyslogRelayClient>().await else {
        return;
    };
    let mut in_block = false;
    let mut main_on = false;
    let mut other_on = false;
    let mut other_seen = false;
    while let Ok(raw) = client.next().await {
        for line in raw.lines() {
            if line.contains("request is now {") {
                in_block = true;
                main_on = false;
                other_on = false;
                other_seen = false;
                continue;
            }
            if !in_block {
                continue;
            }
            if line.trim_end().ends_with('}') {
                in_block = false;
                // Only act on multi-display (foldable) devices that report non-<main> displays.
                if other_seen {
                    let target = if main_on {
                        Some(1i64)
                    } else if other_on {
                        Some(2i64)
                    } else {
                        None
                    };
                    if let Some(id) = target
                        && core.set_display_id(id)
                    {
                        *core.touch.lock().await = None;
                        *core.buttons.lock().await = None;
                        tracing::info!("Fold state changed, auto-switched iOS display to Display {id}");
                    }
                }
                continue;
            }
            if line.contains("\"<main>\"") {
                if line.contains("displayState: on") {
                    main_on = true;
                }
            } else if line.contains("displayState:") {
                other_seen = true;
                if line.contains("displayState: on") {
                    other_on = true;
                }
            }
        }
    }
}

/// Extract the highest-priority non-empty inline UTF-8 text entry from a pasteboard snapshot.
pub(super) fn extract_snapshot_text(snapshot: &cd::PasteboardSnapshot) -> Option<String> {
    for item in &snapshot.items {
        for uti in TEXT_UTIS {
            let Some(entry) = item.data.iter().find(|e| e.uti == uti) else {
                continue;
            };
            if let cd::PasteboardPayload::Inline(bytes) = &entry.payload
                && !bytes.is_empty()
                && bytes.len() <= CLIPBOARD_INLINE_MAX_BYTES as usize
                && let Ok(text) = std::str::from_utf8(bytes)
            {
                return Some(text.to_string());
            }
        }
    }
    None
}

fn find_promised_text(snapshot: &cd::PasteboardSnapshot) -> Option<(i64, &str)> {
    for item in &snapshot.items {
        let Ok(index) = i64::try_from(item.index) else {
            continue;
        };
        for uti in TEXT_UTIS {
            let Some(entry) = item.data.iter().find(|e| e.uti == uti) else {
                continue;
            };
            if let cd::PasteboardPayload::Promised { size } = entry.payload
                && size.is_none_or(|n| (1..=CLIPBOARD_INLINE_MAX_BYTES).contains(&n))
            {
                return Some((index, entry.uti.as_str()));
            }
        }
    }
    None
}

/// Read the current UTF-8 text from the iOS general pasteboard (if any).
pub(super) async fn get_clipboard(core: &Core) -> Result<Option<String>> {
    if !core.services().pasteboard {
        return Err(crate::tr!(
            "当前 iOS 设备不支持剪贴板服务",
            "Pasteboard service is unavailable on this iOS device"
        ));
    }
    let mut client: cd::PasteboardServiceClient<Wire> = core.service().await?;
    let snapshot = timeout(
        Duration::from_secs(5),
        client.get_with_policy(
            cd::GENERAL_PASTEBOARD,
            cd::DataInclusionPolicy::Threshold(CLIPBOARD_INLINE_MAX_BYTES),
        ),
    )
    .await
    .map_err(err)?
    .map_err(err)?;

    if let Some(text) = extract_snapshot_text(&snapshot) {
        return Ok(Some(text));
    }

    if let Some((item_index, uti)) = find_promised_text(&snapshot) {
        let resolved = timeout(
            Duration::from_secs(5),
            client.resolve(cd::GENERAL_PASTEBOARD, item_index, uti),
        )
        .await
        .map_err(err)?
        .map_err(err)?;
        if let Some(bytes) = resolved
            && !bytes.is_empty()
            && bytes.len() <= CLIPBOARD_INLINE_MAX_BYTES as usize
            && let Ok(text) = String::from_utf8(bytes)
        {
            return Ok(Some(text));
        }
    }

    Ok(None)
}

/// Subscribe to iOS pasteboard push notifications and broadcast non-empty text updates to viewers.
/// Never returns on transient or unsupported service errors so it can live safely inside `tokio::select!`.
pub(super) async fn watch_clipboard(core: &Core, mirror: &crate::mirror::Mirror) {
    if !core.services().pasteboard {
        std::future::pending::<()>().await;
    }
    let mut last_change: Option<i64> = None;
    let mut last_text: Option<String> = None;
    let mut failures = 0u32;
    loop {
        let mut client: cd::PasteboardServiceClient<Wire> = match core.service().await {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!("iOS pasteboard watch connect failed: {e}");
                failures += 1;
                if failures >= 3 {
                    std::future::pending::<()>().await;
                }
                sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        if let Err(e) = client
            .set_change_notifications(
                true,
                cd::GENERAL_PASTEBOARD,
                Some(cd::DataInclusionPolicy::Threshold(
                    CLIPBOARD_INLINE_MAX_BYTES,
                )),
            )
            .await
        {
            tracing::debug!("iOS pasteboard subscribe failed: {e}");
            failures += 1;
            if failures >= 3 {
                std::future::pending::<()>().await;
            }
            sleep(Duration::from_secs(5)).await;
            continue;
        }
        failures = 0;
        loop {
            match client.recv_push().await {
                Ok(snapshot) => {
                    if let Some(count) = snapshot.change_count {
                        if last_change == Some(count) {
                            continue;
                        }
                        last_change = Some(count);
                    }
                    if let Some(text) = extract_snapshot_text(&snapshot)
                        && last_text.as_deref() != Some(text.as_str())
                    {
                        last_text = Some(text.clone());
                        if core.is_recent_injected_clip(&text) {
                            continue;
                        }
                        mirror.broadcast(&crate::mirror::text(json!({
                            "type": "clipboard",
                            "text": text,
                        })));
                    }
                }
                Err(e) => {
                    tracing::debug!("iOS pasteboard push stream ended: {e}");
                    break;
                }
            }
        }
        sleep(Duration::from_secs(2)).await;
    }
}

/// Holds open a silent `DisplayService` media stream so `dtuhidd` stays authenticated
/// for synthetic HID input on iOS 18–26 when mirroring uses CMIO or screenshots.
pub(super) struct DisplayGate {
    stop: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl DisplayGate {
    /// Start a silent `DisplayService` stream draining UDP media sockets in a background task.
    pub(super) async fn open(core: &Core) -> Option<Self> {
        if !core.services().display {
            return None;
        }
        let mut media = match core.display_media().await {
            Ok(media) => media,
            Err(e) => {
                tracing::debug!("iOS DisplayGate could not start DisplayService: {e}");
                return None;
            }
        };
        let (stop_tx, mut stop_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut peer_port = None::<u16>;
            let mut liveness = tokio::time::interval(Duration::from_secs(1));
            liveness.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    pkt = media.audio.recv() => {
                        if pkt.is_err() {
                            break;
                        }
                    }
                    pkt = media.video.recv() => {
                        match pkt {
                            Ok(dg) => {
                                if peer_port.is_none() && !dsp::is_rtcp(&dg.data) {
                                    peer_port = Some(dg.source_port);
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    _ = liveness.tick() => {
                        if let Some(port) = peer_port {
                            let pkt = dsp::build_liveness(media.ssrc, "DroidBridge", &[]);
                            if media.video.send_to(port, pkt).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
            media.stop().await;
        });
        Some(Self {
            stop: Some(stop_tx),
            task: Some(task),
        })
    }

    /// Gracefully stop the silent `DisplayService` stream and wait briefly for teardown.
    pub(super) async fn stop(mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        if let Some(mut task) = self.task.take() {
            if timeout(Duration::from_secs(3), &mut task).await.is_err() {
                task.abort();
            }
        }
    }
}

impl Drop for DisplayGate {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
    }
}

/// Check whether `dtuhidd` already has registered HID surfaces; if empty and `DisplayService`
/// is available on iOS 27+, open a silent `DisplayGate` to authenticate HID routing.
pub(super) async fn ensure_hid_gate(core: &Core, major: u32) -> Option<DisplayGate> {
    if major < 27 || !core.services().display {
        return None;
    }
    let needs_gate = match core.list_hid_surfaces().await {
        Ok(count) => count == 0,
        Err(e) => {
            tracing::debug!("iOS HID unavailable while checking auth gate: {e}");
            return None;
        }
    };
    if !needs_gate {
        return None;
    }
    let gate = DisplayGate::open(core).await?;
    sleep(Duration::from_millis(200)).await;
    Some(gate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn android_key_to_hid_maps_letters_digits_nav_and_punctuation() {
        for offset in 0..26u32 {
            let hid = android_key_to_hid(29 + offset).unwrap();
            assert_eq!(hid, (4 + offset) as u16);
            assert!(cd::KeyboardUsage::new(hid).is_ok());
        }
        assert_eq!(android_key_to_hid(7), Some(0x27));
        for d in 1..=9u32 {
            assert_eq!(android_key_to_hid(7 + d), Some((0x1D + d) as u16));
        }
        let expected = [
            (66, 0x28),  // Enter
            (160, 0x28), // Numpad Enter
            (67, 0x2A),  // Backspace
            (112, 0x4C), // Forward Delete
            (61, 0x2B),  // Tab
            (62, 0x2C),  // Space
            (111, 0x29), // Esc
            (19, 0x52),  // Up
            (20, 0x51),  // Down
            (21, 0x50),  // Left
            (22, 0x4F),  // Right
            (122, 0x4A), // Home
            (123, 0x4D), // End
            (92, 0x4B),  // Page Up
            (93, 0x4E),  // Page Down
            (124, 0x49), // Insert
            (69, 0x2D),  // Minus
            (70, 0x2E),  // Equals
            (71, 0x2F),  // Left Bracket
            (72, 0x30),  // Right Bracket
            (73, 0x31),  // Backslash
            (74, 0x33),  // Semicolon
            (75, 0x34),  // Apostrophe
            (68, 0x35),  // Grave
            (55, 0x36),  // Comma
            (56, 0x37),  // Period
            (76, 0x38),  // Slash
        ];
        for (android, hid) in expected {
            assert_eq!(android_key_to_hid(android), Some(hid));
            assert!(cd::KeyboardUsage::new(hid).is_ok());
        }
        for unsupported in [0, 3, 4, 24, 25, 26, 187, 9999] {
            assert_eq!(android_key_to_hid(unsupported), None);
        }
    }

    #[test]
    fn android_meta_to_hid_maps_modifiers_and_deduplicates() {
        assert_eq!(android_meta_to_hid(0), Vec::<u16>::new());
        assert_eq!(android_meta_to_hid(0x01), vec![225]);
        assert_eq!(android_meta_to_hid(0x40), vec![225]);
        assert_eq!(android_meta_to_hid(0x80), vec![225]);
        assert_eq!(android_meta_to_hid(0xC1), vec![225]);
        assert_eq!(android_meta_to_hid(0x02), vec![226]);
        assert_eq!(android_meta_to_hid(0x10), vec![226]);
        assert_eq!(android_meta_to_hid(0x20), vec![226]);
        assert_eq!(android_meta_to_hid(0x1000), vec![227]);
        assert_eq!(android_meta_to_hid(0x3000), vec![227]);
        assert_eq!(android_meta_to_hid(0x4000), vec![227]);
        assert_eq!(android_meta_to_hid(0x10000), vec![227]);
        assert_eq!(android_meta_to_hid(0x20000), vec![227]);
        assert_eq!(android_meta_to_hid(0x40000), vec![227]);
        assert_eq!(android_meta_to_hid(0x13000), vec![227]);
        assert_eq!(android_meta_to_hid(0x01 | 0x02 | 0x3000), vec![225, 226, 227]);
    }

    #[test]
    fn ascii_to_hid_covers_all_printable_ascii_and_rejects_non_printable() {
        for b in 0x20u8..=0x7Eu8 {
            let ch = b as char;
            let mapped = ascii_to_hid(ch);
            assert!(mapped.is_some(), "missing HID mapping for {ch:?} ({b:#x})");
            let (_, usage) = mapped.unwrap();
            assert!(cd::KeyboardUsage::new(usage).is_ok());
        }
        assert_eq!(ascii_to_hid('a'), Some((false, 0x04)));
        assert_eq!(ascii_to_hid('A'), Some((true, 0x04)));
        assert_eq!(ascii_to_hid('z'), Some((false, 0x1D)));
        assert_eq!(ascii_to_hid('Z'), Some((true, 0x1D)));
        assert_eq!(ascii_to_hid('0'), Some((false, 0x27)));
        assert_eq!(ascii_to_hid(')'), Some((true, 0x27)));
        assert_eq!(ascii_to_hid('1'), Some((false, 0x1E)));
        assert_eq!(ascii_to_hid('!'), Some((true, 0x1E)));
        assert_eq!(ascii_to_hid(' '), Some((false, 0x2C)));
        assert_eq!(ascii_to_hid('-'), Some((false, 0x2D)));
        assert_eq!(ascii_to_hid('_'), Some((true, 0x2D)));
        assert_eq!(ascii_to_hid('/'), Some((false, 0x38)));
        assert_eq!(ascii_to_hid('?'), Some((true, 0x38)));

        for b in 0x00u8..0x20u8 {
            assert_eq!(ascii_to_hid(b as char), None);
        }
        assert_eq!(ascii_to_hid(0x7F as char), None);
        assert_eq!(ascii_to_hid('\n'), None);
        assert_eq!(ascii_to_hid('\t'), None);
        assert_eq!(ascii_to_hid('中'), None);
        assert_eq!(ascii_to_hid('😀'), None);
    }

    #[test]
    fn can_type_direct_routes_short_ascii_vs_long_and_unicode() {
        assert!(!can_type_direct(""));
        assert!(can_type_direct("Hello, World! 123"));
        assert!(can_type_direct(&"a".repeat(64)));
        assert!(!can_type_direct(&"a".repeat(65)));
        assert!(!can_type_direct("line1\nline2"));
        assert!(!can_type_direct("你好"));
    }

    #[test]
    fn scroll_drag_points_scales_centers_and_clamps() {
        assert!(scroll_drag_points(100, 100, 400, 800, 0.0, 0.0).is_none());
        assert!(scroll_drag_points(100, 100, 400, 800, f32::NAN, f32::INFINITY).is_none());

        // Typical wheel-down tick (vs = -1.0): finger drags upward (to.y < from.y) around center.
        let (from, to) = scroll_drag_points(500, 500, 1000, 1000, 0.0, -1.0).unwrap();
        assert!((from.0 - 0.5).abs() < 1e-6);
        assert!((to.0 - 0.5).abs() < 1e-6);
        assert!(((from.1 + to.1) * 0.5 - 0.5).abs() < 1e-6);
        assert!(((to.1 - from.1) - (-0.08)).abs() < 1e-6);

        // Extreme scroll clamps span to SCROLL_DRAG_MAX and stays inside safe margins.
        let (from, to) = scroll_drag_points(0, 0, 1000, 1000, -16.0, 16.0).unwrap();
        assert!((to.0 - from.0).abs() <= SCROLL_DRAG_MAX + 1e-6);
        assert!((to.1 - from.1).abs() <= SCROLL_DRAG_MAX + 1e-6);
        assert!(from.0 >= SCROLL_SAFE_MARGIN && from.0 <= 1.0 - SCROLL_SAFE_MARGIN);
        assert!(from.1 >= SCROLL_SAFE_MARGIN && from.1 <= 1.0 - SCROLL_SAFE_MARGIN);
        assert!(to.0 >= SCROLL_SAFE_MARGIN && to.0 <= 1.0 - SCROLL_SAFE_MARGIN);
        assert!(to.1 >= SCROLL_SAFE_MARGIN && to.1 <= 1.0 - SCROLL_SAFE_MARGIN);
        assert!(to.0 < from.0);
        assert!(to.1 > from.1);

        // Zero dimensions fall back cleanly to center without division by zero.
        let (from, to) = scroll_drag_points(50, 50, 0, 0, 2.0, 0.0).unwrap();
        assert!(((from.0 + to.0) * 0.5 - 0.5).abs() < 1e-6);
        assert!(to.0 > from.0);
    }

    #[test]
    fn extract_snapshot_text_prioritizes_utf8_and_handles_edge_cases() {
        let make_snapshot = |entries: Vec<cd::PasteboardEntry>| cd::PasteboardSnapshot {
            pasteboard_name: Some(cd::GENERAL_PASTEBOARD.into()),
            change_count: Some(1),
            items: vec![cd::PasteboardItem {
                index: 0,
                types: entries.iter().map(|e| e.uti.clone()).collect(),
                data: entries,
            }],
        };

        // Prefers public.utf8-plain-text over public.plain-text.
        let snap = make_snapshot(vec![
            cd::PasteboardEntry {
                uti: "public.plain-text".into(),
                payload: cd::PasteboardPayload::Inline(b"plain".to_vec()),
            },
            cd::PasteboardEntry {
                uti: "public.utf8-plain-text".into(),
                payload: cd::PasteboardPayload::Inline("你好 🌍".as_bytes().to_vec()),
            },
        ]);
        assert_eq!(extract_snapshot_text(&snap).as_deref(), Some("你好 🌍"));

        // Falls back to public.plain-text when utf8 entry is invalid UTF-8.
        let snap = make_snapshot(vec![
            cd::PasteboardEntry {
                uti: "public.utf8-plain-text".into(),
                payload: cd::PasteboardPayload::Inline(vec![0xFF, 0xFE]),
            },
            cd::PasteboardEntry {
                uti: "public.plain-text".into(),
                payload: cd::PasteboardPayload::Inline(b"fallback".to_vec()),
            },
        ]);
        assert_eq!(extract_snapshot_text(&snap).as_deref(), Some("fallback"));

        // Empty, error, image-only, and oversized payloads return None.
        let empty = make_snapshot(vec![cd::PasteboardEntry {
            uti: "public.utf8-plain-text".into(),
            payload: cd::PasteboardPayload::Inline(Vec::new()),
        }]);
        assert_eq!(extract_snapshot_text(&empty), None);

        let image_only = make_snapshot(vec![cd::PasteboardEntry {
            uti: cd::UTI_PNG.into(),
            payload: cd::PasteboardPayload::Inline(vec![137, 80, 78, 71]),
        }]);
        assert_eq!(extract_snapshot_text(&image_only), None);

        let oversized = make_snapshot(vec![cd::PasteboardEntry {
            uti: "public.utf8-plain-text".into(),
            payload: cd::PasteboardPayload::Inline(vec![b'x'; CLIPBOARD_INLINE_MAX_BYTES as usize + 1]),
        }]);
        assert_eq!(extract_snapshot_text(&oversized), None);

        let promised = make_snapshot(vec![
            cd::PasteboardEntry {
                uti: "public.utf8-plain-text".into(),
                payload: cd::PasteboardPayload::Promised { size: Some(128) },
            },
            cd::PasteboardEntry {
                uti: "public.plain-text".into(),
                payload: cd::PasteboardPayload::Error("unavailable".into()),
            },
        ]);
        assert_eq!(extract_snapshot_text(&promised), None);
        assert_eq!(find_promised_text(&promised), Some((0, "public.utf8-plain-text")));

        let huge_promised = make_snapshot(vec![cd::PasteboardEntry {
            uti: "public.utf8-plain-text".into(),
            payload: cd::PasteboardPayload::Promised {
                size: Some(CLIPBOARD_INLINE_MAX_BYTES + 1),
            },
        }]);
        assert_eq!(find_promised_text(&huge_promised), None);
    }

    #[test]
    fn orientation_name_formats_all_variants() {
        assert_eq!(orientation_name(&cd::Orientation::Portrait), "portrait");
        assert_eq!(
            orientation_name(&cd::Orientation::PortraitUpsideDown),
            "portraitUpsideDown"
        );
        assert_eq!(
            orientation_name(&cd::Orientation::LandscapeLeft),
            "landscapeLeft"
        );
        assert_eq!(
            orientation_name(&cd::Orientation::LandscapeRight),
            "landscapeRight"
        );
        assert_eq!(orientation_name(&cd::Orientation::FaceUp), "faceUp");
        assert_eq!(orientation_name(&cd::Orientation::FaceDown), "faceDown");
        assert_eq!(
            orientation_name(&cd::Orientation::Unknown("custom".into())),
            "custom"
        );
    }
}
