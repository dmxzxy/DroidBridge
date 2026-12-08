//! 性能浮层数据：/ws/perf?serial=...
//!
//! 每秒在设备上执行一次采集脚本，推送前台应用的帧率、CPU、内存，以及整机 CPU、内存、温度、电量：
//!   {"type":"perf", "pkg":"com.x", "fps":59.8, "cpu":23.1, "app_cpu":8.2, "mem_used":5120, "mem_total":7672,
//!    "app_mem":412, "cpu_temp":43.2, "batt_temp":29.4, "level":64, "charging":true}
//!   {"type":"end","msg":".."}   设备断开等
//!
//! 帧率优先用 SurfaceFlinger 的帧时间戳（游戏、SurfaceView 也能统计），取不到时用 dumpsys gfxinfo 的累计帧数。

use crate::{adb, hdc, AppState};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 慢速采集脚本：前台应用、电量、温度、图层列表（每 3 次采样执行一次）
const SCRIPT_SLOW: &str = r#"
P=$(dumpsys window 2>/dev/null | grep -E 'mCurrentFocus|mFocusedApp' | sed -nE 's/.* ([A-Za-z0-9_.]+)\/.*/\1/p' | head -1)
echo "P $P"
dumpsys battery 2>/dev/null | grep -E '^  (level|temperature|status):'
dumpsys thermalservice 2>/dev/null | sed -n '/Current temperatures from HAL/,/^[^ \t]/p' | grep -m12 'Temperature{'
if [ -n "$P" ]; then
  dumpsys SurfaceFlinger --list 2>/dev/null | sed -E 's/^RequestedLayerState\{//; s/ parentId=.*$//' | grep -F "$P/" | grep -vE 'ActivityRecord|InputSink|Background for' | head -8 | while IFS= read -r L; do echo "L $L"; done
fi
"#;

/// 快速采集脚本（变量 PKG / SINCE / PSS，位置参数为要统计帧率的图层）
const SCRIPT_FAST: &str = r#"
echo "N $(nproc 2>/dev/null)"
head -1 /proc/stat
grep -E '^(MemTotal|MemAvailable):' /proc/meminfo
if [ -n "$PKG" ]; then
  PID=$(pidof $PKG | cut -d' ' -f1)
  if [ -n "$PID" ]; then
    echo "T $PID $(cut -d' ' -f14,15 /proc/$PID/stat)"
    echo "R $(sed -nE 's/^VmRSS:[^0-9]*([0-9]+).*/\1/p' /proc/$PID/status)"
    [ "$PSS" = 1 ] && echo "S $(dumpsys meminfo $PID 2>/dev/null | sed -nE 's/.*TOTAL PSS:[^0-9]*([0-9]+).*/\1/p;s/^ *TOTAL:? +([0-9]+).*/\1/p' | head -1)"
  fi
  dumpsys gfxinfo $PKG 2>/dev/null | grep -m1 'Total frames rendered' | sed -nE 's/.*: ([0-9]+).*/G \1/p'
  echo "U $(cut -d' ' -f1 /proc/uptime)"
  for L in "$@"; do
    dumpsys SurfaceFlinger --latency "$L" 2>/dev/null | awk -v s="$SINCE" 'NR>1 && $2>s && $2<9e18 {c++; if(!a||$2<a)a=$2; if($2>m)m=$2} END{printf "F %d %.0f %.0f\n", c, a, m}'
  done
fi
"#;

/// 鸿蒙慢速采集脚本：前台应用、电量/电池温度、CPU 温度
const SCRIPT_SLOW_HARMONY: &str = r#"
echo "@@AA"
aa dump -a 2>/dev/null | grep -E 'bundle name \[|state #FOREGROUND'
echo "@@END"
hidumper -s 3302 -a -i 2>/dev/null | grep -E 'capacity:|temperature:|chargingStatus:'
for z in /sys/class/thermal/thermal_zone*; do
  [ -r "$z/type" ] && [ -r "$z/temp" ] && echo "Z $(cat "$z/type" 2>/dev/null) $(cat "$z/temp" 2>/dev/null)"
done 2>/dev/null | head -20
"#;

/// 鸿蒙快速采集脚本（变量 PKG / PSS）
const SCRIPT_FAST_HARMONY: &str = r#"
echo "N $(nproc 2>/dev/null)"
head -1 /proc/stat
grep -E '^(MemTotal|MemAvailable):' /proc/meminfo
echo "U $(cut -d' ' -f1 /proc/uptime)"
if [ -n "$PKG" ]; then
  PID=$(pidof "$PKG" 2>/dev/null | cut -d' ' -f1)
  if [ -n "$PID" ]; then
    echo "T $PID $(cut -d' ' -f14,15 /proc/$PID/stat 2>/dev/null)"
    echo "R $(sed -nE 's/^VmRSS:[^0-9]*([0-9]+).*/\1/p' /proc/$PID/status 2>/dev/null)"
    [ "$PSS" = 1 ] && echo "S $(hidumper --mem "$PID" 2>/dev/null | awk '/Total/{for(i=2;i<=NF;i++) if($i~/^[0-9]+$/){print $i; exit}}')"
  fi
fi
"#;

/// 给设备端 sh 用的单引号字符串
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// 慢速采样结果里的图层列表（`L 图层名` 行）
fn layers_of(slow: &str) -> Vec<String> {
    slow.lines()
        .filter_map(|l| l.strip_prefix("L "))
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// 快速采样命令：包名与图层列表沿用上一次慢速采样
fn fast_cmd(slow: &str, since: f64, pss: bool) -> String {
    let pkg = slow.lines().find_map(|l| l.strip_prefix("P ")).unwrap_or("").trim();
    let layers: Vec<String> = layers_of(slow).iter().map(|l| sh_quote(l)).collect();
    format!(
        "SINCE={since:.0}; PSS={}; PKG={}; set -- {}; {SCRIPT_FAST}",
        u8::from(pss),
        sh_quote(pkg),
        layers.join(" ")
    )
}

/// 鸿蒙慢速采样输出中的前台包名
fn harmony_pkg_of(slow: &str) -> String {
    let aa = slow
        .split_once("@@AA")
        .and_then(|(_, rest)| rest.split_once("@@END").map(|(body, _)| body))
        .unwrap_or("");
    crate::logcat::foreground_harmony(aa).unwrap_or_default()
}

/// 鸿蒙快速采样命令
fn fast_cmd_harmony(slow: &str, pss: bool) -> String {
    let pkg = harmony_pkg_of(slow);
    format!("PSS={}; PKG={}; {SCRIPT_FAST_HARMONY}", u8::from(pss), sh_quote(&pkg))
}

/// 一次采样的原始结果
#[derive(Debug, Default, PartialEq)]
struct Sample {
    pkg: String,
    ncpu: u32,
    /// /proc/stat：(总时间, 空闲时间)
    cpu: Option<(u64, u64)>,
    mem_total_kb: Option<u64>,
    mem_avail_kb: Option<u64>,
    level: Option<u32>,
    batt_temp: Option<f64>,
    charging: Option<bool>,
    cpu_temp: Option<f64>,
    /// (pid, utime+stime)
    proc_ticks: Option<(u32, u64)>,
    rss_kb: Option<u64>,
    pss_kb: Option<u64>,
    gfx_frames: Option<u64>,
    uptime: Option<f64>,
    /// 帧数最多的图层：(帧数, 最早, 最晚) 时间戳 ns
    frames: Option<(u64, f64, f64)>,
}

fn parse(out: &str) -> Sample {
    let mut s = Sample::default();
    if let Some((_, rest)) = out.split_once("@@AA") {
        if let Some((aa, _)) = rest.split_once("@@END") {
            if let Some(pkg) = crate::logcat::foreground_harmony(aa) {
                s.pkg = pkg;
            }
        }
    }
    let num = |t: Option<&str>| t.and_then(|v| v.trim().parse::<u64>().ok());
    for line in out.lines() {
        let line = line.trim_end_matches('\r');
        let t = line.trim_start();
        let mut it = t.split_whitespace();
        match it.next() {
            Some("P") => s.pkg = it.next().unwrap_or("").to_string(),
            Some("N") => s.ncpu = num(it.next()).unwrap_or(0) as u32,
            Some("cpu") => {
                let v: Vec<u64> = it.filter_map(|x| x.parse().ok()).collect();
                if v.len() >= 5 {
                    let total: u64 = v.iter().take(8).sum();
                    s.cpu = Some((total, v[3] + v[4]));
                }
            }
            Some("MemTotal:") => s.mem_total_kb = num(it.next()),
            Some("MemAvailable:") => s.mem_avail_kb = num(it.next()),
            Some("level:") | Some("capacity:") => s.level = num(it.next()).map(|v| v as u32),
            Some("temperature:") => s.batt_temp = num(it.next()).map(|v| v as f64 / 10.0),
            // BatteryManager.BATTERY_STATUS_CHARGING = 2，FULL = 5
            Some("status:") => s.charging = num(it.next()).map(|v| v == 2 || v == 5),
            // OpenHarmony BatteryChargeState: 1 = ENABLE (充电中), 3 = FULL
            Some("chargingStatus:") => s.charging = num(it.next()).map(|v| v == 1 || v == 3),
            Some("Z") => {
                // Linux thermal_zone：Z <type> <millidegC or degC>
                let kind = it.next().unwrap_or("").to_ascii_lowercase();
                if kind.contains("cpu") || kind.contains("soc") || kind.contains("cluster") {
                    if let Some(raw) = it.next().and_then(|v| v.parse::<f64>().ok()) {
                        let c = if raw > 1000.0 { raw / 1000.0 } else if raw > 200.0 { raw / 10.0 } else { raw };
                        if (0.0..150.0).contains(&c) {
                            s.cpu_temp = Some(s.cpu_temp.map_or(c, |prev: f64| prev.max(c)));
                        }
                    }
                }
            }
            Some("T") => {
                let v: Vec<u64> = it.filter_map(|x| x.parse().ok()).collect();
                if v.len() == 3 {
                    s.proc_ticks = Some((v[0] as u32, v[1] + v[2]));
                }
            }
            Some("R") => s.rss_kb = num(it.next()),
            Some("S") => s.pss_kb = num(it.next()).filter(|v| *v > 0),
            Some("G") => s.gfx_frames = num(it.next()),
            Some("U") => s.uptime = it.next().and_then(|v| v.parse().ok()),
            Some("F") => {
                let v: Vec<f64> = it.filter_map(|x| x.parse().ok()).collect();
                if v.len() == 3 && v[0] > 0.0 && s.frames.is_none_or(|f| v[0] as u64 > f.0) {
                    s.frames = Some((v[0] as u64, v[1], v[2]));
                }
            }
            _ => {
                // Temperature{mValue=43.2, mType=0, mName=CPU, mStatus=0}，取 CPU（mType=0）中的最高值
                if let Some(rest) = t.strip_prefix("Temperature{mValue=") {
                    let val = rest.split(',').next().and_then(|v| v.parse::<f64>().ok());
                    if let Some(v) = val.filter(|_| t.contains("mType=0,")) {
                        s.cpu_temp = Some(s.cpu_temp.map_or(v, |c: f64| c.max(v)));
                    }
                }
            }
        }
    }
    s
}

/// 两次采样之间的状态
#[derive(Default)]
struct Prev {
    cpu: Option<(u64, u64)>,
    proc_ticks: Option<(String, u32, u64)>,
    uptime: Option<f64>,
    since: f64,
    gfx: Option<(String, u64)>,
    pss: Option<(String, u64)>,
}

/// SurfaceFlinger 每个图层只保留最近 127 帧，超过就按这些帧的时间跨度计算
const SF_HISTORY: u64 = 127;

fn compute(s: &Sample, p: &mut Prev) -> serde_json::Value {
    let elapsed = match (s.uptime, p.uptime) {
        (Some(a), Some(b)) if a > b => Some(a - b),
        _ => None,
    };
    let cpu = match (s.cpu, p.cpu) {
        (Some((t, i)), Some((pt, pi))) if t > pt => Some(100.0 * (1.0 - (i.saturating_sub(pi)) as f64 / (t - pt) as f64)),
        _ => None,
    };
    // 应用 CPU：占整机的百分比（与系统 CPU 同一口径）
    let app_cpu = match (&s.proc_ticks, &p.proc_ticks, elapsed) {
        (Some((pid, tk)), Some((ppkg, ppid, ptk)), Some(e)) if *ppkg == s.pkg && pid == ppid && tk >= ptk => {
            let n = s.ncpu.max(1) as f64;
            Some(((tk - ptk) as f64 / 100.0 / e / n * 100.0).min(100.0))
        }
        _ => None,
    };
    let fps = match (s.frames, elapsed) {
        (Some((n, a, m)), _) if p.since > 0.0 && n >= SF_HISTORY - 1 && m > a => Some((n - 1) as f64 / ((m - a) / 1e9)),
        (Some((n, _, _)), Some(e)) if p.since > 0.0 => Some(n as f64 / e),
        (None, Some(e)) if p.since > 0.0 => match (s.gfx_frames, &p.gfx) {
            (Some(g), Some((pkg, pg))) if *pkg == s.pkg && g >= *pg => Some((g - pg) as f64 / e),
            _ => Some(0.0),
        },
        _ => None,
    };
    if let Some(v) = s.pss_kb.filter(|_| !s.pkg.is_empty()) {
        p.pss = Some((s.pkg.clone(), v));
    }
    let app_mem_kb = p.pss.as_ref().filter(|(pkg, _)| *pkg == s.pkg).map(|(_, v)| *v).or(s.rss_kb);

    p.cpu = s.cpu.or(p.cpu);
    p.proc_ticks = s.proc_ticks.map(|(pid, tk)| (s.pkg.clone(), pid, tk));
    p.uptime = s.uptime.or(p.uptime);
    p.gfx = s.gfx_frames.map(|g| (s.pkg.clone(), g));
    // 首次采样也记下最新帧时间，下一次只统计之后的帧；没有帧时用一个很小的正数表示“已初始化”
    p.since = s.frames.map(|f| f.2).unwrap_or(p.since).max(p.since).max(1.0);

    let r1 = |v: f64| (v * 10.0).round() / 10.0;
    json!({
        "type": "perf",
        "pkg": s.pkg,
        "fps": fps.map(r1),
        "cpu": cpu.map(r1),
        "app_cpu": app_cpu.map(r1),
        "mem_total": s.mem_total_kb.map(|v| v / 1024),
        "mem_used": s.mem_total_kb.zip(s.mem_avail_kb).map(|(t, a)| t.saturating_sub(a) / 1024),
        "app_mem": app_mem_kb.map(|v| v / 1024),
        "cpu_temp": s.cpu_temp.map(r1),
        "batt_temp": s.batt_temp,
        "level": s.level,
        "charging": s.charging,
    })
}

async fn run_shell(st: &AppState, serial: &str, harmony: bool, cmd: &str) -> Result<String, String> {
    if harmony {
        let hdc_path = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
        hdc::shell(&hdc_path, serial, cmd, Duration::from_secs(8)).await
    } else {
        adb::run_timeout(&st.cfg.adb, &["-s", serial, "shell", cmd], Duration::from_secs(8)).await
    }
}

/// 单次性能快照（采样两次、间隔 1 秒，得到帧率与 CPU）
pub async fn snapshot(st: &AppState, serial: &str) -> Result<serde_json::Value, String> {
    let harmony = crate::is_harmony(st, serial).await;
    let mut prev = Prev::default();
    let mut last = serde_json::Value::Null;
    let slow_script = if harmony { SCRIPT_SLOW_HARMONY } else { SCRIPT_SLOW };
    let slow = run_shell(st, serial, harmony, slow_script).await?;
    for round in 0..2 {
        let cmd = if harmony { fast_cmd_harmony(&slow, round == 0) } else { fast_cmd(&slow, prev.since.max(0.0), round == 0) };
        let out = run_shell(st, serial, harmony, &cmd).await?;
        last = compute(&parse(&format!("{slow}{out}")), &mut prev);
        if round == 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Ok(last)
}

pub async fn run(st: Arc<AppState>, serial: String, socket: WebSocket) {
    let (mut tx, mut rx) = socket.split();
    let sampler = async {
        let harmony = crate::is_harmony(&st, &serial).await;
        let slow_script = if harmony { SCRIPT_SLOW_HARMONY } else { SCRIPT_SLOW };
        let mut prev = Prev::default();
        let mut fails = 0;
        // 慢速部分（前台应用、电量、温度、图层列表）每 3 次采样刷新一次，其余沿用
        let mut slow = String::new();
        for round in 0u64.. {
            let started = Instant::now();
            if round % 3 == 0 {
                if let Ok(out) = run_shell(&st, &serial, harmony, slow_script).await {
                    slow = out;
                }
            }
            // PSS 较慢（约 0.3 秒），每 5 次读一次，其余时间沿用上次结果
            let pss = round % 5 == 0;
            let cmd = if harmony { fast_cmd_harmony(&slow, pss) } else { fast_cmd(&slow, prev.since.max(0.0), pss) };
            match run_shell(&st, &serial, harmony, &cmd).await {
                Ok(out) => {
                    fails = 0;
                    let v = compute(&parse(&format!("{slow}{out}")), &mut prev);
                    if tx.send(Message::Text(v.to_string().into())).await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    fails += 1;
                    if fails >= 3 {
                        let msg = tr!("无法读取性能数据：{e}", "Cannot read performance data: {e}");
                        let _ = tx.send(Message::Text(json!({"type":"end","msg":msg}).to_string().into())).await;
                        return;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(1).saturating_sub(started.elapsed()).max(Duration::from_millis(300))).await;
        }
    };
    let input = async {
        while let Some(Ok(m)) = rx.next().await {
            if matches!(m, Message::Close(_)) {
                break;
            }
        }
    };
    tokio::select! {
        _ = sampler => {},
        _ = input => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUT1: &str = "P com.android.launcher\r\nN 8\ncpu  1000 0 1000 7000 1000 0 0 0 0 0\nMemTotal:        7856764 kB\nMemAvailable:    2523584 kB\n  status: 2\n  level: 64\n  temperature: 294\n\tTemperature{mValue=43.237, mType=0, mName=CPU, mStatus=0}\n\tTemperature{mValue=44.5, mType=0, mName=CPU1, mStatus=0}\n\tTemperature{mValue=29.4, mType=2, mName=BATTERY, mStatus=0}\nT 2719 119870 139722\nR 313060\nS 381814\nG 10189\nU 1000.00\nF 126 196913000000000 196913370298733\n";
    const OUT2: &str = "P com.android.launcher\nN 8\ncpu  1200 0 1200 7400 1200 0 0 0 0 0\nMemTotal:        7856764 kB\nMemAvailable:    2541660 kB\n  status: 3\n  level: 63\n  temperature: 300\nT 2719 119950 139722\nR 306860\nG 10280\nU 1002.00\nF 60 196913400000000 196914100000000\n";

    #[test]
    fn parse_and_compute() {
        let s = parse(OUT1);
        assert_eq!(s.pkg, "com.android.launcher");
        assert_eq!(s.ncpu, 8);
        assert_eq!(s.cpu, Some((10000, 8000)));
        assert_eq!(s.cpu_temp, Some(44.5));
        assert_eq!(s.batt_temp, Some(29.4));
        assert_eq!(s.charging, Some(true));
        assert_eq!(s.proc_ticks, Some((2719, 259592)));
        assert_eq!(s.pss_kb, Some(381814));
        assert_eq!(s.frames.map(|f| f.0), Some(126));

        let mut p = Prev::default();
        let v1 = compute(&s, &mut p);
        assert!(v1["fps"].is_null(), "首次采样没有帧率");
        assert_eq!(v1["app_mem"], 372);
        assert_eq!(v1["mem_total"], 7672);

        let v2 = compute(&parse(OUT2), &mut p);
        assert_eq!(v2["fps"], 30.0); // 60 帧 / 2 秒
        assert_eq!(v2["cpu"], 40.0); // 总时间 +1000，空闲 +600
        assert_eq!(v2["app_cpu"], 5.0); // 80 tick / 100 / 2s / 8 核
        assert_eq!(v2["app_mem"], 372, "PSS 沿用上次结果");
        assert_eq!(v2["charging"], false);
    }

    #[test]
    fn slow_fast_split() {
        let slow = "P com.x.y\r\n  level: 64\n\tTemperature{mValue=43.2, mType=0, mName=CPU, mStatus=0}\nL SurfaceView[com.x.y/com.x.y.Main]#0\nL layer two\n";
        assert_eq!(layers_of(slow), vec!["SurfaceView[com.x.y/com.x.y.Main]#0".to_string(), "layer two".to_string()]);
        // 慢速部分的字段照常解析，拼接后一次 parse 即可
        let s = parse(&format!("{slow}N 8\nU 1000.00\n"));
        assert_eq!(s.pkg, "com.x.y");
        assert_eq!(s.level, Some(64));
        assert_eq!(s.cpu_temp, Some(43.2));
        assert_eq!(s.ncpu, 8);
        let cmd = fast_cmd(slow, 12.0, true);
        assert!(cmd.contains("SINCE=12; PSS=1; PKG='com.x.y';"), "{cmd}");
        assert!(cmd.contains("set -- 'SurfaceView[com.x.y/com.x.y.Main]#0' 'layer two';"), "{cmd}");
        // 没有慢速结果时包名与图层为空
        let cmd = fast_cmd("", 0.0, false);
        assert!(cmd.contains("SINCE=0; PSS=0; PKG=''; set -- ;"), "{cmd}");
        assert_eq!(sh_quote("a'b"), r"'a'\''b'");
    }

    #[test]
    fn fps_saturated_and_gfx_fallback() {
        let mut p = Prev { since: 1.0, uptime: Some(10.0), gfx: Some(("a.b".into(), 100)), ..Default::default() };
        // 缓冲区满（127 帧）：按时间跨度计算，126 个间隔 / 1.05 秒 = 120
        let s = Sample { pkg: "a.b".into(), uptime: Some(12.0), frames: Some((127, 0.0, 1.05e9)), ..Default::default() };
        assert_eq!(compute(&s, &mut p)["fps"], 120.0);
        // 没有 SurfaceFlinger 数据时用 gfxinfo 帧数差
        let mut p = Prev { since: 1.0, uptime: Some(10.0), gfx: Some(("a.b".into(), 100)), ..Default::default() };
        let s = Sample { pkg: "a.b".into(), uptime: Some(12.0), gfx_frames: Some(160), ..Default::default() };
        assert_eq!(compute(&s, &mut p)["fps"], 30.0);
    }

    #[test]
    fn harmony_perf_parse() {
        let slow = "@@AA\n  bundle name [com.example.hmos]\n  state #FOREGROUND\n@@END\n  capacity: 82\n  temperature: 315\n  chargingStatus: 1\nZ soc_thermal 46200\nZ battery 31500\n";
        let fast = "N 8\ncpu  1000 0 1000 7000 1000 0 0 0 0 0\nMemTotal: 12000000 kB\nMemAvailable: 4000000 kB\nU 500.00\nT 1234 500 300\nR 204800\nS 256000\n";
        let s = parse(&format!("{slow}{fast}"));
        assert_eq!(s.pkg, "com.example.hmos");
        assert_eq!(s.level, Some(82));
        assert_eq!(s.batt_temp, Some(31.5));
        assert_eq!(s.charging, Some(true));
        assert_eq!(s.cpu_temp, Some(46.2));
        assert_eq!(s.pss_kb, Some(256000));
        assert_eq!(harmony_pkg_of(slow), "com.example.hmos");
    }
}
