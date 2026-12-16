//! iOS 应用管理：列出已安装应用、启动、强制停止、卸载、安装 IPA。
//!
//! 优先通过 CoreDevice `AppServiceClient` 获取应用列表与运行状态（支持启动、强制停止、卸载）；
//! 当 CoreDevice 通道不可用（如尚未挂载 DDI）时，自动回退到 lockdown 的 `InstallationProxyClient`。

use crate::AppState;
use idevice::{
    IdeviceService, ReadWrite,
    afc::{AfcClient, opcode::AfcFopenMode},
    core_device::{AppListEntry, AppServiceClient, ProcessToken},
    installation_proxy::InstallationProxyClient,
    provider::UsbmuxdProvider,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::time::timeout;

type AppSvc = AppServiceClient<Box<dyn ReadWrite>>;

const CHUNK_SIZE: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct IosApp {
    pkg: String,
    name: String,
    system: bool,
    running: bool,
    version: Option<String>,
}

/// 校验 iOS Bundle Identifier：非空、<= 255 字节，仅含 `[A-Za-z0-9._-]`，不含 `..` 且不以 `.` 开头或结尾。
pub(super) fn valid_bundle_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 255
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// 规范化 iOS 路径：去掉 `file://` 前缀、解码 `%XX`、统一 `/private/var/` 为 `/var/`、去掉末尾 `/`。
fn normalize_ios_path(path: &str) -> String {
    let p = path.trim();
    let p = p.strip_prefix("file://").unwrap_or(p);
    let decoded = percent_decode(p);
    let canon = decoded
        .strip_prefix("/private/var/")
        .map(|rest| format!("/var/{rest}"))
        .unwrap_or(decoded);
    canon.trim_end_matches('/').to_string()
}

/// 判断进程可执行路径是否属于指定应用 bundle 的主进程（排除 PlugIns / Extensions / Watch 子扩展）。
fn process_matches_app(app_path: &str, exec_relative: &str) -> bool {
    let app = normalize_ios_path(app_path);
    if app.is_empty() {
        return false;
    }
    let exec = normalize_ios_path(exec_relative);
    if exec == app {
        return true;
    }
    let Some(rest) = exec.strip_prefix(&app) else {
        return false;
    };
    if !rest.starts_with('/') {
        return false;
    }
    !rest.contains("/PlugIns/") && !rest.contains("/Extensions/") && !rest.contains("/Watch/")
}

/// 在进程列表中查找与指定应用 bundle 路径匹配的全部运行中 PID（去重保序）。
fn matching_pids(app_path: &str, processes: &[ProcessToken]) -> Vec<u32> {
    let mut seen = HashSet::new();
    let mut pids = Vec::new();
    for proc in processes {
        let Some(url) = proc.executable_url.as_ref() else {
            continue;
        };
        if process_matches_app(app_path, &url.relative) && seen.insert(proc.pid) {
            pids.push(proc.pid);
        }
    }
    pids
}

fn sort_apps(apps: &mut [IosApp]) {
    apps.sort_by(|a, b| {
        a.system
            .cmp(&b.system)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.pkg.cmp(&b.pkg))
    });
}

fn apps_to_json(apps: Vec<IosApp>) -> Value {
    let list: Vec<Value> = apps
        .into_iter()
        .map(|a| {
            let mut v = json!({
                "pkg": a.pkg,
                "name": a.name,
                "system": a.system,
                "running": a.running,
            });
            if let Some(ver) = a.version.filter(|s| !s.is_empty()) {
                v["version"] = json!(ver);
            }
            v
        })
        .collect();
    json!({"apps": list, "named": true})
}

fn apps_from_core_device(entries: Vec<AppListEntry>, processes: &[ProcessToken]) -> Vec<IosApp> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if !valid_bundle_id(&entry.bundle_identifier) || !seen.insert(entry.bundle_identifier.clone())
        {
            continue;
        }
        let name = if entry.name.trim().is_empty() {
            entry.bundle_identifier.clone()
        } else {
            entry.name.trim().to_string()
        };
        let system = entry.is_first_party || entry.is_internal;
        let running = !matching_pids(&entry.path, processes).is_empty();
        let version = entry
            .version
            .filter(|s| !s.is_empty())
            .or_else(|| entry.bundle_version.filter(|s| !s.is_empty()));
        out.push(IosApp {
            pkg: entry.bundle_identifier,
            name,
            system,
            running,
            version,
        });
    }
    sort_apps(&mut out);
    out
}

/// 解析 `InstallationProxyClient::get_apps` 返回的 plist 字典。
fn parse_install_proxy_apps(raw: &HashMap<String, plist::Value>) -> Vec<IosApp> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for (key, val) in raw {
        let Some(dict) = val.as_dictionary() else {
            continue;
        };
        let pkg = dict
            .get("CFBundleIdentifier")
            .and_then(plist::Value::as_string)
            .unwrap_or(key.as_str())
            .trim();
        if !valid_bundle_id(pkg) || !seen.insert(pkg.to_string()) {
            continue;
        }
        let name = dict
            .get("CFBundleDisplayName")
            .and_then(plist::Value::as_string)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                dict.get("CFBundleName")
                    .and_then(plist::Value::as_string)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(pkg)
            .to_string();
        let system = dict
            .get("ApplicationType")
            .and_then(plist::Value::as_string)
            .is_some_and(|t| t.eq_ignore_ascii_case("System"));
        let version = dict
            .get("CFBundleShortVersionString")
            .and_then(plist::Value::as_string)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                dict.get("CFBundleVersion")
                    .and_then(plist::Value::as_string)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(String::from);
        out.push(IosApp {
            pkg: pkg.to_string(),
            name,
            system,
            running: false,
            version,
        });
    }
    sort_apps(&mut out);
    out
}

async fn open_app_service(provider: &UsbmuxdProvider) -> Result<AppSvc, String> {
    let core = timeout(Duration::from_secs(12), super::core::Core::open(provider))
        .await
        .map_err(|_| crate::tr!("连接 CoreDevice 超时", "Timed out connecting to CoreDevice"))??;
    core.service::<AppSvc>().await
}

/// 列出指定 bundle ID 在设备上的运行中 PID（供日志过滤复用）。
pub(super) async fn pids_for_bundle(st: &AppState, serial: &str, bundle_id: &str) -> Vec<u32> {
    if !valid_bundle_id(bundle_id) {
        return Vec::new();
    }
    let Ok(provider) = super::provider_for(st, serial).await else {
        return Vec::new();
    };
    let Ok(mut svc) = open_app_service(&provider).await else {
        return Vec::new();
    };
    let Ok(Ok(entries)) = timeout(
        Duration::from_secs(10),
        svc.list_apps(false, true, false, false, true),
    )
    .await
    else {
        return Vec::new();
    };
    let Some(app) = entries
        .into_iter()
        .find(|e| e.bundle_identifier == bundle_id)
    else {
        return Vec::new();
    };
    let Ok(Ok(procs)) = timeout(Duration::from_secs(8), svc.list_processes()).await else {
        return Vec::new();
    };
    matching_pids(&app.path, &procs)
}

/// 当尚未从 syslog 捕捉到前台切换时，回退查一个正在运行的用户应用 bundle ID。
pub(super) async fn running_user_bundle(st: &AppState, serial: &str) -> Option<String> {
    let provider = super::provider_for(st, serial).await.ok()?;
    let mut svc = open_app_service(&provider).await.ok()?;
    let entries = timeout(
        Duration::from_secs(10),
        svc.list_apps(false, true, false, false, false),
    )
    .await
    .ok()?
    .ok()?;
    let procs = timeout(Duration::from_secs(8), svc.list_processes())
        .await
        .ok()?
        .ok()?;
    for entry in entries {
        if entry.is_hidden || entry.is_internal || !valid_bundle_id(&entry.bundle_identifier) {
            continue;
        }
        if !matching_pids(&entry.path, &procs).is_empty() {
            return Some(entry.bundle_identifier);
        }
    }
    None
}

/// 列出已安装应用。优先使用 CoreDevice（含运行状态），失败时回退到 `InstallationProxy`。
pub(crate) async fn list(st: &AppState, serial: &str) -> Result<Value, String> {
    let provider = super::provider_for(st, serial).await?;
    if let Ok(mut svc) = open_app_service(&provider).await {
        let listed = timeout(
            Duration::from_secs(20),
            svc.list_apps(false, true, false, false, true),
        )
        .await;
        if let Ok(Ok(entries)) = listed {
            let procs = timeout(Duration::from_secs(10), svc.list_processes())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
            let apps = apps_from_core_device(entries, &procs);
            return Ok(apps_to_json(apps));
        }
    }

    let mut proxy = timeout(
        Duration::from_secs(15),
        InstallationProxyClient::connect(&provider),
    )
    .await
    .map_err(|_| crate::tr!("连接应用服务超时", "Timed out connecting to installation proxy"))?
    .map_err(|e| crate::tr!("连接应用服务失败：{e}", "Failed to connect to installation proxy: {e}"))?;
    let raw = timeout(Duration::from_secs(25), proxy.get_apps(None, None))
        .await
        .map_err(|_| crate::tr!("读取应用列表超时", "Timed out reading app list"))?
        .map_err(|e| crate::tr!("读取应用列表失败：{e}", "Failed to read app list: {e}"))?;
    let apps = parse_install_proxy_apps(&raw);
    Ok(apps_to_json(apps))
}

/// 对 iOS 应用执行操作：`launch` / `stop` / `uninstall` / `clear`。
pub(crate) async fn action(
    st: &AppState,
    serial: &str,
    pkg: &str,
    action: &str,
) -> Result<Value, String> {
    let pkg = pkg.trim();
    if !valid_bundle_id(pkg) {
        return Err(crate::tr!("包名格式不正确", "Invalid bundle identifier"));
    }
    if action == "clear" {
        return Err(crate::tr!(
            "iOS 不支持直接清除应用数据",
            "iOS does not support clearing app data directly"
        ));
    }
    if !matches!(action, "launch" | "stop" | "uninstall") {
        return Err(crate::tr!("未知操作", "Unknown action"));
    }

    let provider = super::provider_for(st, serial).await?;
    let msg = match action {
        "launch" => {
            let mut svc = open_app_service(&provider)
                .await
                .map_err(super::core::setup_error)?;
            timeout(
                Duration::from_secs(20),
                svc.launch_application(pkg, &[], false, false, None, None, None),
            )
            .await
            .map_err(|_| crate::tr!("启动应用超时", "Timed out launching app"))?
            .map_err(|e| crate::tr!("启动失败：{e}", "Launch failed: {e}"))?;
            crate::tr!("已启动", "Launched")
        }
        "stop" => {
            let mut svc = open_app_service(&provider)
                .await
                .map_err(super::core::setup_error)?;
            let apps = timeout(
                Duration::from_secs(20),
                svc.list_apps(false, true, false, false, true),
            )
            .await
            .map_err(|_| crate::tr!("查询应用超时", "Timed out listing apps"))?
            .map_err(|e| crate::tr!("查询应用失败：{e}", "Failed to list apps: {e}"))?;
            let Some(app) = apps.iter().find(|a| a.bundle_identifier == pkg) else {
                return Err(crate::tr!("未找到应用：{pkg}", "App not found: {pkg}"));
            };
            let procs = timeout(Duration::from_secs(10), svc.list_processes())
                .await
                .map_err(|_| crate::tr!("查询进程超时", "Timed out listing processes"))?
                .map_err(|e| crate::tr!("查询进程失败：{e}", "Failed to list processes: {e}"))?;
            let pids = matching_pids(&app.path, &procs);
            if pids.is_empty() {
                crate::tr!("应用未在运行", "App is not running")
            } else {
                let mut stopped = 0usize;
                let mut last_err = None;
                for pid in pids {
                    match timeout(Duration::from_secs(10), svc.send_signal(pid, 9)).await {
                        Ok(Ok(_)) => stopped += 1,
                        Ok(Err(e)) => last_err = Some(e.to_string()),
                        Err(_) => last_err = Some(crate::tr!("停止进程超时", "Timed out stopping process")),
                    }
                }
                if stopped == 0 {
                    let e = last_err.unwrap_or_default();
                    return Err(crate::tr!("强制停止失败：{e}", "Force stop failed: {e}"));
                }
                crate::tr!("已强制停止", "Force stopped")
            }
        }
        "uninstall" => {
            let mut uninstalled = false;
            if let Ok(mut svc) = open_app_service(&provider).await
                && let Ok(Ok(())) = timeout(Duration::from_secs(60), svc.uninstall_app(pkg)).await
            {
                uninstalled = true;
            }
            if !uninstalled {
                let mut proxy = timeout(
                    Duration::from_secs(15),
                    InstallationProxyClient::connect(&provider),
                )
                .await
                .map_err(|_| crate::tr!("连接卸载服务超时", "Timed out connecting to installation proxy"))?
                .map_err(|e| crate::tr!("连接卸载服务失败：{e}", "Failed to connect to installation proxy: {e}"))?;
                timeout(Duration::from_secs(90), proxy.uninstall(pkg, None))
                    .await
                    .map_err(|_| crate::tr!("卸载超时", "Uninstall timed out"))?
                    .map_err(|e| crate::tr!("卸载失败：{e}", "Uninstall failed: {e}"))?;
            }
            crate::plugins::on_uninstalled(st, serial, pkg);
            crate::tr!("已卸载", "Uninstalled")
        }
        _ => unreachable!(),
    };
    Ok(json!({"ok": true, "msg": msg}))
}

/// 将本机 `.ipa` 流式推送到 AFC `PublicStaging/<uuid>.ipa` 并通过 `InstallationProxy` 安装，结束后始终清理暂存文件。
pub(crate) async fn install_ipa(
    st: &AppState,
    serial: &str,
    local_path: &Path,
) -> Result<String, String> {
    let mut local_file = tokio::fs::File::open(local_path)
        .await
        .map_err(|e| crate::tr!("无法打开本地安装包：{e}", "Cannot open local package: {e}"))?;
    let provider = super::provider_for(st, serial).await?;

    let mut afc = timeout(Duration::from_secs(15), AfcClient::connect(&provider))
        .await
        .map_err(|_| crate::tr!("连接 AFC 超时", "Timed out connecting to AFC"))?
        .map_err(|e| crate::tr!("连接 AFC 失败：{e}", "Failed to connect to AFC: {e}"))?;

    // 确保 PublicStaging 存在（已存在时忽略错误）
    let _ = afc.mk_dir("PublicStaging").await;
    let staging_path = format!("PublicStaging/{}.ipa", uuid::Uuid::new_v4());

    let mut remote = afc
        .open(&staging_path, AfcFopenMode::WrOnly)
        .await
        .map_err(|e| crate::tr!("创建设备暂存文件失败：{e}", "Failed to create staging file on device: {e}"))?;

    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut copy_err: Option<String> = None;
    loop {
        match local_file.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if let Err(e) = remote.write_entire(&buf[..n]).await {
                    copy_err = Some(crate::tr!("上传安装包失败：{e}", "Failed to upload IPA: {e}"));
                    break;
                }
            }
            Err(e) => {
                copy_err = Some(crate::tr!("读取本地安装包失败：{e}", "Failed to read local IPA: {e}"));
                break;
            }
        }
    }
    let close_res = remote.close().await;
    if let Some(e) = copy_err {
        let _ = afc.remove(&staging_path).await;
        return Err(e);
    }
    if let Err(e) = close_res {
        let _ = afc.remove(&staging_path).await;
        return Err(crate::tr!("上传安装包失败：{e}", "Failed to upload IPA: {e}"));
    }

    let install_res: Result<(), String> = async {
        let mut proxy = timeout(
            Duration::from_secs(15),
            InstallationProxyClient::connect(&provider),
        )
        .await
        .map_err(|_| crate::tr!("连接安装服务超时", "Timed out connecting to installation proxy"))?
        .map_err(|e| crate::tr!("连接安装服务失败：{e}", "Failed to connect to installation proxy: {e}"))?;
        timeout(Duration::from_secs(600), proxy.install(&staging_path, None))
            .await
            .map_err(|_| crate::tr!("安装超时", "Installation timed out"))?
            .map_err(|e| crate::tr!("安装失败：{e}", "Install failed: {e}"))
    }
    .await;

    // 无论安装成功或失败都清理暂存文件（若原 AFC 连接已断开则尝试重连清理）
    if afc.remove(&staging_path).await.is_err()
        && let Ok(Ok(mut cleanup_afc)) =
            timeout(Duration::from_secs(5), AfcClient::connect(&provider)).await
    {
        let _ = cleanup_afc.remove(&staging_path).await;
    }

    install_res?;
    Ok(crate::tr!("已安装", "Installed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use idevice::core_device::ExecutableUrl;

    #[test]
    fn bundle_id_validation() {
        let max_len = "a".repeat(255);
        let too_long = "a".repeat(256);
        for good in [
            "com.apple.Preferences",
            "com.example.my-app_1",
            "org.demo.App2",
            "SimpleApp",
            max_len.as_str(),
        ] {
            assert!(valid_bundle_id(good), "should accept {good}");
        }
        for bad in [
            "",
            ".",
            "..",
            ".com.example",
            "com.example.",
            "com..example",
            "com.example/bad",
            "com.example\\bad",
            "com.example bad",
            "com.example;rm",
            "com.中文.app",
            too_long.as_str(),
        ] {
            assert!(!valid_bundle_id(bad), "should reject {bad}");
        }
    }

    #[test]
    fn process_matching_handles_file_urls_private_var_and_plugins() {
        let app_path = "/private/var/containers/Bundle/Application/1111/My App.app";
        let procs = vec![
            ProcessToken {
                pid: 101,
                executable_url: Some(ExecutableUrl {
                    relative: "file:///private/var/containers/Bundle/Application/1111/My%20App.app/My%20App".into(),
                }),
            },
            ProcessToken {
                pid: 102,
                executable_url: Some(ExecutableUrl {
                    relative: "/var/containers/Bundle/Application/1111/My App.app/My App".into(),
                }),
            },
            ProcessToken {
                pid: 103,
                executable_url: Some(ExecutableUrl {
                    relative: "file:///private/var/containers/Bundle/Application/1111/My%20App.app/PlugIns/Widget.appex/Widget".into(),
                }),
            },
            ProcessToken {
                pid: 104,
                executable_url: Some(ExecutableUrl {
                    relative: "/private/var/containers/Bundle/Application/1111/My App.app2/My App".into(),
                }),
            },
            ProcessToken {
                pid: 105,
                executable_url: None,
            },
        ];
        assert_eq!(matching_pids(app_path, &procs), vec![101, 102]);
        assert!(matching_pids("", &procs).is_empty());
        assert!(!process_matches_app(
            "/Applications/Mail.app",
            "file:///Applications/Mail.app/Extensions/Share.appex/Share"
        ));
        assert!(process_matches_app(
            "/Applications/Preferences.app/",
            "file:///Applications/Preferences.app/Preferences"
        ));
    }

    #[test]
    fn parse_installation_proxy_plists() {
        let mut raw = HashMap::new();

        let mut user = plist::Dictionary::new();
        user.insert("CFBundleIdentifier".into(), plist::Value::String("com.example.notes".into()));
        user.insert("CFBundleDisplayName".into(), plist::Value::String("Notes Pro".into()));
        user.insert("CFBundleName".into(), plist::Value::String("Notes".into()));
        user.insert("ApplicationType".into(), plist::Value::String("User".into()));
        user.insert("CFBundleShortVersionString".into(), plist::Value::String("2.1.0".into()));
        raw.insert("com.example.notes".into(), plist::Value::Dictionary(user));

        let mut sys = plist::Dictionary::new();
        sys.insert("CFBundleIdentifier".into(), plist::Value::String("com.apple.Preferences".into()));
        sys.insert("CFBundleName".into(), plist::Value::String("Settings".into()));
        sys.insert("ApplicationType".into(), plist::Value::String("System".into()));
        sys.insert("CFBundleVersion".into(), plist::Value::String("1042".into()));
        raw.insert("com.apple.Preferences".into(), plist::Value::Dictionary(sys));

        let mut bad = plist::Dictionary::new();
        bad.insert("CFBundleIdentifier".into(), plist::Value::String("../evil".into()));
        raw.insert("../evil".into(), plist::Value::Dictionary(bad));

        // Non-dictionary entries should be skipped without panicking
        raw.insert("com.broken.entry".into(), plist::Value::String("invalid".into()));

        let parsed = parse_install_proxy_apps(&raw);
        assert_eq!(parsed.len(), 2);
        // Non-system apps sorted first
        assert_eq!(parsed[0].pkg, "com.example.notes");
        assert_eq!(parsed[0].name, "Notes Pro");
        assert!(!parsed[0].system);
        assert!(!parsed[0].running);
        assert_eq!(parsed[0].version.as_deref(), Some("2.1.0"));

        assert_eq!(parsed[1].pkg, "com.apple.Preferences");
        assert_eq!(parsed[1].name, "Settings");
        assert!(parsed[1].system);
        assert_eq!(parsed[1].version.as_deref(), Some("1042"));

        let v = apps_to_json(parsed);
        assert_eq!(v["named"], true);
        assert_eq!(v["apps"].as_array().unwrap().len(), 2);
        assert_eq!(v["apps"][0]["pkg"], "com.example.notes");
        assert_eq!(v["apps"][0]["version"], "2.1.0");
    }
}
