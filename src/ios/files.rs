//! iOS 共享文档文件管理：通过 `InstallationProxy` + `HouseArrest` (`VendDocuments`) + `AFC` 访问。
//!
//! 虚拟文件系统映射：
//! - `/`：列出开启了文件共享（`UIFileSharingEnabled == true`）的用户应用，目录名为其 Bundle ID。
//! - `/<bundle_id>`：映射到对应应用 HouseArrest `VendDocuments` 会话下的 `/Documents`。
//! - `/<bundle_id>/<rel>`：映射到 `/Documents/<rel>`。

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IosPath {
    /// 虚拟根目录 `/`
    Root,
    /// 应用文档根目录 `/<bundle_id>` -> AFC `/Documents`
    AppRoot { bundle_id: String },
    /// 应用文档内子路径 `/<bundle_id>/<rel>` -> AFC `/Documents/<rel>`
    Entry { bundle_id: String, rel: String },
}

impl IosPath {
    pub(crate) fn norm(&self) -> String {
        match self {
            Self::Root => "/".to_string(),
            Self::AppRoot { bundle_id } => format!("/{bundle_id}"),
            Self::Entry { bundle_id, rel } => format!("/{bundle_id}/{rel}"),
        }
    }

    pub(crate) fn afc_path(&self) -> Option<String> {
        match self {
            Self::Root => None,
            Self::AppRoot { .. } => Some("/Documents".to_string()),
            Self::Entry { rel, .. } => Some(format!("/Documents/{rel}")),
        }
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
    let bundle_id = parts[0];
    if !valid_bundle_id(bundle_id) {
        return Err(crate::tr!(
            "无效的应用包名",
            "Invalid app bundle identifier"
        ));
    }
    if parts.len() == 1 {
        Ok(IosPath::AppRoot {
            bundle_id: bundle_id.to_string(),
        })
    } else {
        Ok(IosPath::Entry {
            bundle_id: bundle_id.to_string(),
            rel: parts[1..].join("/"),
        })
    }
}

/// 校验并规范化虚拟路径；`allow_root == false` 时拒绝 `/` 与 `/<bundle_id>`。
pub(crate) fn check_path(path: &str, allow_root: bool) -> Result<String, String> {
    let parsed = parse_path(path)?;
    if !allow_root && !matches!(parsed, IosPath::Entry { .. }) {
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

/// 从 `InstallationProxyClient::get_apps(Some("User"), None)` 中提取开启文件共享的 Bundle ID 列表。
fn extract_shared_apps(raw: &HashMap<String, plist::Value>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for (key, val) in raw {
        let Some(dict) = val.as_dictionary() else {
            continue;
        };
        if !dict.get("UIFileSharingEnabled").is_some_and(is_plist_true) {
            continue;
        }
        let id = dict
            .get("CFBundleIdentifier")
            .and_then(plist::Value::as_string)
            .unwrap_or(key.as_str())
            .trim();
        if valid_bundle_id(id) && seen.insert(id.to_string()) {
            apps.push(id.to_string());
        }
    }
    apps.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b)));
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

fn validate_rename(from: &str, to: &str) -> Result<(String, String, String, String), String> {
    let p_from = parse_path(from)?;
    let p_to = parse_path(to)?;
    let (IosPath::Entry { bundle_id: b_from, .. }, IosPath::Entry { bundle_id: b_to, .. }) =
        (&p_from, &p_to)
    else {
        return Err(crate::tr!(
            "不能重命名根目录或应用根目录",
            "Cannot rename root or app root directory"
        ));
    };
    if b_from != b_to {
        return Err(crate::tr!(
            "不能跨应用重命名或移动文件",
            "Cannot rename or move files across different apps"
        ));
    }
    Ok((
        b_from.clone(),
        p_from.afc_path().unwrap(),
        p_to.afc_path().unwrap(),
        p_to.norm(),
    ))
}

fn group_deletes(paths: &[String]) -> Result<BTreeMap<String, Vec<(String, String)>>, String> {
    if paths.is_empty() {
        return Err(crate::tr!("没有选中文件", "Nothing selected"));
    }
    let mut grouped: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for p in paths {
        let parsed = parse_path(p)?;
        let IosPath::Entry { ref bundle_id, .. } = parsed else {
            return Err(crate::tr!(
                "不能删除根目录或应用根目录",
                "Cannot delete root or app root directory"
            ));
        };
        let norm = parsed.norm();
        let afc_path = parsed.afc_path().unwrap();
        grouped
            .entry(bundle_id.clone())
            .or_default()
            .push((norm, afc_path));
    }
    Ok(grouped)
}

async fn open_documents(provider: &UsbmuxdProvider, bundle_id: &str) -> Result<AfcClient, String> {
    let ha = timeout(Duration::from_secs(15), HouseArrestClient::connect(provider))
        .await
        .map_err(|_| crate::tr!("连接文件共享服务超时", "Timed out connecting to HouseArrest"))?
        .map_err(|e| crate::tr!("连接文件共享服务失败：{e}", "Failed to connect to HouseArrest: {e}"))?;
    timeout(Duration::from_secs(15), ha.vend_documents(bundle_id))
        .await
        .map_err(|_| crate::tr!("打开应用文档目录超时", "Timed out opening app Documents folder"))?
        .map_err(|e| {
            crate::tr!(
                "无法访问应用 {bundle_id} 的文档目录：{e}",
                "Cannot access Documents folder of {bundle_id}: {e}"
            )
        })
}

/// 列出虚拟目录内容（目录优先，按名称字母排序，跳过 `.` 与 `..`）。
pub(crate) async fn list(st: &AppState, serial: &str, path: &str) -> Result<Value, String> {
    let parsed = parse_path(path)?;
    let norm = parsed.norm();
    let provider = super::provider_for(st, serial).await?;

    match &parsed {
        IosPath::Root => {
            let mut proxy = timeout(
                Duration::from_secs(15),
                InstallationProxyClient::connect(&provider),
            )
            .await
            .map_err(|_| crate::tr!("连接应用服务超时", "Timed out connecting to installation proxy"))?
            .map_err(|e| crate::tr!("连接应用服务失败：{e}", "Failed to connect to installation proxy: {e}"))?;
            let raw = timeout(Duration::from_secs(25), proxy.get_apps(Some("User"), None))
                .await
                .map_err(|_| crate::tr!("读取应用列表超时", "Timed out reading app list"))?
                .map_err(|e| crate::tr!("读取应用列表失败：{e}", "Failed to read app list: {e}"))?;
            let items: Vec<Value> = extract_shared_apps(&raw)
                .into_iter()
                .map(|bundle_id| {
                    json!({
                        "name": bundle_id,
                        "dir": true,
                        "size": 0u64,
                        "mtime": 0u64,
                    })
                })
                .collect();
            Ok(json!({
                "path": "/",
                "parent": Value::Null,
                "items": items,
                "space": Value::Null,
            }))
        }
        IosPath::AppRoot { bundle_id } | IosPath::Entry { bundle_id, .. } => {
            let afc_dir = parsed.afc_path().unwrap();
            let mut afc = open_documents(&provider, bundle_id).await?;
            let names = timeout(Duration::from_secs(30), afc.list_dir(&afc_dir))
                .await
                .map_err(|_| crate::tr!("读取目录超时", "Timed out listing folder"))?
                .map_err(|e| crate::tr!("无法打开文件夹：{e}", "Cannot open folder: {e}"))?;

            let mut entries = Vec::with_capacity(names.len());
            for name in names {
                if name.is_empty() || name == "." || name == ".." {
                    continue;
                }
                let child_afc = format!("{afc_dir}/{name}");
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

/// 在应用共享文档目录中新建文件夹。
pub(crate) async fn mkdir(st: &AppState, serial: &str, path: &str) -> Result<Value, String> {
    let parsed = parse_path(path)?;
    let IosPath::Entry { ref bundle_id, .. } = parsed else {
        return Err(crate::tr!(
            "只能在应用文档目录内新建文件夹",
            "Folders can only be created inside an app's Documents folder"
        ));
    };
    let norm = parsed.norm();
    let afc_path = parsed.afc_path().unwrap();
    let provider = super::provider_for(st, serial).await?;
    let mut afc = open_documents(&provider, bundle_id).await?;
    timeout(Duration::from_secs(20), afc.mk_dir(&afc_path))
        .await
        .map_err(|_| crate::tr!("创建文件夹超时", "Timed out creating folder"))?
        .map_err(|e| crate::tr!("无法创建文件夹：{e}", "Cannot create folder: {e}"))?;
    Ok(json!({"ok": true, "path": norm}))
}

/// 在同一应用共享文档目录内重命名或移动文件/文件夹。
pub(crate) async fn rename(
    st: &AppState,
    serial: &str,
    from: &str,
    to: &str,
) -> Result<Value, String> {
    let (bundle_id, from_afc, to_afc, to_norm) = validate_rename(from, to)?;
    if from_afc == to_afc {
        return Ok(json!({"ok": true, "path": to_norm}));
    }
    let provider = super::provider_for(st, serial).await?;
    let mut afc = open_documents(&provider, &bundle_id).await?;
    timeout(Duration::from_secs(30), afc.rename(&from_afc, &to_afc))
        .await
        .map_err(|_| crate::tr!("重命名超时", "Timed out renaming"))?
        .map_err(|e| crate::tr!("重命名失败：{e}", "Rename failed: {e}"))?;
    Ok(json!({"ok": true, "path": to_norm}))
}

/// 批量删除文件或文件夹（按应用分组，拒绝删除 `/` 与 `/<bundle_id>`）。
pub(crate) async fn delete(st: &AppState, serial: &str, paths: &[String]) -> Result<(), String> {
    let grouped = group_deletes(paths)?;
    let provider = super::provider_for(st, serial).await?;
    let mut failed = Vec::new();
    for (bundle_id, entries) in grouped {
        let mut afc = open_documents(&provider, &bundle_id).await?;
        for (norm, afc_path) in entries {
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

/// 流式上传本机文件到应用共享文档目录，返回目标虚拟路径。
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
            "请先进入一个应用的文档目录再上传",
            "Open an app's Documents folder before uploading"
        ));
    }
    let name = check_upload_name(name)?;
    let dest_virtual = format!("{}/{}", dir_parsed.norm(), name);
    let dest_parsed = parse_path(&dest_virtual)?;
    let IosPath::Entry { ref bundle_id, .. } = dest_parsed else {
        return Err(crate::tr!("目标路径不合法", "Invalid destination path"));
    };
    let dest_norm = dest_parsed.norm();
    let afc_dest = dest_parsed.afc_path().unwrap();

    let mut src = tokio::fs::File::open(local)
        .await
        .map_err(|e| crate::tr!("无法读取本地文件：{e}", "Cannot read local file: {e}"))?;
    let provider = super::provider_for(st, serial).await?;
    let mut afc = open_documents(&provider, bundle_id).await?;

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

/// 流式下载应用共享文档目录中的文件到本机路径。
pub(crate) async fn download(
    st: &AppState,
    serial: &str,
    path: &str,
    local: &Path,
) -> Result<(), String> {
    let parsed = parse_path(path)?;
    let IosPath::Entry { ref bundle_id, .. } = parsed else {
        return Err(crate::tr!(
            "不能下载根目录或应用根目录",
            "Cannot download root or app root directory"
        ));
    };
    let afc_path = parsed.afc_path().unwrap();
    let provider = super::provider_for(st, serial).await?;
    let mut afc = open_documents(&provider, bundle_id).await?;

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

/// 读取应用共享文档中的文件内容（最多 `limit` 字节），供预览与文本查看使用。
pub(crate) async fn read(
    st: &AppState,
    serial: &str,
    path: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let parsed = parse_path(path)?;
    let IosPath::Entry { ref bundle_id, .. } = parsed else {
        return Err(crate::tr!(
            "不能读取目录内容",
            "Cannot read a directory as a file"
        ));
    };
    if limit == 0 {
        return Ok(Vec::new());
    }
    let afc_path = parsed.afc_path().unwrap();
    let provider = super::provider_for(st, serial).await?;
    let mut afc = open_documents(&provider, bundle_id).await?;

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
        assert_eq!(IosPath::Root.afc_path(), None);

        let app = parse_path("/com.example.notes/").unwrap();
        assert_eq!(
            app,
            IosPath::AppRoot {
                bundle_id: "com.example.notes".into()
            }
        );
        assert_eq!(app.norm(), "/com.example.notes");
        assert_eq!(app.afc_path().as_deref(), Some("/Documents"));

        let entry = parse_path("/com.example.notes//sub/./photo 1.jpg").unwrap();
        assert_eq!(
            entry,
            IosPath::Entry {
                bundle_id: "com.example.notes".into(),
                rel: "sub/photo 1.jpg".into()
            }
        );
        assert_eq!(entry.norm(), "/com.example.notes/sub/photo 1.jpg");
        assert_eq!(
            entry.afc_path().as_deref(),
            Some("/Documents/sub/photo 1.jpg")
        );

        assert!(check_path("/", true).is_ok());
        assert!(check_path("/com.example.notes", true).is_ok());
        assert!(check_path("/", false).is_err());
        assert!(check_path("/com.example.notes", false).is_err());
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
        let (bid, from_afc, to_afc, to_norm) =
            validate_rename("/com.example.app/a.txt", "/com.example.app/sub/b.txt").unwrap();
        assert_eq!(bid, "com.example.app");
        assert_eq!(from_afc, "/Documents/a.txt");
        assert_eq!(to_afc, "/Documents/sub/b.txt");
        assert_eq!(to_norm, "/com.example.app/sub/b.txt");

        // Cross-app rename rejected
        assert!(validate_rename("/com.a.one/x", "/com.b.two/x").is_err());
        // Root / app root rename rejected
        assert!(validate_rename("/", "/com.a.one/x").is_err());
        assert!(validate_rename("/com.a.one", "/com.a.one/x").is_err());
        assert!(validate_rename("/com.a.one/x", "/com.a.one").is_err());

        // Root / app root / empty deletion rejected
        assert!(group_deletes(&[]).is_err());
        assert!(group_deletes(&["/".into()]).is_err());
        assert!(group_deletes(&["/com.a.one".into()]).is_err());
        assert!(group_deletes(&["/com.a.one/a".into(), "/com.a.one".into()]).is_err());

        // Valid multi-app delete grouping
        let grouped = group_deletes(&[
            "/com.b.two/1.txt".into(),
            "/com.a.one/dir/2.txt".into(),
            "/com.b.two/3.txt".into(),
        ])
        .unwrap();
        assert_eq!(grouped.len(), 2);
        assert_eq!(
            grouped["com.a.one"],
            vec![("/com.a.one/dir/2.txt".into(), "/Documents/dir/2.txt".into())]
        );
        assert_eq!(
            grouped["com.b.two"],
            vec![
                ("/com.b.two/1.txt".into(), "/Documents/1.txt".into()),
                ("/com.b.two/3.txt".into(), "/Documents/3.txt".into()),
            ]
        );
    }

    #[test]
    fn extract_shared_apps_from_plist() {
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

        let mut disabled = plist::Dictionary::new();
        disabled.insert(
            "CFBundleIdentifier".into(),
            plist::Value::String("com.example.Private".into()),
        );
        disabled.insert(
            "UIFileSharingEnabled".into(),
            plist::Value::Boolean(false),
        );
        raw.insert("com.example.Private".into(), plist::Value::Dictionary(disabled));

        let mut missing_flag = plist::Dictionary::new();
        missing_flag.insert(
            "CFBundleIdentifier".into(),
            plist::Value::String("com.example.NoFlag".into()),
        );
        raw.insert("com.example.NoFlag".into(), plist::Value::Dictionary(missing_flag));

        let mut bad_id = plist::Dictionary::new();
        bad_id.insert(
            "CFBundleIdentifier".into(),
            plist::Value::String("../escape".into()),
        );
        bad_id.insert(
            "UIFileSharingEnabled".into(),
            plist::Value::Boolean(true),
        );
        raw.insert("../escape".into(), plist::Value::Dictionary(bad_id));

        assert_eq!(
            extract_shared_apps(&raw),
            vec!["com.alpha.VLC".to_string(), "com.zeta.Reader".to_string()]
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
