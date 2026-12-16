//! 应用管理：列出已安装应用，启动、强制停止、清除数据、卸载。
//!
//! 安卓：应用名称由 scrcpy-server 的 list_apps 在设备上读取（adb 本身拿不到应用名称）；
//! 失败时（如很旧的系统）退回 pm list packages，只显示包名。
//! 鸿蒙：通过 hdc 调用 bm / aa 管理已安装应用。

use crate::{adb, hdc, logcat::valid_pkg, AppState};
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// 与投屏使用的 jar 分开放，避免和正在启动的投屏互相覆盖、删除
const APPS_JAR: &str = "/data/local/tmp/droidbridge-apps.jar";

#[derive(Deserialize)]
pub struct ListReq {
    pub serial: String,
}

#[derive(Deserialize)]
pub struct ActionReq {
    pub serial: String,
    pub pkg: String,
    /// launch / stop / clear / uninstall
    pub action: String,
}

#[derive(Debug, PartialEq)]
struct App {
    pkg: String,
    name: String,
    system: bool,
}

/// 解析 list_apps 的输出：" * 设置      com.android.settings"（* 系统应用，- 用户应用）
fn parse_list_apps(out: &str) -> Vec<App> {
    out.lines()
        .filter_map(|l| {
            let l = l.trim_end_matches('\r');
            let (system, rest) = if let Some(r) = l.strip_prefix(" * ") {
                (true, r)
            } else {
                (false, l.strip_prefix(" - ")?)
            };
            let rest = rest.trim_end();
            let (name, pkg) = rest.rsplit_once(char::is_whitespace)?;
            valid_pkg(pkg).then(|| App { pkg: pkg.to_string(), name: name.trim().to_string(), system })
        })
        .collect()
}

fn parse_pm(out: &str) -> Vec<String> {
    out.lines().filter_map(|l| l.trim().strip_prefix("package:")).filter(|p| valid_pkg(p)).map(String::from).collect()
}

/// 正在运行的进程名（取每行最后一列，兼容只支持旧版 ps 的系统）
fn parse_ps(out: &str) -> HashSet<String> {
    out.lines().filter_map(|l| l.split_whitespace().last()).map(|n| n.split(':').next().unwrap_or(n).to_string()).collect()
}

/// 从 `dumpsys package packages` 的输出里取出每个包的版本名（versionName）
fn parse_versions(out: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut pkg = None;
    for line in out.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("Package [") {
            pkg = rest.split(']').next().filter(|p| valid_pkg(p)).map(str::to_string);
        } else if let Some(v) = l.strip_prefix("versionName=") {
            if let Some(p) = &pkg {
                map.insert(p.clone(), v.trim().to_string());
            }
        }
    }
    map
}

/// 各包的版本名：一次 dumpsys 读出全部；读不到（旧系统、被厂商删减）时为空表
async fn versions(adb_path: &std::path::Path, s: &str) -> HashMap<String, String> {
    adb::run_timeout(adb_path, &["-s", s, "shell", "dumpsys package packages"], Duration::from_secs(30)).await.map(|o| parse_versions(&o)).unwrap_or_default()
}

pub async fn list(st: &AppState, r: ListReq) -> Result<serde_json::Value, String> {
    if crate::ios::matches(&r.serial) {
        return crate::ios::apps::list(st, &r.serial).await;
    }
    if crate::is_harmony(st, &r.serial).await {
        return list_harmony(&r.serial).await;
    }
    let adb_path = &st.cfg.adb;
    let s = r.serial.as_str();
    let jar = st.cfg.server_jar.to_string_lossy().into_owned();
    let mut apps = Vec::new();
    if adb::run_timeout(adb_path, &["-s", s, "push", &jar, APPS_JAR], Duration::from_secs(30)).await.is_ok() {
        let cmd = format!(
            "CLASSPATH={APPS_JAR} app_process / com.genymobile.scrcpy.Server {} list_apps=true log_level=info; rm -f {APPS_JAR}",
            crate::scrcpy_version()
        );
        if let Ok(out) = adb::run_timeout(adb_path, &["-s", s, "shell", &cmd], Duration::from_secs(60)).await {
            apps = parse_list_apps(&out);
        }
    }
    let named = !apps.is_empty();
    if !named {
        let user: HashSet<String> = parse_pm(&adb::run(adb_path, &["-s", s, "shell", "pm list packages -3"]).await?).into_iter().collect();
        let all = parse_pm(&adb::run(adb_path, &["-s", s, "shell", "pm list packages"]).await?);
        apps = all.into_iter().map(|p| App { system: !user.contains(&p), name: String::new(), pkg: p }).collect();
    }
    let running = adb::run(adb_path, &["-s", s, "shell", "ps -A -o NAME 2>/dev/null || ps"]).await.map(|o| parse_ps(&o)).unwrap_or_default();
    let versions = versions(adb_path, s).await;
    let list: Vec<_> = apps
        .iter()
        .map(|a| {
            let mut v = json!({"pkg": a.pkg, "name": a.name, "system": a.system, "running": running.contains(&a.pkg)});
            if let Some(ver) = versions.get(&a.pkg) {
                v["version"] = json!(ver);
            }
            v
        })
        .collect();
    Ok(json!({"apps": list, "named": named}))
}

/// 错误输出只取第一行有内容的部分（去掉 Java 堆栈）
fn first_line(s: &str) -> String {
    let l = s.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("Exception occurred")).unwrap_or("");
    l.chars().take(200).collect()
}

pub async fn action(st: &AppState, r: ActionReq) -> Result<serde_json::Value, String> {
    let (s, pkg) = (r.serial.as_str(), r.pkg.trim());
    if crate::ios::matches(s) {
        return crate::ios::apps::action(st, s, pkg, &r.action).await;
    }
    if !valid_pkg(pkg) || pkg.contains(':') {
        return Err(tr!("包名格式不正确", "Invalid package name"));
    }
    if crate::is_harmony(st, s).await {
        return action_harmony(st, s, pkg, &r.action).await;
    }
    let adb_path = &st.cfg.adb;
    // 包名已校验只含 [A-Za-z0-9._]，可以安全拼进设备端 shell
    let sh = |cmd: String| async move { adb::run_timeout(adb_path, &["-s", s, "shell", &cmd], Duration::from_secs(30)).await };
    let ok = |out: &str| out.contains("Success");
    let msg = match r.action.as_str() {
        "launch" => {
            let comp = sh(format!("cmd package resolve-activity --brief -c android.intent.category.LAUNCHER {pkg} 2>/dev/null | tail -1"))
                .await
                .unwrap_or_default();
            let comp = comp.trim();
            let started = if comp.starts_with(pkg) && comp.contains('/') {
                sh(format!("am start -n {comp}")).await.map(|o| !o.contains("Error")).unwrap_or(false)
            } else {
                // 旧系统没有 resolve-activity：用 monkey 启动
                sh(format!("monkey -p {pkg} -c android.intent.category.LAUNCHER 1 2>&1"))
                    .await
                    .map(|o| o.contains("Events injected"))
                    .unwrap_or(false)
            };
            if !started {
                return Err(tr!("{pkg} 没有可以启动的界面", "{pkg} has no launchable activity"));
            }
            tr!("已启动", "Launched")
        }
        "stop" => {
            sh(format!("am force-stop {pkg}")).await?;
            tr!("已强制停止", "Force stopped")
        }
        "clear" => {
            let out = sh(format!("pm clear {pkg} 2>&1")).await.unwrap_or_else(|e| e);
            if !ok(&out) {
                return Err(if out.contains("SecurityException") || out.contains("CLEAR_APP_USER_DATA") {
                    tr!(
                        "系统不允许通过 adb 清除数据。OPPO / 一加 / realme：在开发者选项中打开“禁止权限监控”；小米：打开“USB 调试（安全设置）”",
                        "The system does not allow clearing data over adb. OPPO / OnePlus / realme: turn on “Disable permission monitoring” in Developer options; Xiaomi: turn on “USB debugging (Security settings)”"
                    )
                } else {
                    let o = first_line(&out);
                    tr!("清除数据失败：{o}", "Failed to clear data: {o}")
                });
            }
            tr!("已清除数据", "Data cleared")
        }
        "uninstall" => {
            let out = adb::run_timeout(adb_path, &["-s", s, "uninstall", pkg], Duration::from_secs(60)).await.unwrap_or_else(|e| e);
            if !ok(&out) {
                let o = first_line(&out);
                return Err(if o.contains("DELETE_FAILED_INTERNAL_ERROR") || o.contains("Unknown package") {
                    tr!("无法卸载：应用不存在或是系统应用（{o}）", "Cannot uninstall: the app is not installed or is a system app ({o})")
                } else {
                    tr!("卸载失败：{o}", "Uninstall failed: {o}")
                });
            }
            crate::plugins::on_uninstalled(st, s, pkg);
            tr!("已卸载", "Uninstalled")
        }
        _ => return Err(tr!("未知操作", "Unknown action")),
    };
    Ok(json!({"ok": true, "msg": msg}))
}

// ---------------------------------------------------------------- 鸿蒙应用管理

/// 解析 `bm dump -a` 的输出，返回所有合法包名
fn parse_bm_list(out: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    for line in out.lines() {
        let t = line.trim();
        if t.is_empty() || t.ends_with(':') || t.starts_with("ID:") || t.starts_with('[') {
            continue;
        }
        if valid_pkg(t) && seen.insert(t.to_string()) {
            list.push(t.to_string());
        }
    }
    list
}

/// 解析批量查询脚本输出的 `包名|系统标志|版本号`
fn parse_bm_summary(out: &str) -> Vec<(String, bool, String)> {
    let mut seen = HashSet::new();
    let mut list = Vec::new();
    for line in out.lines() {
        let mut parts = line.trim().splitn(3, '|');
        let Some(pkg) = parts.next().map(str::trim).filter(|p| valid_pkg(p)) else { continue };
        let Some(sys) = parts.next().map(str::trim) else { continue };
        let ver = parts.next().map(str::trim).unwrap_or("");
        if seen.insert(pkg.to_string()) {
            list.push((pkg.to_string(), sys == "1" || sys.eq_ignore_ascii_case("true"), ver.to_string()));
        }
    }
    list
}

/// 从 `bm dump -n <pkg>` 的 JSON 输出中提取可启动的主 Ability 名称
pub(crate) fn parse_bm_main_ability(out: &str) -> Option<String> {
    let start = out.find('{')?;
    let v: serde_json::Value = serde_json::from_str(&out[start..]).ok()?;
    let pick = |s: &str| {
        let s = s.trim();
        (!s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "._$".contains(c))).then(|| s.to_string())
    };
    if let Some(mods) = v.get("hapModuleInfos").and_then(|x| x.as_array()) {
        for m in mods {
            for key in ["mainElementName", "mainAbility"] {
                if let Some(a) = m.get(key).and_then(|x| x.as_str()).and_then(pick) {
                    return Some(a);
                }
            }
            if let Some(abis) = m.get("abilityInfos").and_then(|x| x.as_array()) {
                for a in abis {
                    if let Some(name) = a.get("name").and_then(|x| x.as_str()).and_then(pick) {
                        return Some(name);
                    }
                }
            }
        }
    }
    if let Some(abis) = v.get("abilityInfos").and_then(|x| x.as_array()) {
        for a in abis {
            if let Some(name) = a.get("name").and_then(|x| x.as_str()).and_then(pick) {
                return Some(name);
            }
        }
    }
    None
}

/// 没有 `bm dump -n` 详情时，按包名前缀粗略判断是否为系统应用
fn guess_harmony_system(pkg: &str) -> bool {
    pkg.starts_with("com.ohos.") || pkg.starts_with("ohos.") || pkg.starts_with("com.huawei.hmos.") || pkg.starts_with("com.huawei.ohos.")
}

fn harmony_cmd_ok(out: &str) -> bool {
    let low = out.to_ascii_lowercase();
    !low.contains("error:") && !low.contains("failed") && !low.contains("[fail]")
}

async fn list_harmony(serial: &str) -> Result<serde_json::Value, String> {
    let hdc_path = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
    // 一次性在设备端批量采集每个包的 isSystemApp 与 versionName；超时或为空时退回 `bm dump -a`
    let batch_cmd = r#"for b in $(bm dump -a 2>/dev/null | grep -E '^[[:space:]]*[A-Za-z][A-Za-z0-9_.]*$'); do
  out=$(bm dump -n "$b" 2>/dev/null)
  sys=$(printf '%s\n' "$out" | grep -m1 '"isSystemApp"' | grep -c 'true')
  ver=$(printf '%s\n' "$out" | sed -nE 's/.*"versionName"[[:space:]]*:[[:space:]]*"([^"]*)".*/\1/p' | head -1)
  echo "$b|$sys|$ver"
done"#;
    let summary = hdc::shell(&hdc_path, serial, batch_cmd, Duration::from_secs(45))
        .await
        .map(|o| parse_bm_summary(&o))
        .unwrap_or_default();
    let entries: Vec<(String, bool, String)> = if !summary.is_empty() {
        summary
    } else {
        let raw = hdc::shell(&hdc_path, serial, "bm dump -a", Duration::from_secs(20)).await?;
        parse_bm_list(&raw).into_iter().map(|p| { let sys = guess_harmony_system(&p); (p, sys, String::new()) }).collect()
    };
    let running = hdc::shell(&hdc_path, serial, "ps -ef", Duration::from_secs(15))
        .await
        .map(|o| parse_ps(&o))
        .unwrap_or_default();
    let list: Vec<_> = entries
        .into_iter()
        .map(|(pkg, system, ver)| {
            let mut v = json!({"pkg": pkg, "name": "", "system": system, "running": running.contains(&pkg)});
            if !ver.is_empty() {
                v["version"] = json!(ver);
            }
            v
        })
        .collect();
    Ok(json!({"apps": list, "named": false}))
}

async fn action_harmony(st: &AppState, serial: &str, pkg: &str, action: &str) -> Result<serde_json::Value, String> {
    let hdc_path = hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))?;
    let msg = match action {
        "launch" => {
            let dump = hdc::shell(&hdc_path, serial, &format!("bm dump -n {pkg}"), Duration::from_secs(15)).await.unwrap_or_default();
            let mut candidates: Vec<String> = Vec::new();
            if let Some(main) = parse_bm_main_ability(&dump) {
                candidates.push(main);
            }
            for fallback in ["EntryAbility", "MainAbility"] {
                if !candidates.iter().any(|c| c == fallback) {
                    candidates.push(fallback.to_string());
                }
            }
            let mut started = false;
            for ability in candidates {
                if let Ok(out) = hdc::shell(&hdc_path, serial, &format!("aa start -b {pkg} -a {ability}"), Duration::from_secs(15)).await {
                    if harmony_cmd_ok(&out) {
                        started = true;
                        break;
                    }
                }
            }
            if !started {
                return Err(tr!("{pkg} 没有可以启动的界面", "{pkg} has no launchable activity"));
            }
            tr!("已启动", "Launched")
        }
        "stop" => {
            let out = hdc::shell(&hdc_path, serial, &format!("aa force-stop {pkg}"), Duration::from_secs(15)).await?;
            if !harmony_cmd_ok(&out) {
                let o = first_line(&out);
                return Err(tr!("强制停止失败：{o}", "Force stop failed: {o}"));
            }
            tr!("已强制停止", "Force stopped")
        }
        "clear" => {
            let out = hdc::shell(&hdc_path, serial, &format!("bm clean -n {pkg} -d; bm clean -n {pkg} -c"), Duration::from_secs(20)).await?;
            if !harmony_cmd_ok(&out) && !out.to_ascii_lowercase().contains("successfully") {
                let o = first_line(&out);
                return Err(tr!("清除数据失败：{o}", "Failed to clear data: {o}"));
            }
            tr!("已清除数据", "Data cleared")
        }
        "uninstall" => {
            let out = hdc::run_timeout(&hdc_path, &["-t", serial, "uninstall", pkg], Duration::from_secs(60)).await.unwrap_or_else(|e| e);
            if !harmony_cmd_ok(&out) {
                let o = first_line(&out);
                return Err(tr!("卸载失败：{o}", "Uninstall failed: {o}"));
            }
            crate::plugins::on_uninstalled(st, serial, pkg);
            tr!("已卸载", "Uninstalled")
        }
        _ => return Err(tr!("未知操作", "Unknown action")),
    };
    Ok(json!({"ok": true, "msg": msg}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse() {
        let out = "[server] INFO: Device: [Google] Google Pixel 7 (Android 14)\r\n[server] INFO: List of apps:\r\n * 设置                             com.android.settings\r\n - Notes                          com.example.notes\r\n - My App Pro                     net.x.y_z\r\n - bad                            rm;-rf\r\n";
        let a = parse_list_apps(out);
        assert_eq!(a.len(), 3);
        assert_eq!(a[0], App { pkg: "com.android.settings".into(), name: "设置".into(), system: true });
        assert_eq!(a[2].name, "My App Pro");
        assert!(!a[1].system);
        assert_eq!(parse_pm("package:com.a.b\r\npackage:x.y\n"), vec!["com.a.b", "x.y"]);
        let ps = parse_ps("NAME\ninit\ncom.a.b\ncom.a.b:remote\n");
        assert!(ps.contains("com.a.b") && ps.contains("init"));
    }

    #[test]
    fn versions_from_dumpsys() {
        let out = "Activity Resolver Table:\n  Non-Data Actions:\nPackages:\n  Package [com.android.settings] (abc123):\n    userId=1000\n    pkg=Package{com.android.settings}\n    codePath=/system/priv-app\n    versionName=14\n    versionCode=34\n    Package [com.example.game] (def):\n    codePath=/data/app\n    versionName=2.4.1\n    versionCode=241\n  Package [com.bad;pkg] (x):\n    versionName=1\n  Hidden system packages:\n  Package [com.android.se] (y):\n    versionName=13\n";
        let v = parse_versions(out);
        assert_eq!(v.get("com.android.settings").map(String::as_str), Some("14"));
        assert_eq!(v.get("com.example.game").map(String::as_str), Some("2.4.1"));
        assert_eq!(v.get("com.android.se").map(String::as_str), Some("13"), "隐藏的系统包也要认");
        assert!(!v.contains_key("com.bad;pkg"), "包名不合法的不收");
        assert!(!v.contains_key("versionName"));
    }

    #[test]
    fn harmony_bm_parsing() {
        let list_out = "ID: 100:\n\tcom.huawei.hmos.settings\n\tcom.example.demo\n\tcom.example.demo\n\tbad;pkg\n";
        assert_eq!(parse_bm_list(list_out), vec!["com.huawei.hmos.settings", "com.example.demo"]);

        let sum_out = "com.huawei.hmos.settings|1|5.0.1\ncom.example.demo|0|1.2.3\nbad;pkg|0|1.0\n";
        assert_eq!(
            parse_bm_summary(sum_out),
            vec![
                ("com.huawei.hmos.settings".into(), true, "5.0.1".into()),
                ("com.example.demo".into(), false, "1.2.3".into()),
            ]
        );

        let dump = r#"com.example.demo:
{
  "name": "com.example.demo",
  "hapModuleInfos": [
    {
      "mainElementName": "EntryAbility",
      "abilityInfos": [{"name": "FallbackAbility"}]
    }
  ]
}"#;
        assert_eq!(parse_bm_main_ability(dump).as_deref(), Some("EntryAbility"));

        let dump2 = r#"com.example.demo:
{"abilityInfos": [{"name": "MainAbility"}]}"#;
        assert_eq!(parse_bm_main_ability(dump2).as_deref(), Some("MainAbility"));
    }
}
