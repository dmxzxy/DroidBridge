//! 设备文件管理：浏览、上传、下载、新建文件夹、重命名、删除。
//! 鸿蒙设备只能访问“文档”目录，由 `harmony::files` 实现，这里按设备类型分发。
//!
//! 只允许访问共享存储（/sdcard 及其真实路径 /storage/emulated/0），路径中的 `..` 会被拒绝，
//! 拼进设备端 shell 前统一用 sh_quote 加单引号转义，避免被利用（单引号内的 `$`、反引号不会被展开）。

use crate::{adb, AppState};
use std::path::PathBuf;
use axum::body::Body;
use axum::response::Response;
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;

/// 允许浏览的根目录（前者是链接，后者是真实路径）
const ROOTS: &[&str] = &["/sdcard", "/storage/emulated/0"];

#[derive(Deserialize)]
pub struct ListReq {
    pub serial: String,
    #[serde(default)]
    pub path: String,
}

#[derive(Deserialize)]
pub struct TwoReq {
    pub serial: String,
    pub path: String,
    #[serde(default)]
    pub to: String,
    /// 鸿蒙设备安装时界面查询进度用的编号（先由 /api/harmony/install 登记）
    #[serde(default)]
    pub job: Option<String>,
}

#[derive(Deserialize)]
pub struct DeleteReq {
    pub serial: String,
    pub paths: Vec<String>,
}

#[derive(Deserialize)]
pub struct PkgReq {
    pub serial: String,
    pub pkg: String,
}

pub fn err_resp(code: axum::http::StatusCode, msg: &str) -> Response {
    (code, [(axum::http::header::CONTENT_TYPE, "application/json")], json!({"error": msg}).to_string()).into_response()
}

use axum::response::IntoResponse;

/// 校验并规范化设备路径；不在允许范围内时返回错误说明
pub fn check_path(p: &str, allow_root: bool) -> Result<String, String> {
    let p = p.trim();
    if p.is_empty() {
        return Ok("/sdcard".into());
    }
    if !p.starts_with('/') {
        return Err(tr!("路径必须是以 / 开头的绝对路径", "Path must be absolute (start with /)"));
    }
    if p.contains('\\') || p.contains('\n') || p.contains('\r') {
        return Err(tr!("路径包含不支持的字符", "Path contains unsupported characters"));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err(tr!("路径不能包含 ..", "Path cannot contain ..")),
            s => parts.push(s),
        }
    }
    let norm = format!("/{}", parts.join("/"));
    if !ROOTS.iter().any(|r| norm == *r || norm.starts_with(&format!("{r}/"))) {
        return Err(tr!("只能浏览共享存储（/sdcard）", "Only shared storage (/sdcard) can be browsed"));
    }
    if !allow_root && ROOTS.contains(&norm.as_str()) {
        return Err(tr!("不能对该目录执行此操作", "This operation is not allowed on this folder"));
    }
    Ok(norm)
}

fn parent_of(p: &str) -> Option<String> {
    let p = p.trim_end_matches('/');
    if ROOTS.contains(&p) {
        return None;
    }
    Some(match p.rfind('/') {
        Some(0) | None => "/sdcard".to_string(),
        Some(i) => p[..i].to_string(),
    })
}

/// 文件名不能包含 / 和控制字符
pub(crate) fn check_name(n: &str) -> Result<String, String> {
    let n = n.trim();
    if n.is_empty() {
        return Err(tr!("名称不能为空", "Name cannot be empty"));
    }
    if n == "." || n == ".." || n.contains('/') || n.chars().any(|c| c.is_control()) {
        return Err(tr!("名称不合法", "Invalid name"));
    }
    Ok(n.to_string())
}

/// 把路径 / 名称包进单引号，内部的 ' 用 '\'' 转义
pub(crate) fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

async fn sh(st: &AppState, serial: &str, cmd: &str, secs: u64) -> Result<String, String> {
    adb::run_timeout(&st.cfg.adb, &["-s", serial, "shell", cmd], Duration::from_secs(secs)).await
}

/// 名称、大小、修改时间（秒）
#[derive(Debug, PartialEq)]
pub(crate) struct Entry {
    pub(crate) name: String,
    pub(crate) dir: bool,
    pub(crate) size: u64,
    pub(crate) mtime: u64,
}

/// 解析 `stat -c '%F|%s|%Y|%n'` 的输出（toybox stat）。
/// 文件名里可能有 |，所以只按前 3 个 | 切分；符号链接按文件处理。
pub(crate) fn parse_list(out: &str) -> Vec<Entry> {
    out.lines()
        .filter_map(|l| {
            let l = l.strip_suffix('\r').unwrap_or(l);
            if l.starts_with("stat: ") {
                return None; // 通配符没匹配到时 stat 的报错
            }
            let mut it = l.splitn(4, '|');
            let (Some(kind), Some(size), Some(mtime), Some(name)) = (it.next(), it.next(), it.next(), it.next()) else { return None };
            if name.is_empty() || name == "." || name == ".." {
                return None;
            }
            Some(Entry { name: name.to_string(), dir: kind == "directory", size: size.parse().unwrap_or(0), mtime: mtime.parse().unwrap_or(0) })
        })
        .collect()
}

pub(crate) fn sort_entries(list: &mut [Entry]) {
    list.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())).then_with(|| a.name.cmp(&b.name)));
}

pub async fn list(st: &AppState, r: ListReq) -> Result<serde_json::Value, String> {
    if crate::ios::matches(&r.serial) {
        return crate::ios::files::list(st, &r.serial, &r.path).await;
    }
    if crate::is_harmony(st, &r.serial).await {
        return crate::harmony::files::list(st, &r.serial, &r.path).await;
    }
    let path = check_path(&r.path, true)?;
    // 一次 adb 调用：进入目录、一次 stat 读出所有项（含隐藏文件），再带上剩余空间
    let cmd = format!(
        "if [ ! -e {q} ]; then echo '@@missing'; elif ! cd {q} 2>/dev/null; then echo '@@denied'; else stat -c '%F|%s|%Y|%n' -- * .[!.]* ..?* 2>/dev/null; echo '@@df'; df -k /sdcard 2>/dev/null | tail -1; fi; true",
        q = sh_quote(&path)
    );
    let out = sh(st, &r.serial, &cmd, 30).await?;
    if out.contains("@@missing") {
        return Err(tr!("文件夹不存在：{path}", "Folder not found: {path}"));
    }
    if out.contains("@@denied") {
        return Err(tr!("没有权限打开：{path}（安卓 11 起应用的私有目录无法通过 adb 访问）", "Permission denied: {path} (since Android 11, app-private folders are not reachable over adb)"));
    }
    let (listing, df) = out.split_once("@@df").unwrap_or((out.as_str(), ""));
    let mut entries = parse_list(listing);
    sort_entries(&mut entries);
    let items: Vec<_> = entries.iter().map(|e| json!({"name": e.name, "dir": e.dir, "size": e.size, "mtime": e.mtime})).collect();
    // 剩余空间（读不到就不显示）；df -k 的列：文件系统 1K 块总数 已用 可用
    let v: Vec<u64> = df.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    let space = (v.len() >= 3).then(|| json!({"total": v[0] * 1024, "free": v[2] * 1024}));
    Ok(json!({"path": path, "parent": parent_of(&path), "items": items, "space": space}))
}

pub async fn mkdir(st: &AppState, r: TwoReq) -> Result<serde_json::Value, String> {
    if crate::ios::matches(&r.serial) {
        let name = check_name(&r.to)?;
        let parent = r.path.trim().trim_end_matches('/');
        let target = if parent.is_empty() || parent == "/" {
            format!("/{name}")
        } else {
            format!("{parent}/{name}")
        };
        return crate::ios::files::mkdir(st, &r.serial, &target).await;
    }
    if crate::is_harmony(st, &r.serial).await {
        return Err(tr!("鸿蒙设备不允许新建文件夹", "HarmonyOS devices do not allow creating folders"));
    }
    let dir = check_path(&r.path, true)?;
    let name = check_name(&r.to)?;
    let target = format!("{dir}/{name}");
    let q = sh_quote(&target);
    // mkdir 的退出码不可靠（目录已存在也算失败），直接看结果
    let _ = sh(st, &r.serial, &format!("mkdir -p {q} 2>&1"), 20).await;
    let out = sh(st, &r.serial, &format!("[ -d {q} ] && echo ok"), 15).await?;
    if !out.contains("ok") {
        return Err(tr!("无法创建文件夹（可能没有权限或名称重复）", "Cannot create the folder (no permission or the name exists)"));
    }
    Ok(json!({"ok": true, "path": target}))
}

pub async fn rename(st: &AppState, r: TwoReq) -> Result<serde_json::Value, String> {
    if crate::ios::matches(&r.serial) {
        let from = crate::ios::files::check_path(&r.path, false)?;
        let name = check_name(&r.to)?;
        let dir = from.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let to = format!("{dir}/{name}");
        return crate::ios::files::rename(st, &r.serial, &from, &to).await;
    }
    if crate::is_harmony(st, &r.serial).await {
        return Err(tr!("鸿蒙设备不允许重命名", "HarmonyOS devices do not allow renaming"));
    }
    let from = check_path(&r.path, false)?;
    let dir = parent_of(&from).unwrap_or_else(|| "/sdcard".into());
    let name = check_name(&r.to)?;
    let to = format!("{dir}/{name}");
    if to == from {
        return Ok(json!({"ok": true, "path": to}));
    }
    let out = sh(st, &r.serial, &format!("mv {} {} 2>&1 && echo ok", sh_quote(&from), sh_quote(&to)), 30).await?;
    if !out.contains("ok") {
        let e = out.trim();
        return Err(tr!("重命名失败：{e}", "Rename failed: {e}"));
    }
    Ok(json!({"ok": true, "path": to}))
}

pub async fn delete(st: &AppState, r: DeleteReq) -> Result<serde_json::Value, String> {
    if r.paths.is_empty() {
        return Err(tr!("没有选中文件", "Nothing selected"));
    }
    if crate::ios::matches(&r.serial) {
        return crate::ios::files::delete(st, &r.serial, &r.paths).await.map(|_| json!({"ok": true}));
    }
    if crate::is_harmony(st, &r.serial).await {
        return crate::harmony::files::delete(st, &r.serial, &r.paths).await.map(|_| json!({"ok": true}));
    }
    let mut failed = Vec::new();
    for p in &r.paths {
        let p = check_path(p, false)?;
        let out = sh(st, &r.serial, &format!("rm -rf {} 2>&1; [ -e {} ] && echo still-there", sh_quote(&p), sh_quote(&p)), 30).await?;
        if out.contains("still-there") {
            failed.push(p);
        }
    }
    if !failed.is_empty() {
        let list = failed.join(", ");
        return Err(tr!("无法删除：{list}", "Cannot delete: {list}"));
    }
    Ok(json!({"ok": true}))
}

/// 应用在共享存储上的目录：Android/data、Android/obb、Android/media 下与包名同名且存在的那些
pub async fn app_dirs(st: &AppState, r: PkgReq) -> Result<serde_json::Value, String> {
    if crate::ios::matches(&r.serial) {
        let pkg = r.pkg.trim();
        let path = crate::ios::files::check_path(&format!("/{pkg}"), true)?;
        return Ok(json!({ "dirs": [path] }));
    }
    if crate::is_harmony(st, &r.serial).await {
        return Err(tr!("鸿蒙设备不支持定位应用目录", "Locating app folders is not supported on HarmonyOS devices"));
    }
    let pkg = r.pkg.trim();
    // 包名只含 [A-Za-z0-9._]，可以安全拼进设备端 shell
    if !crate::logcat::valid_pkg(pkg) || pkg.contains(':') {
        return Err(tr!("包名格式不正确", "Invalid package name"));
    }
    let dirs: Vec<String> = sh(st, &r.serial, &app_dirs_cmd(pkg), 30).await?
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    Ok(json!({ "dirs": dirs }))
}

/// 在设备上找出应用的目录的命令：存在的目录每行输出一个
fn app_dirs_cmd(pkg: &str) -> String {
    let mut out = String::new();
    for base in ["data", "obb", "media"] {
        let d = format!("/sdcard/Android/{base}/{pkg}");
        out.push_str(&format!("[ -d {} ] && echo {}; ", sh_quote(&d), sh_quote(&d)));
    }
    out.push_str("true");
    out
}

/// dir 里没有同名项时直接用 name，否则在名称后追加 -2、-3……
fn unique_local(dir: &std::path::Path, name: &str) -> PathBuf {
    let (stem, ext) = match name.rfind('.') {
        Some(0) | None => (name, ""),
        Some(i) => (&name[..i], &name[i..]),
    };
    let mut p = dir.join(name);
    for n in 2.. {
        if !p.exists() {
            return p;
        }
        p = dir.join(format!("{stem}-{n}{ext}"));
    }
    unreachable!()
}

/// 把设备上的文件（文件夹用 adb pull 整个取回，保留目录结构）保存到电脑上的 dir。
/// pull 负责把一个设备路径写到指定的本地文件；返回保存到的本地路径和失败列表
pub async fn save_local<F, Fut>(paths: &[String], dir: &std::path::Path, mut pull: F) -> Result<serde_json::Value, String>
where
    F: FnMut(String, PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut saved = Vec::new();
    let mut failed = Vec::new();
    for p in paths {
        let name = p.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("file");
        let dest = unique_local(dir, name);
        match pull(p.clone(), dest.clone()).await {
            Ok(()) => saved.push(dest.to_string_lossy().into_owned()),
            Err(e) => failed.push(json!({ "path": p, "error": e })),
        }
    }
    Ok(json!({ "dir": dir.to_string_lossy(), "saved": saved, "failed": failed }))
}

/// 上传：流式写到本机临时文件，再 adb push 到设备（先推送到临时名，成功后再改名，避免半截文件且不占用大块内存）
pub async fn upload_body(st: &AppState, serial: &str, dir: &str, name: &str, body: Body) -> Result<serde_json::Value, String> {
    let ios = crate::ios::matches(serial);
    // 鸿蒙/iOS 设备的路径由对应后端校验
    let harmony = !ios && crate::is_harmony(st, serial).await;
    let dir = if ios {
        let trimmed = dir.trim();
        if trimmed.is_empty() {
            "/Media/Downloads".to_string()
        } else {
            crate::ios::files::check_path(trimmed, true)?
        }
    } else if harmony {
        dir.to_string()
    } else {
        check_path(dir, true)?
    };
    let name = if harmony { name.to_string() } else { check_name(name)? };
    let tmp = st.cfg.data_dir.join("uploads");
    let _ = tokio::fs::create_dir_all(&tmp).await;
    let local = tmp.join(format!("up-{:08x}.bin", crate::util::random_scid()));
    let written = crate::peers::save_body_to_file(body, &local, crate::peers::UPLOAD_MAX).await?;
    if written == 0 {
        return Err(tr!("文件为空", "File is empty"));
    }
    push_local(st, serial, &dir, &name, harmony, &local).await
}

/// 把本机的一个文件推到设备的 dir/name：先推到临时名再改名，避免留下半截文件。local 用完即删
pub(crate) async fn push_local(st: &AppState, serial: &str, dir: &str, name: &str, harmony: bool, local: &PathBuf) -> Result<serde_json::Value, String> {
    if crate::ios::matches(serial) {
        let r = crate::ios::files::upload(st, serial, dir, name, local).await;
        let _ = tokio::fs::remove_file(local).await;
        return r.map(|path| json!({"ok": true, "path": path}));
    }
    if harmony {
        let r = crate::harmony::files::upload(st, serial, dir, name, local).await;
        let _ = tokio::fs::remove_file(local).await;
        return r;
    }
    let local_s = local.to_string_lossy().into_owned();
    let part = format!("{dir}/.{name}.droidbridge-part");
    let dest = format!("{dir}/{name}");
    let r = adb::run_timeout(&st.cfg.adb, &["-s", serial, "push", &local_s, &part], Duration::from_secs(600)).await;
    let _ = tokio::fs::remove_file(local).await;
    r?;
    let out = sh(st, serial, &format!("mv {} {} 2>&1 && echo ok", sh_quote(&part), sh_quote(&dest)), 30).await?;
    if !out.contains("ok") {
        let _ = sh(st, serial, &format!("rm -f {}", sh_quote(&part)), 15).await;
        return Err(tr!("无法写入 {dest}（可能没有权限）", "Cannot write {dest} (maybe no permission)"));
    }
    Ok(json!({"ok": true, "path": dest}))
}

/// 文本保存失败的原因：Conflict / Missing 回给界面 409（不覆盖），其余是普通错误
pub(crate) enum TextSaveError {
    Conflict(String),
    Other(String),
}

#[derive(Deserialize)]
pub struct TextReq {
    pub serial: String,
    pub path: String,
    #[serde(default)]
    pub text: String,
    /// 打开编辑时看到的修改时间（秒）和大小；和设备上现在的不一致就不保存
    pub expect_mtime: Option<u64>,
    pub expect_size: Option<u64>,
}

/// 保存编辑过的文本文件：先核对设备上的文件还是打开时的那个（修改时间、大小一致，且仍然存在），
/// 不一致就不覆盖；允许把文件清空；写入仍走临时名 + 改名
pub(crate) async fn save_text(st: &AppState, r: TextReq) -> Result<serde_json::Value, TextSaveError> {
    let ios = crate::ios::matches(&r.serial);
    let harmony = !ios && crate::is_harmony(st, &r.serial).await;
    let path = if ios {
        crate::ios::files::check_path(&r.path, false)
    } else if harmony {
        crate::harmony::files::check_path(&r.path, false)
    } else {
        check_path(&r.path, false)
    }
    .map_err(TextSaveError::Other)?;
    let (dir, name) = path.rsplit_once('/').map(|(d, n)| (d.to_string(), n.to_string())).unwrap_or_else(|| ("/sdcard".into(), path.clone()));
    let cur = list(st, ListReq { serial: r.serial.clone(), path: dir.clone() }).await.map_err(TextSaveError::Other)?;
    let now = cur["items"].as_array().and_then(|a| a.iter().find(|e| e["name"] == name));
    let Some(now) = now.filter(|e| e["dir"] == false) else {
        return Err(TextSaveError::Conflict(tr!("文件已经不存在，没有保存", "The file no longer exists; nothing was saved")));
    };
    let (mtime, size) = (now["mtime"].as_u64().unwrap_or(0), now["size"].as_u64().unwrap_or(0));
    if r.expect_mtime.is_some_and(|m| m != mtime) || r.expect_size.is_some_and(|s| s != size) {
        return Err(TextSaveError::Conflict(tr!("文件在手机上已经被改动，没有覆盖；请重新打开后再编辑", "The file changed on the device, so it was not overwritten; reopen it to edit")));
    }
    let tmp = st.cfg.data_dir.join("uploads");
    let _ = tokio::fs::create_dir_all(&tmp).await;
    let local = tmp.join(format!("txt-{:08x}.bin", crate::util::random_scid()));
    tokio::fs::write(&local, r.text.as_bytes()).await.map_err(|e| TextSaveError::Other(e.to_string()))?;
    push_local(st, &r.serial, &dir, &name, harmony, &local).await.map_err(TextSaveError::Other)
}

/// 这台电脑的系统“下载”文件夹
pub fn download_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::{SHGetKnownFolderPath, FOLDERID_Downloads};
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        let mut p = std::ptr::null_mut();
        // SAFETY: 按文档传出的指针用 CoTaskMemFree 释放
        let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, 0, std::ptr::null_mut(), &mut p) };
        if hr != 0 || p.is_null() {
            return None;
        }
        let wide = unsafe { std::slice::from_raw_parts(p, (0..).take_while(|&i| *p.add(i) != 0).count()) };
        let s = String::from_utf16_lossy(wide);
        unsafe { CoTaskMemFree(p.cast()) };
        return Some(PathBuf::from(s));
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        #[cfg(target_os = "linux")]
        if let Ok(x) = std::env::var("XDG_DOWNLOAD_DIR") {
            if !x.is_empty() {
                return Some(PathBuf::from(x));
            }
        }
        Some(home.join("Downloads"))
    }
}

/// “保存到电脑”能写入的目录：系统下载文件夹，或用户通过选择对话框明确选过的目录。
/// 路径先规范化（解析链接）再比较；目录本身是符号链接 / 重解析点时拒绝，避免绕到别处
pub fn check_save_dir(dir: &str, approved: &[String]) -> Result<PathBuf, String> {
    let raw = PathBuf::from(dir.trim());
    if dir.trim().is_empty() {
        return Err(tr!("没有指定保存位置", "No destination folder given"));
    }
    let meta = std::fs::symlink_metadata(&raw).map_err(|e| tr!("无法访问文件夹：{e}", "Cannot access the folder: {e}"))?;
    #[cfg(windows)]
    let is_reparse_point = {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0   // FILE_ATTRIBUTE_REPARSE_POINT
    };
    #[cfg(not(windows))]
    let is_reparse_point = false;
    let is_link = meta.file_type().is_symlink() || is_reparse_point;
    if is_link || !meta.is_dir() {
        return Err(tr!("保存位置必须是一个普通的文件夹（不能是链接）", "The destination must be a regular folder (not a link)"));
    }
    let canon = std::fs::canonicalize(&raw).map_err(|e| tr!("无法访问文件夹：{e}", "Cannot access the folder: {e}"))?;
    let mut allowed: Vec<PathBuf> = approved.iter().map(PathBuf::from).collect();
    allowed.extend(download_dir());
    let ok = allowed.into_iter().filter_map(|p| std::fs::canonicalize(p).ok()).any(|p| p == canon);
    if !ok {
        return Err(tr!("只能保存到系统下载文件夹或你选择过的文件夹", "Files can only be saved to the Downloads folder or a folder you picked"));
    }
    Ok(canon)
}

/// 设备路径按设备类型校验（保存到电脑时用）：本机按实际类型，远程电脑上的设备按安卓规则（对端还会再校验一次）
pub(crate) fn check_device_path(st: &AppState, serial: &str, path: &str, harmony: bool) -> Result<String, String> {
    if crate::ios::matches(serial) {
        crate::ios::files::check_path(path, false)
    } else if harmony {
        crate::harmony::files::check_path(path, false)
    } else {
        let _ = (st, serial);
        check_path(path, false)
    }
}

pub async fn upload(st: &AppState, serial: &str, dir: &str, name: &str, body: &[u8]) -> Result<serde_json::Value, String> {
    upload_body(st, serial, dir, name, Body::from(body.to_vec())).await
}

/// 安装设备上的 APK（直接读设备上的文件，不用先下载）。`job` 是鸿蒙设备安装时界面查询进度用的记录
pub(crate) async fn install(st: &AppState, r: TwoReq, job: Option<crate::harmony::install::Job>) -> Result<serde_json::Value, String> {
    if crate::ios::matches(&r.serial) {
        let path = crate::ios::files::check_path(&r.path, false)?;
        if !path.to_ascii_lowercase().ends_with(".ipa") {
            return Err(tr!("iOS 设备只能安装 .ipa 文件", "Only .ipa files can be installed on iOS"));
        }
        let tmp_dir = st.cfg.data_dir.join("uploads");
        let _ = tokio::fs::create_dir_all(&tmp_dir).await;
        let local = tmp_dir.join(format!("ipa-{:08x}.ipa", crate::util::random_scid()));
        crate::ios::files::download(st, &r.serial, &path, &local).await?;
        let res = crate::ios::apps::install_ipa(st, &r.serial, &local).await;
        let _ = tokio::fs::remove_file(&local).await;
        return res.map(|msg| json!({"ok": true, "msg": msg}));
    }
    if crate::is_harmony(st, &r.serial).await {
        let name = r.path.rsplit('/').next().unwrap_or("").to_string();
        let msg = if crate::harmony::install::is_hap_name(&name) {
            crate::harmony::install::install_device_hap(&r.serial, &r.path, &name).await?
        } else {
            // 鸿蒙设备：经手机上的安卓应用兼容容器安装
            crate::harmony::install::install(st, job, &r.serial, crate::harmony::install::Apk::Device(&r.path), &name, crate::harmony::install::By::User).await?
        };
        return Ok(json!({"ok": true, "msg": msg}));
    }
    let path = check_path(&r.path, false)?;
    if !path.to_ascii_lowercase().ends_with(".apk") {
        return Err(tr!("只能安装 .apk 文件", "Only .apk files can be installed"));
    }
    // /sdcard 下的文件 pm 不一定有权限直接读：先复制到 /data/local/tmp
    let tmp = format!("/data/local/tmp/droidbridge-{:08x}.apk", crate::util::random_scid());
    let (q_path, q_tmp) = (sh_quote(&path), sh_quote(&tmp));
    // 安装前后对比包名，拿到包名时通知插件 app.installed
    let installed = crate::plugins::install_new_package(st, &r.serial, || async {
        let out = sh(st, &r.serial, &format!("cp {q_path} {q_tmp} && pm install -r -t {q_tmp} 2>&1; rm -f {q_tmp}"), 300).await?;
        if out.contains("Success") {
            Ok(())
        } else {
            let e = out.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
            Err(tr!("安装失败：{e}", "Install failed: {e}"))
        }
    })
    .await?;
    if let Some(pkg) = installed {
        crate::plugins::on_installed(st, &r.serial, &pkg);
    }
    Ok(json!({"ok": true, "msg": tr!("已安装", "Installed")}))
}

/// 预览 / 缩略图：直接用 exec-out cat 读到内存（不写临时文件，比 pull 快），
/// 图片按 size 缩放成 JPEG。文本最多读 512 KB，原图最多 40 MB。
pub async fn preview(st: &AppState, serial: &str, path: &str, thumb: Option<u32>) -> Result<Response, String> {
    let ios = crate::ios::matches(serial);
    // 鸿蒙/iOS 设备的路径由对应后端校验
    let harmony = !ios && crate::is_harmony(st, serial).await;
    let path = if ios {
        crate::ios::files::check_path(path, false)?
    } else if harmony {
        path.to_string()
    } else {
        check_path(path, false)?
    };
    let lower = path.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    let is_img = matches!(ext, "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp");
    let limit: u64 = if is_img { 40 << 20 } else { 512 << 10 };
    // head -c 限制读取量；toybox 的 head 支持 -c
    let cmd = format!("head -c {limit} {}", sh_quote(&path));
    let data = if ios {
        crate::ios::files::read(st, serial, &path, limit as usize).await?
    } else if harmony {
        crate::harmony::files::read(st, serial, &path, limit, is_img).await?
    } else {
        adb::run_bytes(&st.cfg.adb, &["-s", serial, "exec-out", &cmd], Duration::from_secs(60)).await?
    };
    let mime = match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "json" => "application/json; charset=utf-8",
        _ => "text/plain; charset=utf-8",
    };
    let (body, mime) = match thumb.filter(|_| is_img) {
        Some(size) => match image::load_from_memory(&data) {
            Ok(img) => {
                let small = img.thumbnail(size, size);
                let mut jpg = Vec::new();
                small
                    .to_rgb8()
                    .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut std::io::Cursor::new(&mut jpg), 78))
                    .map_err(|e| e.to_string())?;
                (jpg, "image/jpeg")
            }
            Err(_) => (data, mime),
        },
        None => (data, mime),
    };
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, mime.to_string()),
            // 同一路径的缩略图在会话期间可以复用
            (axum::http::header::CACHE_CONTROL, if thumb.is_some() { "private, max-age=600".to_string() } else { "no-cache".to_string() }),
        ],
        body,
    )
        .into_response())
}

/// 下载：adb pull 到临时文件后以流的方式返回（大文件不占内存）
pub async fn download(st: &AppState, serial: &str, path: &str) -> Result<Response, String> {
    let ios = crate::ios::matches(serial);
    let harmony = !ios && crate::is_harmony(st, serial).await;
    let path = if ios {
        crate::ios::files::check_path(path, false)?
    } else if harmony {
        path.to_string()
    } else {
        check_path(path, false)?
    };
    let name = path.rsplit('/').next().unwrap_or("file").to_string();
    let tmp = st.cfg.data_dir.join("uploads");
    let _ = tokio::fs::create_dir_all(&tmp).await;
    let local = tmp.join(format!("dl-{:08x}.bin", crate::util::random_scid()));
    let local_s = local.to_string_lossy().into_owned();
    if ios {
        crate::ios::files::download(st, serial, &path, &local).await?;
    } else if harmony {
        crate::harmony::files::download(st, serial, &path, &local).await?;
    } else {
        adb::run_timeout(&st.cfg.adb, &["-s", serial, "pull", &path, &local_s], Duration::from_secs(900))
            .await
            .map_err(|e| tr!("下载失败：{e}", "Download failed: {e}"))?;
    }
    let file = tokio::fs::File::open(&local).await.map_err(|e| tr!("读取临时文件失败：{e}", "Cannot read the temporary file: {e}"))?;
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    // 流式发送；响应结束（或被中断）时由 Cleanup 删除临时文件
    struct Cleanup(Option<PathBuf>);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                tokio::spawn(async move {
                    let _ = tokio::fs::remove_file(p).await;
                });
            }
        }
    }
    let guard = Cleanup(Some(local));
    let stream = futures_util::stream::unfold(Some((file, guard)), |state| async move {
        let (mut f, guard) = state?;
        let mut buf = vec![0u8; 64 * 1024];
        use tokio::io::AsyncReadExt;
        match f.read(&mut buf).await {
            Ok(0) | Err(_) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<Vec<u8>, std::io::Error>(buf), Some((f, guard))))
            }
        }
    });
    let ascii: String = name.chars().map(|c| if c.is_ascii() && c != '"' && c != '\\' { c } else { '_' }).collect();
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (axum::http::header::CONTENT_LENGTH, len.to_string()),
            (axum::http::header::CONTENT_DISPOSITION, format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{}", crate::util::url_encode(&name))),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(check_path("", true).unwrap(), "/sdcard");
        assert!(check_path("/sdcard/DCIM/../DCIM", true).is_err(), ".. 直接拒绝");
        assert_eq!(check_path("/sdcard//DCIM/", true).unwrap(), "/sdcard/DCIM");
        assert_eq!(check_path("/storage/emulated/0/Download/", true).unwrap(), "/storage/emulated/0/Download");
        assert!(check_path("/data/local/tmp", true).is_err());
        assert!(check_path("/sdcard/../data", true).is_err());
        assert_eq!(check_path("/sdcard/a';reboot", true).unwrap(), "/sdcard/a';reboot", "单引号允许，拼进 shell 时转义");
        assert_eq!(check_path("/sdcard/a`id`", true).unwrap(), "/sdcard/a`id`", "反引号允许，拼进 shell 时在单引号内");
        assert_eq!(check_path("/sdcard/$HOME", true).unwrap(), "/sdcard/$HOME", "$ 允许");
        assert!(check_path("/sdcard/a\\b", true).is_err());
        assert!(check_path("/sdcard/a\nb", true).is_err());
        assert!(check_path("/sdcard", false).is_err(), "根目录不能删除/重命名");
        assert_eq!(check_path("/sdcard/x", false).unwrap(), "/sdcard/x");
        assert_eq!(parent_of("/sdcard/DCIM"), Some("/sdcard".into()));
        assert_eq!(parent_of("/sdcard/DCIM/Camera"), Some("/sdcard/DCIM".into()));
        assert_eq!(parent_of("/sdcard"), None);
        assert_eq!(parent_of("/storage/emulated/0"), None);
        assert!(check_name("a/b").is_err());
        assert!(check_name("..").is_err());
        assert_eq!(check_name(" 照片 ").unwrap(), "照片");
        assert_eq!(check_name("Bob's a.jpg").unwrap(), "Bob's a.jpg", "单引号允许");
    }

    #[test]
    fn shell_quoting() {
        assert_eq!(sh_quote("Bob's a.jpg"), "'Bob'\\''s a.jpg'");
        assert_eq!(sh_quote("/sdcard/照片"), "'/sdcard/照片'");
        assert_eq!(sh_quote(""), "''");
        // 引号转义后拼出的命令里不会出现未闭合的字符串
        let cmd = format!("mv {} {}", sh_quote("/sdcard/a'b"), sh_quote("/sdcard/c'd"));
        assert_eq!(cmd, "mv '/sdcard/a'\\''b' '/sdcard/c'\\''d'");
        assert_eq!(sh_quote("/sdcard/`id`$(x)"), "'/sdcard/`id`$(x)'", "$ 和反引号在单引号内不会被展开");
    }

    #[test]
    fn local_names() {
        let dir = std::env::temp_dir().join(format!("droidbridge-unique-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), b"").unwrap();
        std::fs::create_dir_all(dir.join("DCIM")).unwrap();
        assert_eq!(unique_local(&dir, "b.txt"), dir.join("b.txt"));
        assert_eq!(unique_local(&dir, "a.txt"), dir.join("a-2.txt"));
        assert_eq!(unique_local(&dir, "DCIM"), dir.join("DCIM-2"));
        assert_eq!(unique_local(&dir, ".hidden"), dir.join(".hidden"), "没有扩展名");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn save_local_reports_failures() {
        let dir = std::env::temp_dir().join(format!("droidbridge-save-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let paths = vec!["/sdcard/ok.txt".to_string(), "/sdcard/bad.bin".to_string()];
        let r = save_local(&paths, &dir, |p, dest| async move {
            if p.ends_with("bad.bin") {
                return Err("no permission".into());
            }
            tokio::fs::write(&dest, b"x").await.map_err(|e| e.to_string())
        })
        .await
        .unwrap();
        assert_eq!(r["saved"].as_array().unwrap().len(), 1);
        assert_eq!(r["saved"][0], dir.join("ok.txt").to_string_lossy().as_ref());
        assert_eq!(r["failed"][0]["path"], "/sdcard/bad.bin");
        assert_eq!(r["failed"][0]["error"], "no permission");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_dir_policy() {
        let base = std::env::temp_dir().join(format!("droidbridge-save-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let picked = base.join("picked");
        let other = base.join("other");
        std::fs::create_dir_all(&picked).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let dl = download_dir().expect("系统下载文件夹");
        // Linux / macOS 上是 ~/Downloads，不一定已经存在（CI 的机器上就没有）：先建出来再验
        if !dl.is_dir() {
            std::fs::create_dir_all(&dl).unwrap();
        }
        // 系统下载文件夹总是可以；选过的目录可以；没选过的不行
        assert!(check_save_dir(dl.to_str().unwrap(), &[]).is_ok());
        let ok = check_save_dir(picked.to_str().unwrap(), &[picked.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(ok, std::fs::canonicalize(&picked).unwrap());
        let denied = check_save_dir(other.to_str().unwrap(), &[picked.to_string_lossy().into_owned()]).unwrap_err();
        assert!(denied.contains("选择过的") || denied.contains("picked"), "{denied}");
        // 规范化后比较：带 .. 或尾部分隔符的写法也能认出选过的目录
        let odd = format!("{}{}.{}{}picked", base.display(), std::path::MAIN_SEPARATOR, std::path::MAIN_SEPARATOR, std::path::MAIN_SEPARATOR);
        assert!(check_save_dir(&odd, &[picked.to_string_lossy().into_owned()]).is_ok(), "{odd}");
        assert!(check_save_dir("", &[]).is_err());
        assert!(check_save_dir(base.join("missing").to_str().unwrap(), &[base.join("missing").to_string_lossy().into_owned()]).is_err());
        // 指向选过目录的符号链接不行（会绕到别处）；建不了符号链接的平台上跳过
        #[cfg(unix)]
        {
            let link = base.join("link");
            std::os::unix::fs::symlink(&picked, &link).unwrap();
            let e = check_save_dir(link.to_str().unwrap(), &[picked.to_string_lossy().into_owned()]).unwrap_err();
            assert!(e.contains("链接") || e.contains("link"), "{e}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn app_dirs_command() {
        let cmd = app_dirs_cmd("com.example.game");
        assert_eq!(cmd, "[ -d '/sdcard/Android/data/com.example.game' ] && echo '/sdcard/Android/data/com.example.game'; [ -d '/sdcard/Android/obb/com.example.game' ] && echo '/sdcard/Android/obb/com.example.game'; [ -d '/sdcard/Android/media/com.example.game' ] && echo '/sdcard/Android/media/com.example.game'; true");
    }

    #[test]
    fn listing() {
        let out = "directory|4096|1700000000|DCIM\r\nregular file|12345|1700000001|a.jpg\nregular empty file|0|1700000002|就是|名字 一.txt\nsymbolic link|20|1700000003|link\nstat: '.[!.]*': No such file or directory\nbroken line\n";
        let mut e = parse_list(out);
        assert_eq!(e.len(), 4);
        sort_entries(&mut e);
        assert!(e[0].dir && e[0].name == "DCIM");
        assert_eq!(e[1].name, "a.jpg");
        assert_eq!(e[1].size, 12345);
        assert_eq!(e[3].name, "就是|名字 一.txt", "名称里的 | 和空格保留");
    }
}
