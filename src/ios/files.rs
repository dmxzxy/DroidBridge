//! iOS 文件管理：通过 `AFC`（媒体目录）和 `InstallationProxy` + `HouseArrest`（应用沙盒/共享文档）访问。
//!
//! 虚拟文件系统映射：
//! - `/`：固定置顶 `Media`（媒体目录，对应 AFC `/`），其后列出用户应用（目录名为 Bundle ID）。
//! - `/Media` 与 `/Media/<rel>`：通过 `AfcClient` 直接映射到媒体目录 `/` 与 `/<rel>`（含 `DCIM`、`Downloads` 等）。
//! - `/<bundle_id>` 与 `/<bundle_id>/<rel>`：优先通过 HouseArrest `VendContainer` 打开完整沙盒（开发签名应用可直接查看 `Documents`/`Library`/`tmp`），不可用时自动回退到 `VendDocuments`（开启文件共享的应用文档目录 `/Documents`）。

use super::apps::valid_bundle_id;
use crate::AppState;
use idevice::{
    IdeviceService,
    afc::{AfcClient, opcode::AfcFopenMode},
    house_arrest::HouseArrestClient,
    installation_proxy::InstallationProxyClient,
    provider::UsbmuxdProvider,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

const CHUNK_SIZE: usize = 256 * 1024;
pub(crate) const MEDIA_ROOT_NAME: &str = "Media";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IosPath {
    /// 虚拟根目录 `/`
    Root,
    /// 媒体根目录 `/Media` -> AFC `/`
    MediaRoot,
    /// 媒体目录内子路径 `/Media/<rel>` -> AFC `/<rel>`
    MediaEntry { rel: String },
    /// 应用根目录 `/<bundle_id>` -> VendContainer `/` 或 VendDocuments `/Documents`
    AppRoot { bundle_id: String },
    /// 应用内子路径 `/<bundle_id>/<rel>` -> VendContainer `/<rel>` 或 VendDocuments `/Documents/<rel>`
    AppEntry { bundle_id: String, rel: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfcScope {
    /// AFC 根即为目标根（媒体目录或 VendContainer）
    Root,
    /// VendDocuments：共享文档位于 `/Documents`
    Documents,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TargetKey {
    Media,
    App(String),
}

impl IosPath {
    pub(crate) fn norm(&self) -> String {
        match self {
            Self::Root => "/".to_string(),
            Self::MediaRoot => format!("/{MEDIA_ROOT_NAME}"),
            Self::MediaEntry { rel } => format!("/{MEDIA_ROOT_NAME}/{rel}"),
            Self::AppRoot { bundle_id } => format!("/{bundle_id}"),
            Self::AppEntry { bundle_id, rel } => format!("/{bundle_id}/{rel}"),
        }
    }

    fn afc_path(&self, scope: AfcScope) -> Option<String> {
        match (self, scope) {
            (Self::Root, _) => None,
            (Self::MediaRoot, _) => Some("/".to_string()),
            (Self::MediaEntry { rel }, _) => Some(format!("/{rel}")),
            (Self::AppRoot { .. }, AfcScope::Root) => Some("/".to_string()),
            (Self::AppRoot { .. }, AfcScope::Documents) => Some("/Documents".to_string()),
            (Self::AppEntry { rel, .. }, AfcScope::Root) => Some(format!("/{rel}")),
            (Self::AppEntry { rel, .. }, AfcScope::Documents) => {
                if rel == "Documents" || rel.starts_with("Documents/") {
                    Some(format!("/{rel}"))
                } else {
                    Some(format!("/Documents/{rel}"))
                }
            }
        }
    }

    fn target_key(&self) -> Option<TargetKey> {
        match self {
            Self::Root => None,
            Self::MediaRoot | Self::MediaEntry { .. } => Some(TargetKey::Media),
            Self::AppRoot { bundle_id } | Self::AppEntry { bundle_id, .. } => {
                Some(TargetKey::App(bundle_id.clone()))
            }
        }
    }

    fn is_entry(&self) -> bool {
        matches!(self, Self::MediaEntry { .. } | Self::AppEntry { .. })
    }
}

/// 严格校验并解析 iOS 虚拟路径，拒绝 `..`、`\`、NUL、控制字符及非法 Bundle ID。
pub(crate) fn parse_path(path: &str) -> Result<IosPath, String> {
    if path.contains('\\') || path.contains('\0') || path.chars().any(char::is_control) {
        return Err(crate::tr!(
            "路径包含不支持的字符",
            "Path contains unsupported characters"
        ));
    }
    let raw = path.trim();
    if raw.is_empty() || raw == "/" {
        return Ok(IosPath::Root);
    }
    if !raw.starts_with('/') {
        return Err(crate::tr!(
            "路径必须是以 / 开头的绝对路径",
            "Path must be absolute (start with /)"
        ));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err(crate::tr!("路径不能包含 ..", "Path cannot contain ..")),
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        return Ok(IosPath::Root);
    }
    let first = parts[0];
    if first == MEDIA_ROOT_NAME {
        return if parts.len() == 1 {
            Ok(IosPath::MediaRoot)
        } else {
            Ok(IosPath::MediaEntry {
                rel: parts[1..].join("/"),
            })
        };
    }
    if !valid_bundle_id(first) {
        return Err(crate::tr!(
            "无效的应用包名",
            "Invalid app bundle identifier"
        ));
    }
    if parts.len() == 1 {
        Ok(IosPath::AppRoot {
            bundle_id: first.to_string(),
        })
    } else {
        Ok(IosPath::AppEntry {
            bundle_id: first.to_string(),
            rel: parts[1..].join("/"),
        })
    }
}

/// 校验并规范化虚拟路径；`allow_root == false` 时拒绝 `/`、`/Media` 与 `/<bundle_id>`。
pub(crate) fn check_path(path: &str, allow_root: bool) -> Result<String, String> {
    let parsed = parse_path(path)?;
    if !allow_root && !parsed.is_entry() {
        return Err(crate::tr!(
            "不能对该目录执行此操作",
            "This operation is not allowed on this folder"
        ));
    }
    Ok(parsed.norm())
}

fn parent_of(norm: &str) -> Option<String> {
    let p = norm.trim_end_matches('/');
    if p.is_empty() {
        return None;
    }
    match p.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(i) => Some(p[..i].to_string()),
        None => None,
    }
}

fn check_upload_name(name: &str) -> Result<String, String> {
    if name.contains('\\') || name.contains('\0') || name.chars().any(char::is_control) {
        return Err(crate::tr!("名称不合法", "Invalid name"));
    }
    crate::files::check_name(name)
}

fn is_plist_true(v: &plist::Value) -> bool {
    match v {
        plist::Value::Boolean(b) => *b,
        plist::Value::Integer(i) => i.as_signed().is_some_and(|n| n != 0),
        plist::Value::String(s) => {
            s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("yes") || s == "1"
        }
        _ => false,
    }
}

/// 从 `InstallationProxyClient::get_apps(Some("User"), None)` 中提取用户应用 Bundle ID 列表。
/// 开启了 `UIFileSharingEnabled` 的应用和开发签名应用都在其中，按字母排序。
fn extract_user_apps(raw: &HashMap<String, plist::Value>) -> Vec<(String, bool)> {
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for (key, val) in raw {
        let Some(dict) = val.as_dictionary() else {
            continue;
        };
        let id = dict
            .get("CFBundleIdentifier")
            .and_then(plist::Value::as_string)
            .unwrap_or(key.as_str())
            .trim();
        if valid_bundle_id(id) && seen.insert(id.to_string()) {
            let shared = dict.get("UIFileSharingEnabled").is_some_and(is_plist_true);
            apps.push((id.to_string(), shared));
        }
    }
    apps.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
            .then_with(|| a.0.cmp(&b.0))
    });
    apps
}

/// AFC `st_mtime` 为纳秒级 Unix 时间戳，转为秒级时间戳。
fn parse_afc_mtime(raw: Option<&str>) -> u64 {
    let Some(ns) = raw.and_then(|s| s.parse::<i64>().ok()) else {
        return 0;
    };
    if ns <= 0 {
        return 0;
    }
    (ns as u64) / 1_000_000_000
}

fn validate_rename(from: &str, to: &str) -> Result<(TargetKey, IosPath, IosPath), String> {
    let p_from = parse_path(from)?;
    let p_to = parse_path(to)?;
    if !p_from.is_entry() || !p_to.is_entry() {
        return Err(crate::tr!(
            "不能重命名根目录、媒体根目录或应用根目录",
            "Cannot rename root, Media root, or app root directory"
        ));
    }
    let k_from = p_from.target_key().unwrap();
    let k_to = p_to.target_key().unwrap();
    if k_from != k_to {
        return Err(crate::tr!(
            "不能跨区域或跨应用重命名或移动文件",
            "Cannot rename or move files across different storage roots or apps"
        ));
    }
    Ok((k_from, p_from, p_to))
}

fn group_deletes(paths: &[String]) -> Result<BTreeMap<TargetKey, Vec<IosPath>>, String> {
    if paths.is_empty() {
        return Err(crate::tr!("没有选中文件", "Nothing selected"));
    }
    let mut grouped: BTreeMap<TargetKey, Vec<IosPath>> = BTreeMap::new();
    for p in paths {
        let parsed = parse_path(p)?;
        if !parsed.is_entry() {
            return Err(crate::tr!(
                "不能删除根目录、媒体根目录或应用根目录",
                "Cannot delete root, Media root, or app root directory"
            ));
        }
        let key = parsed.target_key().unwrap();
        grouped.entry(key).or_default().push(parsed);
    }
    Ok(grouped)
}

async fn open_media(provider: &UsbmuxdProvider) -> Result<(AfcClient, AfcScope), String> {
    let afc = timeout(Duration::from_secs(15), AfcClient::connect(provider))
        .await
        .map_err(|_| crate::tr!("连接媒体文件服务超时", "Timed out connecting to AFC"))?
        .map_err(|e| crate::tr!("连接媒体文件服务失败：{e}", "Failed to connect to AFC: {e}"))?;
    Ok((afc, AfcScope::Root))
}

async fn open_app(
    provider: &UsbmuxdProvider,
    bundle_id: &str,
) -> Result<(AfcClient, AfcScope), String> {
    // 1) 优先尝试 VendContainer（开发签名应用可访问完整沙盒 Documents/Library/tmp）
    if let Ok(Ok(ha)) = timeout(Duration::from_secs(10), HouseArrestClient::connect(provider)).await
        && let Ok(Ok(afc)) = timeout(Duration::from_secs(10), ha.vend_container(bundle_id)).await
    {
        return Ok((afc, AfcScope::Root));
    }
    // 2) 回退到 VendDocuments（商店应用开启 UIFileSharingEnabled 后可访问 Documents）
    let ha = timeout(Duration::from_secs(15), HouseArrestClient::connect(provider))
        .await
        .map_err(|_| crate::tr!("连接文件共享服务超时", "Timed out connecting to HouseArrest"))?
        .map_err(|e| crate::tr!("连接文件共享服务失败：{e}", "Failed to connect to HouseArrest: {e}"))?;
    let afc = timeout(Duration::from_secs(15), ha.vend_documents(bundle_id))
        .await
        .map_err(|_| crate::tr!("打开应用文档目录超时", "Timed out opening app Documents folder"))?
        .map_err(|e| {
            crate::tr!(
                "无法访问应用 {bundle_id} 的目录（仅支持开发签名应用或开启文件共享的应用）：{e}",
                "Cannot access folder of {bundle_id} (requires a dev-signed app or UIFileSharingEnabled): {e}"
            )
        })?;
    Ok((afc, AfcScope::Documents))
}

async fn open_target(
    provider: &UsbmuxdProvider,
    key: &TargetKey,
) -> Result<(AfcClient, AfcScope), String> {
    match key {
        TargetKey::Media => open_media(provider).await,
        TargetKey::App(bundle_id) => open_app(provider, bundle_id).await,
    }
}

/// 列出虚拟目录内容（目录优先，按名称字母排序，跳过 `.` 与 `..`）。
pub(crate) async fn list(st: &AppState, serial: &str, path: &str) -> Result<Value, String> {
    let parsed = parse_path(path)?;
    let norm = parsed.norm();
    let provider = super::provider_for(st, serial).await?;

    match &parsed {
        IosPath::Root => {
            let mut items = vec![json!({
                "name": MEDIA_ROOT_NAME,
                "dir": true,
                "size": 0u64,
                "mtime": 0u64,
            })];
            if let Ok(Ok(mut proxy)) = timeout(
                Duration::from_secs(15),
                InstallationProxyClient::connect(&provider),
            )
            .await
                && let Ok(Ok(raw)) =
                    timeout(Duration::from_secs(25), proxy.get_apps(Some("User"), None)).await
            {
                for (bundle_id, _shared) in extract_user_apps(&raw) {
                    items.push(json!({
                        "name": bundle_id,
                        "dir": true,
                        "size": 0u64,
                        "mtime": 0u64,
                    }));
                }
            }
            Ok(json!({
                "path": "/",
                "parent": Value::Null,
                "items": items,
                "space": Value::Null,
            }))
        }
        _ => {
            let key = parsed.target_key().unwrap();
            let (mut afc, scope) = open_target(&provider, &key).await?;
            let afc_dir = parsed.afc_path(scope).unwrap();
            let names = timeout(Duration::from_secs(30), afc.list_dir(&afc_dir))
                .await
                .map_err(|_| crate::tr!("读取目录超时", "Timed out listing folder"))?
                .map_err(|e| crate::tr!("无法打开文件夹：{e}", "Cannot open folder: {e}"))?;

            let prefix = afc_dir.trim_end_matches('/');
            let mut entries = Vec::with_capacity(names.len());
            for name in names {
                if name.is_empty() || name == "." || name == ".." {
                    continue;
                }
                let child_afc = format!("{prefix}/{name}");
                let (dir, size, mtime) = match afc.get_file_info_raw(&child_afc).await {
                    Ok(info) => {
                        let is_dir = info.get("st_ifmt").is_some_and(|v| v == "S_IFDIR");
                        let size = if is_dir {
                            0
                        } else {
                            info.get("st_size")
                                .and_then(|s| s.parse::<u64>().ok())
                                .unwrap_or(0)
                        };
                        let mtime = parse_afc_mtime(info.get("st_mtime").map(String::as_str));
                        (is_dir, size, mtime)
                    }
                    Err(_) => (false, 0, 0),
                };
                entries.push(crate::files::Entry {
                    name,
                    dir,
                    size,
                    mtime,
                });
            }
            crate::files::sort_entries(&mut entries);
            let items: Vec<Value> = entries
                .into_iter()
                .map(|e| {
                    json!({
                        "name": e.name,
                        "dir": e.dir,
                        "size": e.size,
                        "mtime": e.mtime,
                    })
                })
                .collect();
            Ok(json!({
                "path": norm,
                "parent": parent_of(&norm),
                "items": items,
                "space": Value::Null,
            }))
        }
    }
}

/// 在媒体目录或应用目录中新建文件夹。
pub(crate) async fn mkdir(st: &AppState, serial: &str, path: &str) -> Result<Value, String> {
    let parsed = parse_path(path)?;
    if !parsed.is_entry() {
        return Err(crate::tr!(
            "请先进入媒体目录或应用目录再新建文件夹",
            "Open the Media folder or an app folder before creating a folder"
        ));
    }
    let norm = parsed.norm();
    let key = parsed.target_key().unwrap();
    let provider = super::provider_for(st, serial).await?;
    let (mut afc, scope) = open_target(&provider, &key).await?;
    let afc_path = parsed.afc_path(scope).unwrap();
    timeout(Duration::from_secs(20), afc.mk_dir(&afc_path))
        .await
        .map_err(|_| crate::tr!("创建文件夹超时", "Timed out creating folder"))?
        .map_err(|e| crate::tr!("无法创建文件夹：{e}", "Cannot create folder: {e}"))?;
    Ok(json!({"ok": true, "path": norm}))
}

/// 在同一存储根或同一应用内重命名或移动文件/文件夹。
pub(crate) async fn rename(
    st: &AppState,
    serial: &str,
    from: &str,
    to: &str,
) -> Result<Value, String> {
    let (key, p_from, p_to) = validate_rename(from, to)?;
    let to_norm = p_to.norm();
    if p_from.norm() == to_norm {
        return Ok(json!({"ok": true, "path": to_norm}));
    }
    let provider = super::provider_for(st, serial).await?;
    let (mut afc, scope) = open_target(&provider, &key).await?;
    let from_afc = p_from.afc_path(scope).unwrap();
    let to_afc = p_to.afc_path(scope).unwrap();
    timeout(Duration::from_secs(30), afc.rename(&from_afc, &to_afc))
        .await
        .map_err(|_| crate::tr!("重命名超时", "Timed out renaming"))?
        .map_err(|e| crate::tr!("重命名失败：{e}", "Rename failed: {e}"))?;
    Ok(json!({"ok": true, "path": to_norm}))
}

/// 批量删除文件或文件夹（按存储根/应用分组，拒绝删除 `/`、`/Media` 与 `/<bundle_id>`）。
pub(crate) async fn delete(st: &AppState, serial: &str, paths: &[String]) -> Result<(), String> {
    let grouped = group_deletes(paths)?;
    let provider = super::provider_for(st, serial).await?;
    let mut failed = Vec::new();
    for (key, entries) in grouped {
        let (mut afc, scope) = open_target(&provider, &key).await?;
        for parsed in entries {
            let norm = parsed.norm();
            let afc_path = parsed.afc_path(scope).unwrap();
            let removed = match timeout(Duration::from_secs(30), afc.remove_all(&afc_path)).await {
                Ok(Ok(())) => true,
                _ => matches!(
                    timeout(Duration::from_secs(15), afc.remove(&afc_path)).await,
                    Ok(Ok(()))
                ),
            };
            if !removed {
                failed.push(norm);
            }
        }
    }
    if !failed.is_empty() {
        let list = failed.join(", ");
        return Err(crate::tr!("无法删除：{list}", "Cannot delete: {list}"));
    }
    Ok(())
}

/// 流式上传本机文件到媒体目录或应用目录，返回目标虚拟路径。
pub(crate) async fn upload(
    st: &AppState,
    serial: &str,
    dir: &str,
    name: &str,
    local: &Path,
) -> Result<String, String> {
    let dir_parsed = parse_path(dir)?;
    if matches!(dir_parsed, IosPath::Root) {
        return Err(crate::tr!(
            "请先进入媒体目录或应用目录再上传",
            "Open the Media folder or an app folder before uploading"
        ));
    }
    let name = check_upload_name(name)?;
    let dest_virtual = format!("{}/{}", dir_parsed.norm(), name);
    let dest_parsed = parse_path(&dest_virtual)?;
    if !dest_parsed.is_entry() {
        return Err(crate::tr!("目标路径不合法", "Invalid destination path"));
    }
    let dest_norm = dest_parsed.norm();
    let key = dest_parsed.target_key().unwrap();

    let mut src = tokio::fs::File::open(local)
        .await
        .map_err(|e| crate::tr!("无法读取本地文件：{e}", "Cannot read local file: {e}"))?;
    let provider = super::provider_for(st, serial).await?;
    let (mut afc, scope) = open_target(&provider, &key).await?;
    let afc_dest = dest_parsed.afc_path(scope).unwrap();

    // 上传到 /Media/Downloads 等默认目录时确保父目录存在
    if matches!(dest_parsed, IosPath::MediaEntry { ref rel } if rel.starts_with("Downloads/")) {
        let _ = afc.mk_dir("/Downloads").await;
    }

    let mut dst = afc
        .open(&afc_dest, AfcFopenMode::WrOnly)
        .await
        .map_err(|e| crate::tr!("无法写入 {dest_norm}：{e}", "Cannot write {dest_norm}: {e}"))?;

    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut write_err: Option<String> = None;
    loop {
        match src.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if let Err(e) = dst.write_entire(&buf[..n]).await {
                    write_err = Some(crate::tr!("上传失败：{e}", "Upload failed: {e}"));
                    break;
                }
            }
            Err(e) => {
                write_err = Some(crate::tr!("读取本地文件失败：{e}", "Failed to read local file: {e}"));
                break;
            }
        }
    }
    let close_res = dst.close().await;
    if let Some(e) = write_err {
        let _ = afc.remove(&afc_dest).await;
        return Err(e);
    }
    if let Err(e) = close_res {
        let _ = afc.remove(&afc_dest).await;
        return Err(crate::tr!("上传失败：{e}", "Upload failed: {e}"));
    }
    Ok(dest_norm)
}

/// 流式下载文件到本机路径。
pub(crate) async fn download(
    st: &AppState,
    serial: &str,
    path: &str,
    local: &Path,
) -> Result<(), String> {
    let parsed = parse_path(path)?;
    if !parsed.is_entry() {
        return Err(crate::tr!(
            "不能下载根目录、媒体根目录或应用根目录",
            "Cannot download root, Media root, or app root directory"
        ));
    }
    let key = parsed.target_key().unwrap();
    let provider = super::provider_for(st, serial).await?;
    let (mut afc, scope) = open_target(&provider, &key).await?;
    let afc_path = parsed.afc_path(scope).unwrap();

    if let Ok(info) = afc.get_file_info_raw(&afc_path).await
        && info.get("st_ifmt").is_some_and(|v| v == "S_IFDIR")
    {
        return Err(crate::tr!(
            "不支持直接下载文件夹",
            "Downloading folders directly is not supported"
        ));
    }

    let mut src = afc
        .open(&afc_path, AfcFopenMode::RdOnly)
        .await
        .map_err(|e| crate::tr!("下载失败：{e}", "Download failed: {e}"))?;
    let mut dst = match tokio::fs::File::create(local).await {
        Ok(f) => f,
        Err(e) => {
            let _ = src.close().await;
            return Err(crate::tr!("创建本地文件失败：{e}", "Cannot create local file: {e}"));
        }
    };

    let mut io_err: Option<String> = None;
    loop {
        match src.read_n(CHUNK_SIZE).await {
            Ok(chunk) if chunk.is_empty() => break,
            Ok(chunk) => {
                if let Err(e) = dst.write_all(&chunk).await {
                    io_err = Some(crate::tr!("写入本地文件失败：{e}", "Failed to write local file: {e}"));
                    break;
                }
            }
            Err(e) => {
                io_err = Some(crate::tr!("下载失败：{e}", "Download failed: {e}"));
                break;
            }
        }
    }
    let close_res = src.close().await;
    if let Some(e) = io_err {
        drop(dst);
        let _ = tokio::fs::remove_file(local).await;
        return Err(e);
    }
    if let Err(e) = dst.flush().await {
        drop(dst);
        let _ = tokio::fs::remove_file(local).await;
        return Err(crate::tr!("写入本地文件失败：{e}", "Failed to write local file: {e}"));
    }
    close_res.map_err(|e| crate::tr!("下载失败：{e}", "Download failed: {e}"))?;
    Ok(())
}

/// 读取文件内容（最多 `limit` 字节），供预览与文本查看使用。
pub(crate) async fn read(
    st: &AppState,
    serial: &str,
    path: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let parsed = parse_path(path)?;
    if !parsed.is_entry() {
        return Err(crate::tr!(
            "不能读取目录内容",
            "Cannot read a directory as a file"
        ));
    }
    if limit == 0 {
        return Ok(Vec::new());
    }
    let key = parsed.target_key().unwrap();
    let provider = super::provider_for(st, serial).await?;
    let (mut afc, scope) = open_target(&provider, &key).await?;
    let afc_path = parsed.afc_path(scope).unwrap();

    if let Ok(info) = afc.get_file_info_raw(&afc_path).await
        && info.get("st_ifmt").is_some_and(|v| v == "S_IFDIR")
    {
        return Err(crate::tr!(
            "不能读取目录内容",
            "Cannot read a directory as a file"
        ));
    }

    let mut src = afc
        .open(&afc_path, AfcFopenMode::RdOnly)
        .await
        .map_err(|e| crate::tr!("读取文件失败：{e}", "Failed to read file: {e}"))?;

    let mut out = Vec::with_capacity(limit.min(CHUNK_SIZE));
    let mut read_err: Option<String> = None;
    while out.len() < limit {
        let want = (limit - out.len()).min(CHUNK_SIZE);
        match src.read_n(want).await {
            Ok(chunk) if chunk.is_empty() => break,
            Ok(chunk) => out.extend_from_slice(&chunk),
            Err(e) => {
                read_err = Some(crate::tr!("读取文件失败：{e}", "Failed to read file: {e}"));
                break;
            }
        }
    }
    let close_res = src.close().await;
    if let Some(e) = read_err {
        return Err(e);
    }
    close_res.map_err(|e| crate::tr!("读取文件失败：{e}", "Failed to read file: {e}"))?;
    out.truncate(limit);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_path_and_afc_mapping() {
        assert_eq!(parse_path("").unwrap(), IosPath::Root);
        assert_eq!(parse_path("/").unwrap(), IosPath::Root);
        assert_eq!(parse_path("///").unwrap(), IosPath::Root);
        assert_eq!(IosPath::Root.norm(), "/");
        assert_eq!(IosPath::Root.afc_path(AfcScope::Root), None);

        let media = parse_path("/Media/").unwrap();
        assert_eq!(media, IosPath::MediaRoot);
        assert_eq!(media.norm(), "/Media");
        assert_eq!(media.afc_path(AfcScope::Root).as_deref(), Some("/"));

        let dcim = parse_path("/Media/DCIM/100APPLE/IMG_0001.JPG").unwrap();
        assert_eq!(
            dcim,
            IosPath::MediaEntry {
                rel: "DCIM/100APPLE/IMG_0001.JPG".into()
            }
        );
        assert_eq!(dcim.norm(), "/Media/DCIM/100APPLE/IMG_0001.JPG");
        assert_eq!(
            dcim.afc_path(AfcScope::Root).as_deref(),
            Some("/DCIM/100APPLE/IMG_0001.JPG")
        );

        let app = parse_path("/com.example.notes/").unwrap();
        assert_eq!(
            app,
            IosPath::AppRoot {
                bundle_id: "com.example.notes".into()
            }
        );
        assert_eq!(app.norm(), "/com.example.notes");
        assert_eq!(app.afc_path(AfcScope::Root).as_deref(), Some("/"));
        assert_eq!(app.afc_path(AfcScope::Documents).as_deref(), Some("/Documents"));

        let entry = parse_path("/com.example.notes//sub/./photo 1.jpg").unwrap();
        assert_eq!(
            entry,
            IosPath::AppEntry {
                bundle_id: "com.example.notes".into(),
                rel: "sub/photo 1.jpg".into()
            }
        );
        assert_eq!(entry.norm(), "/com.example.notes/sub/photo 1.jpg");
        assert_eq!(
            entry.afc_path(AfcScope::Root).as_deref(),
            Some("/sub/photo 1.jpg")
        );
        assert_eq!(
            entry.afc_path(AfcScope::Documents).as_deref(),
            Some("/Documents/sub/photo 1.jpg")
        );

        let docs_entry = parse_path("/com.example.notes/Documents/save.dat").unwrap();
        assert_eq!(
            docs_entry.afc_path(AfcScope::Documents).as_deref(),
            Some("/Documents/save.dat")
        );

        assert!(check_path("/", true).is_ok());
        assert!(check_path("/Media", true).is_ok());
        assert!(check_path("/com.example.notes", true).is_ok());
        assert!(check_path("/", false).is_err());
        assert!(check_path("/Media", false).is_err());
        assert!(check_path("/com.example.notes", false).is_err());
        assert_eq!(
            check_path("/Media/DCIM", false).unwrap(),
            "/Media/DCIM"
        );
        assert_eq!(
            check_path("/com.example.notes/a.txt", false).unwrap(),
            "/com.example.notes/a.txt"
        );
    }

    #[test]
    fn parse_path_rejects_traversal_and_bad_chars() {
        for bad in [
            "com.example.notes",
            "/..",
            "/Media/..",
            "/Media/DCIM/../secret",
            "/com.example.notes/..",
            "/com.example.notes/sub/../secret",
            "/com.example.notes\\file",
            "/com.example.notes/a\0b",
            "/com.example.notes/a\nb",
            "/com.example.notes/a\rb",
            "\n/com.example.notes",
            "/bad;bundle/file",
            "/com..bad/file",
            "/.hidden/file",
        ] {
            assert!(parse_path(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn parent_of_virtual_paths() {
        assert_eq!(parent_of("/"), None);
        assert_eq!(parent_of(""), None);
        assert_eq!(parent_of("/Media"), Some("/".into()));
        assert_eq!(parent_of("/Media/DCIM"), Some("/Media".into()));
        assert_eq!(parent_of("/com.example.app"), Some("/".into()));
        assert_eq!(
            parent_of("/com.example.app/file.txt"),
            Some("/com.example.app".into())
        );
        assert_eq!(
            parent_of("/com.example.app/a/b"),
            Some("/com.example.app/a".into())
        );
    }

    #[test]
    fn rename_and_delete_validation() {
        let (key, p_from, p_to) =
            validate_rename("/com.example.app/a.txt", "/com.example.app/sub/b.txt").unwrap();
        assert_eq!(key, TargetKey::App("com.example.app".into()));
        assert_eq!(p_from.afc_path(AfcScope::Documents).as_deref(), Some("/Documents/a.txt"));
        assert_eq!(p_to.afc_path(AfcScope::Documents).as_deref(), Some("/Documents/sub/b.txt"));
        assert_eq!(p_to.norm(), "/com.example.app/sub/b.txt");

        let (mkey, mfrom, mto) = validate_rename("/Media/a.jpg", "/Media/b.jpg").unwrap();
        assert_eq!(mkey, TargetKey::Media);
        assert_eq!(mfrom.afc_path(AfcScope::Root).as_deref(), Some("/a.jpg"));
        assert_eq!(mto.afc_path(AfcScope::Root).as_deref(), Some("/b.jpg"));

        // Cross-app / cross-root rename rejected
        assert!(validate_rename("/com.a.one/x", "/com.b.two/x").is_err());
        assert!(validate_rename("/Media/x", "/com.b.two/x").is_err());
        // Root / Media / app root rename rejected
        assert!(validate_rename("/", "/com.a.one/x").is_err());
        assert!(validate_rename("/Media", "/Media/x").is_err());
        assert!(validate_rename("/com.a.one", "/com.a.one/x").is_err());
        assert!(validate_rename("/com.a.one/x", "/com.a.one").is_err());

        // Root / Media / app root / empty deletion rejected
        assert!(group_deletes(&[]).is_err());
        assert!(group_deletes(&["/".into()]).is_err());
        assert!(group_deletes(&["/Media".into()]).is_err());
        assert!(group_deletes(&["/com.a.one".into()]).is_err());
        assert!(group_deletes(&["/com.a.one/a".into(), "/com.a.one".into()]).is_err());

        // Valid multi-target delete grouping
        let grouped = group_deletes(&[
            "/Media/pic.jpg".into(),
            "/com.b.two/1.txt".into(),
            "/com.a.one/dir/2.txt".into(),
            "/com.b.two/3.txt".into(),
        ])
        .unwrap();
        assert_eq!(grouped.len(), 3);
        assert_eq!(grouped[&TargetKey::Media].len(), 1);
        assert_eq!(grouped[&TargetKey::App("com.a.one".into())].len(), 1);
        assert_eq!(grouped[&TargetKey::App("com.b.two".into())].len(), 2);
    }

    #[test]
    fn extract_user_apps_prioritizes_shared_then_sorts() {
        let mut raw = HashMap::new();

        let mut shared_bool = plist::Dictionary::new();
        shared_bool.insert(
            "CFBundleIdentifier".into(),
            plist::Value::String("com.zeta.Reader".into()),
        );
        shared_bool.insert(
            "UIFileSharingEnabled".into(),
            plist::Value::Boolean(true),
        );
        raw.insert("com.zeta.Reader".into(), plist::Value::Dictionary(shared_bool));

        let mut shared_int = plist::Dictionary::new();
        shared_int.insert(
            "CFBundleIdentifier".into(),
            plist::Value::String("com.alpha.VLC".into()),
        );
        shared_int.insert(
            "UIFileSharingEnabled".into(),
            plist::Value::Integer(1i64.into()),
        );
        raw.insert("com.alpha.VLC".into(), plist::Value::Dictionary(shared_int));

        let mut dev_app = plist::Dictionary::new();
        dev_app.insert(
            "CFBundleIdentifier".into(),
            plist::Value::String("com.example.Game".into()),
        );
        raw.insert("com.example.Game".into(), plist::Value::Dictionary(dev_app));

        let mut bad_id = plist::Dictionary::new();
        bad_id.insert(
            "CFBundleIdentifier".into(),
            plist::Value::String("../escape".into()),
        );
        raw.insert("../escape".into(), plist::Value::Dictionary(bad_id));

        assert_eq!(
            extract_user_apps(&raw),
            vec![
                ("com.alpha.VLC".to_string(), true),
                ("com.zeta.Reader".to_string(), true),
                ("com.example.Game".to_string(), false),
            ]
        );
    }

    #[test]
    fn afc_mtime_conversion() {
        assert_eq!(parse_afc_mtime(Some("1700000000123456789")), 1700000000);
        assert_eq!(parse_afc_mtime(Some("0")), 0);
        assert_eq!(parse_afc_mtime(Some("-10")), 0);
        assert_eq!(parse_afc_mtime(Some("not-a-num")), 0);
        assert_eq!(parse_afc_mtime(None), 0);
    }
}
