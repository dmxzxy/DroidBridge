//! Real-time iOS system log streaming via `com.apple.syslog_relay`
//! (Lockdown with RSD fallback), formatted as Android `logcat -v threadtime`.

use super::core::Core;
use crate::AppState;
use idevice::{
    IdeviceError, IdeviceService, provider::UsbmuxdProvider, syslog_relay::SyslogRelayClient,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::time::timeout;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Header {
    /// "MM-DD HH:MM:SS.mmm"
    ts: String,
    pid: u32,
    /// Android logcat level letter: D / I / W / E / F
    lv: char,
    tag: String,
}

impl Header {
    fn format(&self, msg: &str) -> String {
        format!(
            "{} {:>5} {:>5} {} {}: {}",
            self.ts, self.pid, self.pid, self.lv, self.tag, msg
        )
    }

    fn fallback_now() -> Self {
        Self {
            ts: chrono::Local::now().format("%m-%d %H:%M:%S.000").to_string(),
            pid: 0,
            lv: 'I',
            tag: "syslog".to_string(),
        }
    }
}

fn next_tok<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let r = rest.trim_start();
    if r.is_empty() {
        return None;
    }
    let end = r.find(char::is_whitespace).unwrap_or(r.len());
    *rest = &r[end..];
    Some(&r[..end])
}

fn parse_month(s: &str) -> Option<&'static str> {
    match s {
        "Jan" => Some("01"),
        "Feb" => Some("02"),
        "Mar" => Some("03"),
        "Apr" => Some("04"),
        "May" => Some("05"),
        "Jun" => Some("06"),
        "Jul" => Some("07"),
        "Aug" => Some("08"),
        "Sep" => Some("09"),
        "Oct" => Some("10"),
        "Nov" => Some("11"),
        "Dec" => Some("12"),
        _ => None,
    }
}

fn format_time(s: &str) -> Option<String> {
    let (hms, frac) = match s.split_once('.') {
        Some((h, f)) => (h, Some(f)),
        None => (s, None),
    };
    let b = hms.as_bytes();
    if b.len() != 8
        || b[2] != b':'
        || b[5] != b':'
        || ![0, 1, 3, 4, 6, 7].into_iter().all(|i| b[i].is_ascii_digit())
    {
        return None;
    }
    let hh: u8 = hms[0..2].parse().ok()?;
    let mm: u8 = hms[3..5].parse().ok()?;
    let ss: u8 = hms[6..8].parse().ok()?;
    if hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    let mmm = match frac {
        None => "000".to_string(),
        Some(f) if !f.is_empty() && f.bytes().all(|c| c.is_ascii_digit()) => {
            let mut digits: String = f.chars().take(3).collect();
            while digits.len() < 3 {
                digits.push('0');
            }
            digits
        }
        Some(_) => return None,
    };
    Some(format!("{hms}.{mmm}"))
}

fn map_level(level: &str) -> char {
    match level.to_ascii_lowercase().as_str() {
        "fault" => 'F',
        "error" => 'E',
        "warning" => 'W',
        "notice" | "info" => 'I',
        "debug" => 'D',
        _ => 'I',
    }
}

/// Parse one Apple syslog header line:
/// `Dec 16 17:40:01 iPhone SpringBoard[54] <Notice>: Hello`
fn parse_syslog_header(line: &str) -> Option<(Header, &str)> {
    let mut r = line.trim_start();
    let mm = parse_month(next_tok(&mut r)?)?;
    let day: u8 = next_tok(&mut r)?.parse().ok()?;
    if !(1..=31).contains(&day) {
        return None;
    }
    let time = format_time(next_tok(&mut r)?)?;
    let rest = r.trim_start();

    let (meta, msg) = if let Some((m, body)) = rest.split_once(": ") {
        (m, body)
    } else if let Some(m) = rest.strip_suffix(':') {
        (m, "")
    } else {
        return None;
    };

    let meta = meta.trim_end();
    let (meta, lv) = if let Some(no_gt) = meta.strip_suffix('>')
        && let Some((before, level_str)) = no_gt.rsplit_once('<')
        && !level_str.is_empty()
        && !level_str.contains(char::is_whitespace)
    {
        (before.trim_end(), map_level(level_str))
    } else {
        (meta, 'I')
    };

    let (meta, pid) = if let Some(no_br) = meta.strip_suffix(']')
        && let Some((before, pid_str)) = no_br.rsplit_once('[')
        && let Ok(pid) = pid_str.parse::<u32>()
    {
        (before.trim_end(), pid)
    } else {
        (meta, 0)
    };

    let raw_tag = meta
        .rsplit_once(char::is_whitespace)
        .map(|(_, proc_name)| proc_name)
        .unwrap_or(meta)
        .trim_end_matches(':');
    let tag = if raw_tag.is_empty() { "syslog" } else { raw_tag };

    Some((
        Header {
            ts: format!("{mm}-{day:02} {time}"),
            pid,
            lv,
            tag: tag.to_string(),
        },
        msg,
    ))
}

fn format_syslog_lines(raw: &str, last: &mut Option<Header>) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in raw.split('\n') {
        let line = raw_line
            .trim_end_matches(['\r', '\0'])
            .trim_start_matches('\0');
        if line.trim().is_empty() {
            continue;
        }
        if let Some((hdr, msg)) = parse_syslog_header(line) {
            out.push(hdr.format(msg));
            *last = Some(hdr);
        } else if let Some(hdr) = last.as_ref() {
            out.push(hdr.format(line));
        } else {
            let hdr = Header::fallback_now();
            out.push(hdr.format(line));
            *last = Some(hdr);
        }
    }
    out
}

/// Convert Apple `syslog_relay` output (possibly multi-line) into Android
/// `logcat -v threadtime` lines (`MM-DD HH:MM:SS.mmm PID TID L Tag: msg`).
#[cfg(test)]
pub(crate) fn format_syslog_line(raw: &str) -> Vec<String> {
    format_syslog_lines(raw, &mut None)
}

async fn connect(provider: &UsbmuxdProvider) -> Result<(SyslogRelayClient, Option<Core>), String> {
    let lockdown_err = match timeout(Duration::from_secs(8), SyslogRelayClient::connect(provider))
        .await
    {
        Ok(Ok(client)) => return Ok((client, None)),
        Ok(Err(e)) => e.to_string(),
        Err(_) => "timed out".to_string(),
    };
    tracing::debug!("iOS syslog_relay via lockdown failed ({lockdown_err}), falling back to RSD");
    let core = timeout(Duration::from_secs(10), Core::open(provider))
        .await
        .map_err(|_| {
            crate::tr!(
                "连接 iOS 日志服务超时（Lockdown: {lockdown_err}）",
                "Timed out connecting to iOS syslog service (Lockdown: {lockdown_err})"
            )
        })?
        .map_err(|e| format!("syslog_relay failed (lockdown: {lockdown_err}; RSD: {e})"))?;
    let client = core
        .service::<SyslogRelayClient>()
        .await
        .map_err(|e| format!("syslog_relay RSD failed (lockdown: {lockdown_err}; RSD: {e})"))?;
    Ok((client, Some(core)))
}

static FOREGROUND: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn fg_cache() -> &'static Mutex<HashMap<String, String>> {
    FOREGROUND.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_bundle_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')
}

fn looks_like_bundle(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 5 || bytes.len() > 255 || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    let mut parts = 0usize;
    for part in s.split('.') {
        if part.is_empty() || !part.bytes().all(is_bundle_char) {
            return false;
        }
        parts += 1;
    }
    parts >= 3 && !s.eq_ignore_ascii_case("com.apple.springboard")
}

fn extract_bundle_after(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && is_bundle_char(bytes[i]) {
                i += 1;
            }
            let cand = &s[start..i];
            let cand = cand.strip_suffix("-default").unwrap_or(cand);
            if looks_like_bundle(cand) {
                return Some(cand.to_string());
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Detect foreground app transitions from SpringBoard / FrontBoard / runningboardd syslog lines.
fn extract_foreground_bundle(tag: &str, body: &str) -> Option<String> {
    let t = tag.to_ascii_lowercase();
    if !(t.contains("springboard") || t.contains("frontboard") || t.contains("runningboard")) {
        return None;
    }
    let low = body.to_ascii_lowercase();
    for marker in ["sceneid:", "application<"] {
        if let Some(pos) = low.find(marker) {
            let rest = &body[pos + marker.len()..];
            if let Some(pkg) = extract_bundle_after(rest) {
                if low.contains("foreground")
                    || low.contains("frontmost")
                    || low.contains("focused")
                    || low.contains("activating")
                    || low.contains("became active")
                    || marker == "sceneid:"
                {
                    return Some(pkg);
                }
            }
        }
    }
    for kw in ["frontmost", "foreground"] {
        if let Some(pos) = low.find(kw) {
            if let Some(pkg) = extract_bundle_after(&body[pos + kw.len()..]) {
                return Some(pkg);
            }
        }
    }
    None
}

fn record_foreground_from_formatted(serial: &str, line: &str) {
    let Some((_, rest)) = line.split_once(": ") else {
        return;
    };
    let head = &line[..line.len() - rest.len() - 2];
    let tag = head.split_whitespace().last().unwrap_or("");
    if let Some(pkg) = extract_foreground_bundle(tag, rest) {
        fg_cache().lock().unwrap().insert(serial.to_string(), pkg);
    }
}

/// Current foreground bundle ID for an iOS device (syslog transitions first, then running user app).
pub(crate) async fn foreground(st: &AppState, serial: &str) -> Option<String> {
    if let Some(cached) = fg_cache().lock().unwrap().get(serial).cloned() {
        return Some(cached);
    }
    super::apps::running_user_bundle(st, serial).await
}

/// Running PIDs for an iOS bundle ID (used by Logcat app filtering).
pub(crate) async fn pidof(st: &AppState, serial: &str, pkg: &str) -> Vec<u32> {
    super::apps::pids_for_bundle(st, serial, pkg).await
}

/// Stream live system logs from an iOS device until `on_line` returns `false`,
/// the stream ends, or a transport error occurs.
pub(crate) async fn stream_device(
    st: Arc<AppState>,
    serial: String,
    mut on_line: impl FnMut(String) -> bool,
) -> Result<(), String> {
    let provider = super::provider_for(&st, &serial).await?;
    drop(st);
    let (mut client, _core) = connect(&provider).await?;
    let mut last = None;
    loop {
        match client.next().await {
            Ok(raw) => {
                for line in format_syslog_lines(&raw, &mut last) {
                    record_foreground_from_formatted(&serial, &line);
                    if !on_line(line) {
                        return Ok(());
                    }
                }
            }
            Err(IdeviceError::UnexpectedResponse(msg)) if msg.contains("EOF") => return Ok(()),
            Err(e) => return Err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mirrors `crate::logcat::parse()` and `web/js/logcat.js`'s `LOG_RE`.
    fn parse_threadtime(line: &str) -> Option<(String, u32, u32, char, String, String)> {
        let s = line.trim_start();
        let mut r = s;
        let date = next_tok(&mut r)?;
        let (mm, dd) = date.split_once('-')?;
        if mm.len() != 2 || dd.len() != 2 || !mm.bytes().chain(dd.bytes()).all(|b| b.is_ascii_digit()) {
            return None;
        }
        let time = next_tok(&mut r)?;
        let (hms, ms) = time.split_once('.')?;
        if hms.len() != 8 || !ms.bytes().all(|b| b.is_ascii_digit()) || ms.is_empty() {
            return None;
        }
        let ts = format!("{date} {time}");
        let pid: u32 = next_tok(&mut r)?.parse().ok()?;
        let tid: u32 = next_tok(&mut r)?.parse().ok()?;
        let lv_str = next_tok(&mut r)?;
        let lv = match lv_str {
            "V" | "D" | "I" | "W" | "E" | "F" | "A" => lv_str.chars().next()?,
            _ => return None,
        };
        let body = r.trim_start();
        let (tag, msg) = body.split_once(": ")?;
        Some((ts, pid, tid, lv, tag.trim_end().to_string(), msg.to_string()))
    }

    #[test]
    fn formats_double_digit_day() {
        let lines = format_syslog_line("Dec 16 17:40:01 iPhone SpringBoard[54] <Notice>: Hello");
        assert_eq!(lines.len(), 1);
        let (ts, pid, tid, lv, tag, msg) = parse_threadtime(&lines[0]).expect("valid threadtime");
        assert_eq!(ts, "12-16 17:40:01.000");
        assert_eq!(pid, 54);
        assert_eq!(tid, 54);
        assert_eq!(lv, 'I');
        assert_eq!(tag, "SpringBoard");
        assert_eq!(msg, "Hello");
    }

    #[test]
    fn formats_single_digit_day_with_padding() {
        let lines = format_syslog_line("Dec  6 09:05:01 iPhone backboardd[62] <Debug>: Wakeup");
        assert_eq!(lines.len(), 1);
        let (ts, pid, tid, lv, tag, msg) = parse_threadtime(&lines[0]).expect("valid threadtime");
        assert_eq!(ts, "12-06 09:05:01.000");
        assert_eq!(pid, 62);
        assert_eq!(tid, 62);
        assert_eq!(lv, 'D');
        assert_eq!(tag, "backboardd");
        assert_eq!(msg, "Wakeup");
    }

    #[test]
    fn maps_all_months() {
        let months = [
            ("Jan", "01"),
            ("Feb", "02"),
            ("Mar", "03"),
            ("Apr", "04"),
            ("May", "05"),
            ("Jun", "06"),
            ("Jul", "07"),
            ("Aug", "08"),
            ("Sep", "09"),
            ("Oct", "10"),
            ("Nov", "11"),
            ("Dec", "12"),
        ];
        for (name, num) in months {
            let input = format!("{name}  1 00:00:00 iPhone launchd[1] <Info>: tick");
            let lines = format_syslog_line(&input);
            let (ts, ..) = parse_threadtime(&lines[0]).expect("valid threadtime");
            assert_eq!(ts, format!("{num}-01 00:00:00.000"));
        }
    }

    #[test]
    fn maps_all_syslog_levels() {
        let cases = [
            ("<Fault>", 'F'),
            ("<Error>", 'E'),
            ("<Warning>", 'W'),
            ("<Notice>", 'I'),
            ("<Info>", 'I'),
            ("<Debug>", 'D'),
            ("<Unknown>", 'I'),
        ];
        for (level, expected) in cases {
            let input = format!("Dec 16 17:40:01 iPhone wifid[101] {level}: msg");
            let lines = format_syslog_line(&input);
            let (_, pid, _, lv, tag, msg) = parse_threadtime(&lines[0]).expect("valid threadtime");
            assert_eq!(lv, expected, "level {level}");
            assert_eq!(pid, 101);
            assert_eq!(tag, "wifid");
            assert_eq!(msg, "msg");
        }

        // Missing level defaults to I
        let lines = format_syslog_line("Dec 16 17:40:01 iPhone wifid[101]: plain message");
        let (_, pid, _, lv, tag, msg) = parse_threadtime(&lines[0]).expect("valid threadtime");
        assert_eq!(lv, 'I');
        assert_eq!(pid, 101);
        assert_eq!(tag, "wifid");
        assert_eq!(msg, "plain message");
    }

    #[test]
    fn handles_missing_pid_and_subsystem_and_spaced_hostname() {
        let lines = format_syslog_line("Apr  9 08:15:00 iPhone kernel <Warning>: Low memory");
        let (ts, pid, tid, lv, tag, msg) = parse_threadtime(&lines[0]).expect("valid threadtime");
        assert_eq!(ts, "04-09 08:15:00.000");
        assert_eq!(pid, 0);
        assert_eq!(tid, 0);
        assert_eq!(lv, 'W');
        assert_eq!(tag, "kernel");
        assert_eq!(msg, "Low memory");

        let lines = format_syslog_line(
            "Mar 15 14:22:33 John's iPhone kernel(AppleSEPKeyStore)[0] <Notice>: keybag: locked",
        );
        let (_, pid, _, lv, tag, msg) = parse_threadtime(&lines[0]).expect("valid threadtime");
        assert_eq!(pid, 0);
        assert_eq!(lv, 'I');
        assert_eq!(tag, "kernel(AppleSEPKeyStore)");
        assert_eq!(msg, "keybag: locked");
    }

    #[test]
    fn preserves_header_on_multiline_continuation_and_switches_on_next_entry() {
        let raw = concat!(
            "Dec 16 17:40:01 iPhone MyApp[999] <Error>: Uncaught exception\n",
            "    0   CoreFoundation  0x00001234\n",
            "    May fail if disk is full\n",
            "Dec 16 17:40:02 iPhone wifid[101] <Warning>: Signal weak\n",
        );
        let lines = format_syslog_line(raw);
        assert_eq!(lines.len(), 4);

        for (i, expected_msg) in [
            "Uncaught exception",
            "    0   CoreFoundation  0x00001234",
            "    May fail if disk is full",
        ]
        .into_iter()
        .enumerate()
        {
            let (ts, pid, tid, lv, tag, msg) =
                parse_threadtime(&lines[i]).expect("valid threadtime");
            assert_eq!(ts, "12-16 17:40:01.000");
            assert_eq!(pid, 999);
            assert_eq!(tid, 999);
            assert_eq!(lv, 'E');
            assert_eq!(tag, "MyApp");
            assert_eq!(msg, expected_msg);
        }

        let (ts, pid, tid, lv, tag, msg) = parse_threadtime(&lines[3]).expect("valid threadtime");
        assert_eq!(ts, "12-16 17:40:02.000");
        assert_eq!(pid, 101);
        assert_eq!(tid, 101);
        assert_eq!(lv, 'W');
        assert_eq!(tag, "wifid");
        assert_eq!(msg, "Signal weak");
    }

    #[test]
    fn handles_standalone_non_syslog_and_empty_inputs() {
        assert!(format_syslog_line("").is_empty());
        assert!(format_syslog_line("\0\r\n  \n\0").is_empty());

        let lines = format_syslog_line("standalone line without syslog header\0");
        assert_eq!(lines.len(), 1);
        let (_, pid, tid, lv, tag, msg) = parse_threadtime(&lines[0]).expect("valid threadtime");
        assert_eq!(pid, 0);
        assert_eq!(tid, 0);
        assert_eq!(lv, 'I');
        assert_eq!(tag, "syslog");
        assert_eq!(msg, "standalone line without syslog header");
    }

    #[test]
    fn normalizes_fractional_seconds() {
        let lines = format_syslog_line("Nov  5 12:34:56.42 iPhone SpringBoard[54] <Info>: hi");
        let (ts, ..) = parse_threadtime(&lines[0]).expect("valid threadtime");
        assert_eq!(ts, "11-05 12:34:56.420");

        let lines = format_syslog_line("Nov  5 12:34:56.987654 iPhone SpringBoard[54] <Info>: hi");
        let (ts, ..) = parse_threadtime(&lines[0]).expect("valid threadtime");
        assert_eq!(ts, "11-05 12:34:56.987");
    }

    #[test]
    fn extracts_foreground_bundle_from_springboard_and_runningboard() {
        assert_eq!(
            extract_foreground_bundle(
                "SpringBoard",
                "Frontmost application changed to com.example.demo"
            )
            .as_deref(),
            Some("com.example.demo")
        );
        assert_eq!(
            extract_foreground_bundle(
                "runningboardd",
                "Acquiring assertion for application<com.tencent.xin> foreground state"
            )
            .as_deref(),
            Some("com.tencent.xin")
        );
        assert_eq!(
            extract_foreground_bundle(
                "FrontBoard",
                "Updating sceneID:com.apple.mobilesafari-default"
            )
            .as_deref(),
            Some("com.apple.mobilesafari")
        );
        assert_eq!(
            extract_foreground_bundle("SpringBoard", "Frontmost: com.apple.springboard"),
            None
        );
        assert_eq!(
            extract_foreground_bundle("SomeOtherApp", "foreground com.example.demo"),
            None
        );
    }
}
