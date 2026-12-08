//! 截图、录屏与相册：媒体文件的存储、列表与上传。
//!
//! 媒体保存在当前节点（界面所连接的这台 DroidBridge）的媒体目录中，
//! 默认 `<data_dir>/media`，可用 `--media-dir` 或界面“设置”修改。
//! 修改目录与“在文件管理器中显示”只允许本机请求（与 auth 中间件同一判断）。

use crate::AppState;
use axum::body::Bytes;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tower::util::ServiceExt;

type Shared = Arc<AppState>;

/// 允许的录屏 / 截图扩展名（小写）
const SHOT_EXTS: &[&str] = &["png"];
const REC_EXTS: &[&str] = &["webm", "mp4"];
const MEDIA_EXTS: &[&str] = &["png", "webm", "mp4"];

/// 超过该时长（秒）没有写入的 `.part` 视为中断，改名为正式文件恢复。
const PART_RECOVER_SECS: u64 = 120;

#[derive(Serialize)]
pub struct MediaItem {
    pub name: String,
    pub kind: &'static str, // "shot" | "rec"
    pub device: String,
    pub size: u64,
    pub time: u64,
    pub url: String,
}

/// 把设备名做安全处理：只保留字母数字、`-`、`_`、中日韩文字，其余替换为 `_`，最长 40。
pub fn sanitize_device(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || is_cjk(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.chars().count() > 40 {
        out = out.chars().take(40).collect();
    }
    if out.is_empty() {
        out.push_str("device");
    }
    out
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x4E00..=0x9FFF   // CJK 统一表意文字
        | 0x3400..=0x4DBF // 扩展 A
        | 0x3040..=0x30FF // 日文假名
        | 0xAC00..=0xD7AF // 谚文
    )
}

/// 校验媒体文件名：只接受单个文件名（不含 `/`、`\`、`..`、不以 `.` 开头），
/// 且扩展名属于允许的集合。
pub fn valid_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') || name.len() > 255 {
        return false;
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return false;
    }
    // 只有一个 "."
    if name.matches('.').count() != 1 {
        return false;
    }
    let Some(ext) = name.rsplit('.').next() else {
        return false;
    };
    MEDIA_EXTS.contains(&ext.to_ascii_lowercase().as_str())
}

/// 本地时间 `YYYYMMDD-HHMMSS`（使用本地时区）
fn local_timestamp() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

/// 媒体目录：优先命令行 `--media-dir`，其次 settings.json，最后 `<data_dir>/media`。
pub async fn media_dir(st: &AppState) -> PathBuf {
    if let Some(d) = st.media_dir_override.clone() {
        return d;
    }
    load_settings(st).await.media_dir.unwrap_or_else(|| st.cfg.data_dir.join("media"))
}

#[derive(Default, Clone)]
pub struct Settings {
    pub media_dir: Option<PathBuf>,
    /// hdc 可执行文件的路径（用于鸿蒙设备）
    pub hdc: Option<String>,
}

fn settings_path(st: &AppState) -> PathBuf {
    st.cfg.data_dir.join("settings.json")
}

/// settings.json 的完整内容（读不到或格式错误时为空对象）；其他键原样保留
pub(crate) async fn load_settings_raw(st: &AppState) -> serde_json::Map<String, serde_json::Value> {
    let p = settings_path(st);
    let raw = tokio::fs::read(&p).await.ok();
    raw.as_deref()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub(crate) async fn save_settings_raw(st: &AppState, v: serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
    let p = settings_path(st);
    if let Some(dir) = p.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    let data = serde_json::to_vec_pretty(&serde_json::Value::Object(v)).map_err(|e| e.to_string())?;
    tokio::fs::write(&p, data).await.map_err(|e| e.to_string())
}

pub async fn load_settings(st: &AppState) -> Settings {
    let v = load_settings_raw(st).await;
    let media_dir = v.get("media_dir").and_then(|d| d.as_str()).filter(|s| !s.is_empty()).map(PathBuf::from);
    let hdc = v.get("hdc").and_then(|d| d.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
    Settings { media_dir, hdc }
}

/// 保存设置；`keep_hdc` 为 true 时保留原来的 hdc 路径
async fn save_settings(st: &AppState, media_dir: PathBuf, hdc: Option<String>, keep_hdc: bool) -> Result<(), String> {
    let mut v = load_settings_raw(st).await;
    let hdc = if keep_hdc { v.get("hdc").and_then(|d| d.as_str()).filter(|s| !s.is_empty()).map(str::to_string) } else { hdc };
    v.insert("media_dir".into(), serde_json::json!(media_dir.to_string_lossy()));
    v.insert("hdc".into(), serde_json::json!(hdc));
    save_settings_raw(st, v).await
}

// ---------------------------------------------------------------- 按设备保存的投屏参数

/// 设备标识（uid 或 serial）的合法形式
fn valid_device_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
}

/// 全部设备的投屏参数：{ <设备标识>: { size, rate, fps } }
pub async fn device_quality_get_handler(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let st2 = st.clone();
    crate::local_or_peer(&st, &q, "GET", "/api/device-settings", b"", || async move {
        let v = load_settings_raw(&st2).await;
        Ok(v.get("device_quality").cloned().unwrap_or_else(|| serde_json::json!({})))
    })
    .await
}

#[derive(serde::Deserialize)]
pub struct DeviceQualityReq {
    /// 留空（None）的项表示不改；三项都没有表示清除这台设备的单独设置
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default)]
    pub rate: Option<String>,
    #[serde(default)]
    pub fps: Option<String>,
}

/// 保存（或清除）一台设备的投屏参数；需要管理权限。远程电脑上的设备写到那台电脑上
pub async fn device_quality_put_handler(
    State(st): State<Shared>,
    ident: Option<axum::Extension<crate::access::Ident>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if let Some(r) = crate::require_manage(&ident).err() {
        return r;
    }
    if !valid_device_id(&id) {
        return err_resp(StatusCode::BAD_REQUEST, &tr!("设备标识不正确", "Invalid device id"));
    }
    if let Some(r) = parse_device_quality(&body).err() {
        return r;
    }
    let st2 = st.clone();
    let b = body.clone();
    let path = format!("/api/device-settings/{}", crate::util::url_encode(&id));
    crate::local_or_peer(&st, &q, "PUT", &path, &body, || async move {
        let req: DeviceQualityReq = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
        let mut v = load_settings_raw(&st2).await;
        let mut map = v.get("device_quality").and_then(|d| d.as_object().cloned()).unwrap_or_default();
        let entry = map.get_mut(&id).and_then(|e| e.as_object_mut());
        let update = |e: &mut serde_json::Map<String, serde_json::Value>, k: &str, val: &Option<String>| {
            if let Some(s) = val {
                e.insert(k.to_string(), serde_json::json!(s));
            }
        };
        match (entry, req.size.is_none() && req.rate.is_none() && req.fps.is_none()) {
            (_, true) => {
                map.remove(&id);
            }
            (Some(e), false) => {
                update(e, "size", &req.size);
                update(e, "rate", &req.rate);
                update(e, "fps", &req.fps);
            }
            (None, false) => {
                let mut e = serde_json::Map::new();
                update(&mut e, "size", &req.size);
                update(&mut e, "rate", &req.rate);
                update(&mut e, "fps", &req.fps);
                map.insert(id.clone(), serde_json::Value::Object(e));
            }
        }
        v.insert("device_quality".into(), serde_json::Value::Object(map.clone()));
        save_settings_raw(&st2, v).await?;
        Ok(map.get(&id).cloned().unwrap_or(serde_json::Value::Null))
    })
    .await
}

/// 请求体里的参数只能是允许的选项值
fn parse_device_quality(body: &[u8]) -> Result<DeviceQualityReq, Response> {
    let req: DeviceQualityReq = serde_json::from_slice(body).map_err(|_| err_resp(StatusCode::BAD_REQUEST, &tr!("请求内容不正确", "Invalid request")))?;
    let ok = |v: &Option<String>, allowed: &[&str]| v.as_deref().map_or(true, |s| allowed.contains(&s));
    if !ok(&req.size, &["720", "1280", "1920", "0"]) || !ok(&req.rate, &["2000000", "4000000", "8000000", "16000000", "32000000"]) || !ok(&req.fps, &["30", "60", "90"]) {
        return Err(err_resp(StatusCode::BAD_REQUEST, &tr!("投屏参数不正确", "Invalid picture settings")));
    }
    Ok(req)
}



/// 解析安全的文件名（校验目录穿越），并返回其在媒体目录中的绝对路径。
async fn resolve_path(st: &AppState, name: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err(tr!("无效的文件名", "Invalid file name"));
    }
    let dir = media_dir(st).await;
    let p = dir.join(name);
    let canon_dir = tokio::fs::canonicalize(&dir).await.unwrap_or_else(|_| dir.clone());
    let canon = tokio::fs::canonicalize(&p).await.unwrap_or_else(|_| p.clone());
    if !canon.starts_with(&canon_dir) {
        return Err(tr!("无效的文件名", "Invalid file name"));
    }
    Ok(p)
}

/// 根据扩展名确定 kind
fn kind_of(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if SHOT_EXTS.contains(&ext.as_str()) {
        "shot"
    } else if REC_EXTS.contains(&ext.as_str()) {
        "rec"
    } else {
        "shot"
    }
}

fn content_type(name: &str) -> &'static str {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "webm" => "video/webm",
        "mp4" => "video/mp4",
        _ => "application/octet-stream",
    }
}

fn file_time(p: &FsPath) -> u64 {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 从文件名提取设备名（去掉后缀与时间戳部分）
fn device_of(name: &str) -> String {
    let stem = &name[..name.rfind('.').unwrap_or(name.len())];
    match stem.rfind('_') {
        Some(i) => stem[..i].to_string(),
        None => stem.to_string(),
    }
}

// ---------------------------------------------------------------- 处理函数

/// 列出媒体目录中的文件（按时间倒序，忽略 .part 与其他扩展名）
pub async fn list(st: &AppState) -> Result<serde_json::Value, String> {
    let dir = media_dir(st).await;
    let _ = tokio::fs::create_dir_all(&dir).await;
    let mut items: Vec<MediaItem> = Vec::new();
    let mut rd = tokio::fs::read_dir(&dir).await.map_err(|e| e.to_string())?;
    while let Ok(Some(entry)) = rd.next_entry().await {
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        if !valid_name(&name) {
            continue;
        }
        let Ok(meta) = entry.metadata().await else { continue };
        if !meta.is_file() {
            continue;
        }
        items.push(MediaItem {
            kind: kind_of(&name),
            device: device_of(&name),
            size: meta.len(),
            time: file_time(&entry.path()),
            url: format!("/api/media/file/{}", crate::util::url_encode(&name)),
            name,
        });
    }
    items.sort_by_key(|a| std::cmp::Reverse(a.time));
    Ok(serde_json::json!({
        "dir": dir.to_string_lossy(),
        "items": items,
    }))
}

/// 保存一张截图（PNG）。返回 MediaItem。
pub async fn save_shot(st: &AppState, device: &str, data: &[u8]) -> Result<MediaItem, String> {
    if data.is_empty() {
        return Err(tr!("文件为空", "File is empty"));
    }
    let dir = media_dir(st).await;
    let _ = tokio::fs::create_dir_all(&dir).await;
    let dev = sanitize_device(device);
    let (name, path) = unique_path(&dir, &dev, "png").await;
    tokio::fs::write(&path, data).await.map_err(|e| e.to_string())?;
    crate::plugins::on_media_saved(st, &name);
    Ok(item_for(&name, &path))
}

/// 创建录屏 `.part` 文件，返回 id（即 base 文件名）。
pub async fn rec_start(st: &AppState, device: &str, ext: &str) -> Result<String, String> {
    if !REC_EXTS.contains(&ext) {
        return Err(tr!("不支持的录屏格式", "Unsupported recording format"));
    }
    let dir = media_dir(st).await;
    let _ = tokio::fs::create_dir_all(&dir).await;
    let dev = sanitize_device(device);
    let (name, path) = unique_path(&dir, &dev, ext).await;
    let part = path.with_file_name(format!("{name}.part"));
    tokio::fs::write(&part, &[]).await.map_err(|e| e.to_string())?;
    Ok(name)
}

/// 追加一块录屏数据。seq 从 0 开始，必须连续。
pub async fn rec_chunk(st: &AppState, id: &str, seq: u64, data: &[u8]) -> Result<(), String> {
    if !valid_name(id) {
        return Err(tr!("无效的文件名", "Invalid file name"));
    }
    let dir = media_dir(st).await;
    let part = dir.join(format!("{id}.part"));
    let count_path = dir.join(format!("{id}.part.seq"));
    let next = read_seq(&count_path).await;
    if seq != next {
        return Err("seq".to_string());
    }
    use tokio::io::AsyncWriteExt;
    let mut f = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&part)
        .await
        .map_err(|e| e.to_string())?;
    f.write_all(data).await.map_err(|e| e.to_string())?;
    write_seq(&count_path, seq + 1).await;
    Ok(())
}

async fn read_seq(p: &FsPath) -> u64 {
    tokio::fs::read_to_string(p)
        .await
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

async fn write_seq(p: &FsPath, v: u64) {
    let _ = tokio::fs::write(p, v.to_string()).await;
}

/// 结束录屏：把 `.part` 改名为正式文件，返回 item。
pub async fn rec_finish(st: &AppState, id: &str) -> Result<MediaItem, String> {
    if !valid_name(id) {
        return Err(tr!("无效的文件名", "Invalid file name"));
    }
    let dir = media_dir(st).await;
    let part = dir.join(format!("{id}.part"));
    let final_path = dir.join(id);
    tokio::fs::rename(&part, &final_path).await.map_err(|e| e.to_string())?;
    let count_path = dir.join(format!("{id}.part.seq"));
    let _ = tokio::fs::remove_file(&count_path).await;
    crate::plugins::on_media_saved(st, id);
    Ok(item_for(id, &final_path))
}

/// 放弃录屏并删除。
pub async fn rec_abort(st: &AppState, id: &str) -> Result<(), String> {
    if !valid_name(id) {
        return Err(tr!("无效的文件名", "Invalid file name"));
    }
    let dir = media_dir(st).await;
    let _ = tokio::fs::remove_file(dir.join(format!("{id}.part"))).await;
    let _ = tokio::fs::remove_file(dir.join(format!("{id}.part.seq"))).await;
    Ok(())
}

/** 删除一个媒体文件。 */
pub async fn delete(st: &AppState, name: &str) -> Result<(), String> {
    let p = resolve_path(st, name).await?;
    tokio::fs::remove_file(&p).await.map_err(|e| e.to_string())
}

/// 批量删除媒体文件：逐个删除，返回删不掉的文件及原因
pub async fn delete_many(st: &AppState, names: &[String]) -> serde_json::Value {
    let mut failed = Vec::new();
    for name in names {
        if let Err(e) = delete(st, name).await {
            failed.push(serde_json::json!({ "name": name, "error": e }));
        }
    }
    serde_json::json!({ "ok": failed.is_empty(), "failed": failed })
}

/// 在系统文件管理器中打开并选中文件（仅本机调用方使用）。
async fn reveal(st: &AppState, name: &str) -> Result<(), String> {
    let p = resolve_path(st, name).await?;
    reveal_path(&p.to_string_lossy())
}

/// 用系统文件管理器打开 p 所在的文件夹并选中它（Linux 只能打开所在目录）
pub fn reveal_path(p: &str) -> Result<(), String> {
    let res = if cfg!(windows) {
        std::process::Command::new("explorer").arg("/select,").arg(p).spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg("-R").arg(p).spawn()
    } else {
        let dir = std::path::Path::new(p).parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_else(|| p.to_string());
        std::process::Command::new("xdg-open").arg(dir).spawn()
    };
    match res {
        Ok(_) => Ok(()),
        Err(e) => Err(tr!("无法打开文件管理器：{e}", "Cannot open file manager: {e}")),
    }
}

/// 弹出系统的“选择文件夹”对话框，返回选中的目录；取消时返回 None（仅本机）。
/// Linux 需要 zenity 或 kdialog；都没有时提示改为手动填写路径
pub async fn pick_folder() -> Result<Option<PathBuf>, String> {
    tokio::task::spawn_blocking(|| {
        use std::process::Stdio;
        #[cfg(windows)]
        use std::os::windows::process::CommandExt;
        let mut cmd = pick_folder_command()?;
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        cmd.stdout(Stdio::piped()).stderr(Stdio::null());
        let out = cmd.output().map_err(|e| tr!("无法打开文件夹选择对话框：{e}", "Cannot open the folder picker: {e}"))?;
        // Windows 的对话框输出 base64（中文路径不受控制台编码影响）；macOS 的 POSIX path 以 / 结尾
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        #[cfg(windows)]
        let s = {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD
                .decode(&raw)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        #[cfg(not(windows))]
        let s = raw.trim_end_matches('/').to_string();
        Ok((!s.is_empty()).then(|| PathBuf::from(s)))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(windows)]
fn pick_folder_command() -> Result<std::process::Command, String> {
    let mut c = std::process::Command::new("powershell");
    c.args([
        "-NoProfile", "-STA", "-Command",
        "Add-Type -AssemblyName System.Windows.Forms; $f = New-Object System.Windows.Forms.FolderBrowserDialog; if ($f.ShowDialog() -eq 'OK') { [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($f.SelectedPath)) }",
    ]);
    Ok(c)
}

#[cfg(target_os = "macos")]
fn pick_folder_command() -> Result<std::process::Command, String> {
    let mut c = std::process::Command::new("osascript");
    c.args(["-e", "POSIX path of (choose folder)"]);
    Ok(c)
}

/// Linux：zenity 或 kdialog；都没有时提示改为手动填写路径
#[cfg(not(any(windows, target_os = "macos")))]
fn pick_folder_command() -> Result<std::process::Command, String> {
    let on_path = |bin: &str| std::env::var_os("PATH").map(|p| std::env::split_paths(&p).any(|d| d.join(bin).exists())).unwrap_or(false);
    if on_path("zenity") {
        let mut c = std::process::Command::new("zenity");
        c.args(["--file-selection", "--directory"]);
        return Ok(c);
    }
    if on_path("kdialog") {
        let mut c = std::process::Command::new("kdialog");
        c.args(["--getexistingdirectory", &std::env::var("HOME").unwrap_or_default()]);
        return Ok(c);
    }
    Err(tr!("这个系统没有可用的文件夹选择对话框，请直接填写路径", "No folder picker is available on this system; enter the path directly"))
}

/// 把媒体文件放到系统剪贴板（文件形式，仅本机），之后可在飞书、微信等应用里直接粘贴发送。
pub async fn copy(st: &AppState, name: &str) -> Result<(), String> {
    copy_many(st, &[name.to_string()]).await
}

/// 把多个媒体文件放到系统剪贴板（文件形式，仅本机）
pub async fn copy_many(st: &AppState, names: &[String]) -> Result<(), String> {
    let mut paths = Vec::new();
    for name in names {
        let p = resolve_path(st, name).await?;
        if tokio::fs::metadata(&p).await.is_err() {
            return Err(tr!("文件不存在", "File not found"));
        }
        paths.push(tokio::fs::canonicalize(&p).await.unwrap_or(p));
    }
    if paths.is_empty() {
        return Err(tr!("没有选择文件", "Nothing selected"));
    }
    tokio::task::spawn_blocking(move || copy_files_blocking(&paths))
        .await
        .map_err(|e| e.to_string())?
}

/// 把 PNG 字节解码为 Windows `CF_DIB`（40 字节 `BITMAPINFOHEADER` + 24 位自底向上 BGR 像素，每行 4 字节对齐）。
/// 用于让 Excel、Word、画图等只认位图格式的应用也能直接 Ctrl+V 粘贴截图。
#[cfg(any(windows, test))]
fn png_to_dib(png_bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)
        .ok()?
        .to_rgb8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let row_bytes = (w as usize).checked_mul(3)?;
    let stride = (row_bytes + 3) & !3;
    let image_size = stride.checked_mul(h as usize)?;
    let image_size_u32 = u32::try_from(image_size).ok()?;
    let w_i32 = i32::try_from(w).ok()?;
    let h_i32 = i32::try_from(h).ok()?;

    let mut dib = Vec::with_capacity(40 + image_size);
    // BITMAPINFOHEADER (40 bytes)
    dib.extend_from_slice(&40u32.to_le_bytes());          // biSize
    dib.extend_from_slice(&w_i32.to_le_bytes());          // biWidth
    dib.extend_from_slice(&h_i32.to_le_bytes());          // biHeight (>0 表示自底向上)
    dib.extend_from_slice(&1u16.to_le_bytes());           // biPlanes
    dib.extend_from_slice(&24u16.to_le_bytes());          // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes());           // biCompression = BI_RGB
    dib.extend_from_slice(&image_size_u32.to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes());           // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes());           // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes());           // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes());           // biClrImportant

    let pad = stride - row_bytes;
    let raw = img.as_raw();
    for y in (0..h as usize).rev() {
        let row = &raw[y * row_bytes..(y + 1) * row_bytes];
        for px in row.chunks_exact(3) {
            dib.push(px[2]); // B
            dib.push(px[1]); // G
            dib.push(px[0]); // R
        }
        dib.resize(dib.len() + pad, 0);
    }
    Some(dib)
}

/// Windows：单张 PNG 截图直接写入图片数据（CF_DIB + PNG），不附带 CF_HDROP，
/// 避免 Excel / WPS 等表格软件优先识别 CF_HDROP 而把截图粘贴成一串文件路径；
/// 微信 / 飞书 / Word / 画图 / 浏览器等均可直接粘贴 CF_DIB / PNG 图片。
/// 录屏文件或多选文件时仍写 CF_HDROP（和资源管理器里“复制”文件一样）。
#[cfg(windows)]
fn copy_files_blocking(paths: &[PathBuf]) -> Result<(), String> {
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT};
    use windows_sys::Win32::UI::Shell::DROPFILES;
    const CF_DIB: u32 = 8;
    const CF_HDROP: u32 = 15;
    const DROPEFFECT_COPY: u32 = 1;

    // 在占用剪贴板前先读取并解码单张 PNG，避免长时间锁住系统剪贴板
    let image_data: Option<(Vec<u8>, Vec<u8>)> = match paths {
        [p] if p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("png")) => {
            match std::fs::read(p) {
                Ok(png) => match png_to_dib(&png) {
                    Some(dib) => Some((png, dib)),
                    None => {
                        tracing::warn!("clipboard: failed to decode PNG to DIB: {}", p.display());
                        None
                    }
                },
                Err(e) => {
                    tracing::warn!("clipboard: failed to read PNG {}: {e}", p.display());
                    None
                }
            }
        }
        _ => None,
    };

    let fail = |what: &str| {
        let e = std::io::Error::last_os_error();
        tr!("无法复制到剪贴板（{what}）：{e}", "Cannot copy to clipboard ({what}): {e}")
    };

    unsafe fn set_bytes(fmt: u32, label: &str, data: &[u8]) -> bool {
        if fmt == 0 {
            tracing::warn!("clipboard: failed to register format {label}: {}", std::io::Error::last_os_error());
            return false;
        }
        if data.is_empty() {
            return false;
        }
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, data.len());
            if h.is_null() {
                tracing::warn!("clipboard: GlobalAlloc failed for {label}: {}", std::io::Error::last_os_error());
                return false;
            }
            let ptr = GlobalLock(h) as *mut u8;
            if ptr.is_null() {
                tracing::warn!("clipboard: GlobalLock failed for {label}: {}", std::io::Error::last_os_error());
                GlobalFree(h);
                return false;
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            GlobalUnlock(h);
            if SetClipboardData(fmt, h).is_null() {
                tracing::warn!("clipboard: SetClipboardData failed for {label}: {}", std::io::Error::last_os_error());
                GlobalFree(h);
                return false;
            }
            true
        }
    }

    unsafe fn open_clipboard_retry() -> bool {
        // 剪贴板可能正被别的程序占用，稍等重试
        for _ in 0..20 {
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        false
    }

    // 单张 PNG 截图：仅写入图片数据（CF_DIB + PNG），不写 CF_HDROP
    if let Some((png, dib)) = &image_data {
        unsafe {
            if !open_clipboard_retry() {
                return Err(fail("OpenClipboard"));
            }
            EmptyClipboard();
            let dib_ok = set_bytes(CF_DIB, "CF_DIB", dib);
            let png_name: Vec<u16> = "PNG\0".encode_utf16().collect();
            let png_fmt = RegisterClipboardFormatW(png_name.as_ptr());
            let png_ok = set_bytes(png_fmt, "PNG", png);
            CloseClipboard();
            if !dib_ok && !png_ok {
                return Err(fail("SetClipboardData"));
            }
        }
        return Ok(());
    }

    // canonicalize 在 Windows 上返回 \\?\ 前缀，粘贴目标不一定认
    let plain = |p: &FsPath| {
        let mut path = p.to_string_lossy().to_string();
        if let Some(s) = path.strip_prefix(r"\\?\UNC\") {
            path = format!(r"\\{s}");
        } else if let Some(s) = path.strip_prefix(r"\\?\") {
            path = s.to_string();
        }
        path
    };
    // 文件列表：每个路径以 0 结尾，整个列表再以 0 结尾
    let mut wide: Vec<u16> = Vec::new();
    for p in paths {
        wide.extend(plain(p).encode_utf16());
        wide.push(0);
    }
    wide.push(0);

    unsafe {
        let head = std::mem::size_of::<DROPFILES>();
        let size = head + wide.len() * 2;
        let h = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, size);
        if h.is_null() {
            return Err(fail("GlobalAlloc"));
        }
        let ptr = GlobalLock(h) as *mut u8;
        if ptr.is_null() {
            GlobalFree(h);
            return Err(fail("GlobalLock"));
        }
        let df = ptr as *mut DROPFILES;
        (*df).pFiles = head as u32;
        (*df).fWide = 1;
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr.add(head), wide.len() * 2);
        GlobalUnlock(h);

        if !open_clipboard_retry() {
            GlobalFree(h);
            return Err(fail("OpenClipboard"));
        }
        EmptyClipboard();
        if SetClipboardData(CF_HDROP, h).is_null() {
            let e = fail("SetClipboardData");
            CloseClipboard();
            GlobalFree(h);
            return Err(e);
        }
        // 告诉资源管理器这是“复制”而不是“剪切”
        let name: Vec<u16> = "Preferred DropEffect\0".encode_utf16().collect();
        let fmt = RegisterClipboardFormatW(name.as_ptr());
        set_bytes(fmt, "Preferred DropEffect", &DROPEFFECT_COPY.to_le_bytes());
        CloseClipboard();
    }
    Ok(())
}

/// macOS / Linux：交给系统自带的命令。
#[cfg(not(windows))]
fn copy_files_blocking(paths: &[PathBuf]) -> Result<(), String> {
    use std::process::{Command, Stdio};
    #[cfg(target_os = "macos")]
    let (mut cmd, input) = {
        let mut c = Command::new("osascript");
        // 单张 PNG 仅写入图片数据（public.png），避免 Excel 等表格软件因同时存在 file-url 而粘贴成文件路径
        c.args([
            "-l",
            "JavaScript",
            "-e",
            "function run(a){ObjC.import('AppKit');var pb=$.NSPasteboard.generalPasteboard;pb.clearContents;if(a.length===1&&/\\.png$/i.test(a[0])){var d=$.NSData.dataWithContentsOfFile(a[0]);if(d){pb.setDataForType(d,'public.png');return;}}pb.writeObjects(a.map(function(x){return $.NSURL.fileURLWithPath(x)}));}",
        ]);
        for p in paths {
            c.arg(p.to_string_lossy().to_string());
        }
        (c, None::<Vec<u8>>)
    };
    #[cfg(not(target_os = "macos"))]
    let (mut cmd, input) = {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let single_png = match paths {
            [p] if p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("png")) => {
                std::fs::read(p).ok()
            }
            _ => None,
        };
        let mut c = if wayland { Command::new("wl-copy") } else { Command::new("xclip") };
        if let Some(png) = single_png {
            if wayland {
                c.args(["--type", "image/png"]);
            } else {
                c.args(["-selection", "clipboard", "-t", "image/png", "-i"]);
            }
            (c, Some(png))
        } else {
            if wayland {
                c.args(["--type", "text/uri-list"]);
            } else {
                c.args(["-selection", "clipboard", "-t", "text/uri-list", "-i"]);
            }
            let list = paths
                .iter()
                .map(|p| format!("file://{}\r\n", crate::util::url_encode(&p.to_string_lossy()).replace("%2F", "/")))
                .collect::<String>();
            (c, Some(list.into_bytes()))
        }
    };
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = cmd
        .spawn()
        .map_err(|e| tr!("无法复制到剪贴板：{e}", "Cannot copy to clipboard: {e}"))?;
    if let (Some(bytes), Some(mut si)) = (input, child.stdin.take()) {
        use std::io::Write;
        let _ = si.write_all(&bytes);
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(tr!("无法复制到剪贴板：{err}", "Cannot copy to clipboard: {err}"))
    }
}

/// 打开媒体目录本身（仅本机）。
pub async fn reveal_dir(st: &AppState) -> Result<(), String> {
    let dir = media_dir(st).await;
    let _ = tokio::fs::create_dir_all(&dir).await;
    let d = dir.to_string_lossy().to_string();
    let res = if cfg!(windows) {
        std::process::Command::new("explorer").arg(&d).spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(&d).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(&d).spawn()
    };
    match res {
        Ok(_) => Ok(()),
        Err(e) => Err(tr!("无法打开文件管理器：{e}", "Cannot open file manager: {e}")),
    }
}

fn item_for(name: &str, path: &FsPath) -> MediaItem {
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    MediaItem {
        kind: kind_of(name),
        device: device_of(name),
        size,
        time: file_time(path),
        url: format!("/api/media/file/{}", crate::util::url_encode(name)),
        name: name.to_string(),
    }
}

/// 返回一个不冲突的文件路径与名字（同名时追加 `-2`、`-3`）。
/// 同时检查正式文件与 `.part`（同一秒内可能已经开始了一次同名录屏）。
async fn unique_path(dir: &FsPath, device: &str, ext: &str) -> (String, PathBuf) {
    let stem = format!("{device}_{}", local_timestamp());
    let mut name = format!("{stem}.{ext}");
    let mut n = 2;
    loop {
        let p = dir.join(&name);
        let part = dir.join(format!("{name}.part"));
        if tokio::fs::metadata(&p).await.is_err() && tokio::fs::metadata(&part).await.is_err() {
            break;
        }
        name = format!("{stem}-{n}.{ext}");
        n += 1;
    }
    (name.clone(), dir.join(&name))
}

/// 把超过 2 分钟没有写入的 `.part` 改名为正式文件（恢复中断的录屏），
/// 并删除对应的 `.part.seq`。截断后的分段 mp4 / webm 仍可播放。
pub async fn recover_stale_parts(st: &AppState) {
    let dir = media_dir(st).await;
    let Ok(mut rd) = tokio::fs::read_dir(&dir).await else { return };
    while let Ok(Some(entry)) = rd.next_entry().await {
        let Some(name) = entry.file_name().to_str().map(String::from) else { continue };
        let path = entry.path();
        // 只处理 .part 文件；.part.seq 在对应的 .part 被恢复/删除时一并处理
        if !name.ends_with(".part") {
            continue;
        }
        let Ok(meta) = entry.metadata().await else { continue };
        let Ok(modified) = meta.modified() else { continue };
        let Ok(d) = SystemTime::now().duration_since(modified) else { continue };
        if d.as_secs() <= PART_RECOVER_SECS {
            continue;
        }
        // 去掉 .part 后缀得到正式文件名
        let id = &name[..name.len() - ".part".len()];
        if !valid_name(id) {
            // 非法文件名：无法恢复，直接删除残留的 .part 与 sidecar
            let _ = tokio::fs::remove_file(&path).await;
            let _ = tokio::fs::remove_file(dir.join(format!("{id}.part.seq"))).await;
            continue;
        }
        // 0 字节：开始录屏后一块数据都没传上来，无法播放，直接删除（连同 sidecar）
        if meta.len() == 0 {
            let _ = tokio::fs::remove_file(&path).await;
            let _ = tokio::fs::remove_file(dir.join(format!("{id}.part.seq"))).await;
            continue;
        }
        let final_path = dir.join(id);
        // 若同名正式文件已存在（理论上不会），删除这个残留的 .part
        if tokio::fs::metadata(&final_path).await.is_ok() {
            let _ = tokio::fs::remove_file(&path).await;
        } else if let Err(e) = tokio::fs::rename(&path, &final_path).await {
            tracing::warn!("failed to recover {name}: {e}");
        }
        let _ = tokio::fs::remove_file(dir.join(format!("{id}.part.seq"))).await;
    }
}

/// 后台任务：启动时先执行一次，之后每 60 秒扫描一次，恢复中断的录屏。
pub async fn recover_parts_loop(st: Shared) {
    loop {
        recover_stale_parts(&st).await;
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    }
}

// ---------------------------------------------------------------- HTTP 处理函数（注册到 router）

pub async fn media_list_handler(State(st): State<Shared>) -> Response {
    match list(&st).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub async fn media_shot_handler(
    State(st): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let device = q.get("device").map(String::as_str).unwrap_or("");
    match save_shot(&st, device, &body).await {
        Ok(item) => Json(serde_json::json!(item)).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, &e),
    }
}

pub async fn media_rec_start_handler(
    State(st): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let device = q.get("device").map(String::as_str).unwrap_or("");
    let ext = q.get("ext").map(String::as_str).unwrap_or("webm");
    match rec_start(&st, device, ext).await {
        Ok(id) => Json(serde_json::json!({ "id": id })).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, &e),
    }
}

pub async fn media_rec_chunk_handler(
    State(st): State<Shared>,
    Path((id,)): Path<(String,)>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let seq: u64 = q.get("seq").and_then(|s| s.parse().ok()).unwrap_or(0);
    match rec_chunk(&st, &id, seq, &body).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) if e == "seq" => err_resp(
            StatusCode::CONFLICT,
            &tr!("分块序号不连续", "Chunk sequence out of order"),
        ),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, &e),
    }
}

pub async fn media_rec_finish_handler(
    State(st): State<Shared>,
    Path((id,)): Path<(String,)>,
) -> Response {
    match rec_finish(&st, &id).await {
        Ok(item) => Json(serde_json::json!(item)).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, &e),
    }
}

pub async fn media_rec_abort_handler(
    State(st): State<Shared>,
    Path((id,)): Path<(String,)>,
) -> Response {
    match rec_abort(&st, &id).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, &e),
    }
}

pub async fn media_delete_handler(
    State(st): State<Shared>,
    Path((name,)): Path<(String,)>,
) -> Response {
    match delete(&st, &name).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, &e),
    }
}

/// 批量删除：body {"names":[...]}，返回删不掉的文件 {"ok":bool,"failed":[{"name","error"}]}
pub async fn media_delete_many_handler(State(st): State<Shared>, body: Bytes) -> Response {
    let req: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err_resp(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    let names: Vec<String> = req.get("names").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|n| n.as_str().map(String::from)).collect()).unwrap_or_default();
    if names.is_empty() {
        return err_resp(StatusCode::BAD_REQUEST, &tr!("没有选择文件", "Nothing selected"));
    }
    Json(delete_many(&st, &names).await).into_response()
}

pub async fn media_copy_handler(
    State(st): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !crate::is_local_request(&st, &headers, Some(addr.ip()), &q) {
        return err_resp(
            StatusCode::FORBIDDEN,
            &tr!("仅本机可执行此操作", "Only local requests can do this"),
        );
    }
    // 一个文件：?name=；多个文件：body {"names":[...]}
    let mut names: Vec<String> = q.get("name").map(String::as_str).filter(|s| !s.is_empty()).map(String::from).into_iter().collect();
    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&body) {
        if let Some(a) = v.get("names").and_then(|n| n.as_array()) {
            names = a.iter().filter_map(|n| n.as_str().map(String::from)).collect();
        }
    }
    if names.is_empty() {
        return err_resp(StatusCode::BAD_REQUEST, &tr!("没有选择文件", "Nothing selected"));
    }
    match copy_many(&st, &names).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, &e),
    }
}

pub async fn media_reveal_handler(
    State(st): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !crate::is_local_request(&st, &headers, Some(addr.ip()), &q) {
        return err_resp(
            StatusCode::FORBIDDEN,
            &tr!("仅本机可执行此操作", "Only local requests can do this"),
        );
    }
    let name = q.get("name").map(String::as_str).filter(|s| !s.is_empty());
    let result = match name {
        Some(n) => reveal(&st, n).await,
        None => reveal_dir(&st).await,
    };
    match result {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(e) => err_resp(StatusCode::BAD_REQUEST, &e),
    }
}

pub async fn media_file_handler(
    State(st): State<Shared>,
    Path((name,)): Path<(String,)>,
    req: axum::extract::Request,
) -> Response {
    match resolve_path(&st, &name).await {
        Ok(p) => {
            let ct = content_type(&name);
            match tower_http::services::ServeFile::new(&p).oneshot(req).await {
                Ok(resp) => {
                    let (mut parts, body) = resp.into_parts();
                    parts.headers.insert(header::CONTENT_TYPE, ct.parse().unwrap());
                    parts.headers.insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
                    Response::from_parts(parts, axum::body::Body::new(body))
                }
                Err(_) => err_resp(StatusCode::NOT_FOUND, &tr!("文件不存在", "File not found")),
            }
        }
        Err(e) => err_resp(StatusCode::BAD_REQUEST, &e),
    }
}

// ---------------------------------------------------------------- settings

pub async fn settings_get_handler(State(st): State<Shared>) -> Response {
    let dir = media_dir(&st).await;
    let hdc = load_settings(&st).await.hdc;
    Json(serde_json::json!({ "media_dir": dir.to_string_lossy(), "hdc": hdc })).into_response()
}

#[derive(serde::Deserialize)]
pub struct SettingsReq {
    pub media_dir: String,
    /// hdc 路径：不传表示不改，传空字符串表示清除
    #[serde(default)]
    pub hdc: Option<String>,
}

pub async fn settings_put_handler(
    State(st): State<Shared>,
    Query(q): Query<HashMap<String, String>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(body): Json<SettingsReq>,
) -> Response {
    if !crate::is_local_request(&st, &headers, Some(addr.ip()), &q) {
        return err_resp(
            StatusCode::FORBIDDEN,
            &tr!("仅本机可执行此操作", "Only local requests can do this"),
        );
    }
    if body.media_dir.trim().is_empty() {
        return err_resp(StatusCode::BAD_REQUEST, &tr!("目录不能为空", "Directory cannot be empty"));
    }
    let dir = PathBuf::from(body.media_dir.trim());
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return err_resp(StatusCode::BAD_REQUEST, &tr!("无法创建目录：{e}", "Cannot create directory: {e}"));
    }
    let (hdc, keep_hdc) = match body.hdc.as_deref().map(str::trim) {
        Some(s) if s.is_empty() => (None, false),
        Some(s) => (Some(s.to_string()), false),
        None => (None, true),
    };
    match save_settings(&st, dir.clone(), hdc, keep_hdc).await {
        Ok(()) => {
            crate::hdc::refresh();
            crate::invalidate_devices();
            Json(serde_json::json!({ "ok": true, "media_dir": dir.to_string_lossy() })).into_response()
        }
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

fn err_resp(code: StatusCode, msg: &str) -> Response {
    (code, Json(serde_json::json!({ "error": msg }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize() {
        assert_eq!(sanitize_device("Pixel 7"), "Pixel_7");
        assert_eq!(sanitize_device("中文设备-01"), "中文设备-01");
        assert_eq!(sanitize_device(""), "device");
        let long = "x".repeat(100);
        assert_eq!(sanitize_device(&long), "x".repeat(40));
        assert_eq!(sanitize_device("a/b\\c"), "a_b_c");
    }

    #[test]
    fn name_validation() {
        assert!(valid_name("dev_20260101-120000.png"));
        assert!(valid_name("dev_20260101-120000.webm"));
        assert!(valid_name("dev_20260101-120000.mp4"));
        assert!(!valid_name(""));
        assert!(!valid_name(".hidden.png"));
        assert!(!valid_name("a/b.png"));
        assert!(!valid_name("a\\b.png"));
        assert!(!valid_name("..png"));
        assert!(!valid_name("a..b.png"));
        assert!(!valid_name("a.txt"));
        assert!(!valid_name("a.png.exe"));
        assert!(!valid_name("a.b.png"));
    }

    #[test]
    fn device_extraction() {
        assert_eq!(device_of("Pixel_7_20260101-120000.png"), "Pixel_7");
        assert_eq!(device_of("中文-01_20260101-120000.webm"), "中文-01");
    }

    #[test]
    fn timestamp_format() {
        let ts = local_timestamp();
        assert_eq!(ts.len(), 15, "格式应为 YYYYMMDD-HHMMSS，实际：{ts}");
        assert_eq!(ts.chars().nth(8), Some('-'));
        assert!(ts.chars().all(|c| c.is_ascii_digit() || c == '-'));
    }

    fn test_state(dir: &std::path::Path) -> Arc<crate::AppState> {
        let cfg = crate::Config {
            bind: "127.0.0.1".into(),
            port: 0,
            https_port: 0,
            token: None,
            name: "test".into(),
            adb: std::path::PathBuf::from("adb"),
            data_dir: dir.to_path_buf(),
            server_jar: std::path::PathBuf::new(),
            discovery: false,
            media_dir: None,
            open: false,
            allow_hosts: vec![],
            no_plugins: true,
        };
        Arc::new(crate::AppState {
            peers: crate::peers::PeerStore::load(dir.join("peers.json")),
            jobs: std::sync::Mutex::new(std::collections::HashMap::new()),
            discovery: crate::discovery::Discovery::new(),
            wireless: crate::wireless::Wireless::load(dir.join("wireless.json")),
            uids: std::sync::Mutex::new(std::collections::HashMap::new()),
            media_dir_override: None,
            agent: crate::agent::AgentState::default(),
            access: crate::access::Access::load(dir, vec![], &[]),
            plugins: crate::plugins::Plugins::new(dir),
            mirrors: crate::scrcpy::Mirrors::default(),
            logs: crate::logcat::Hub::default(),
            links: std::sync::Arc::new(crate::link::Manager::new(std::sync::Arc::new(crate::link::Tailcat::default()))),
            cfg,
        })
    }

    #[tokio::test]
    async fn shot_list_delete_flow() {
        let dir = std::env::temp_dir().join(format!("droidbridge-media-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = test_state(&dir);

        // 保存截图
        let item = save_shot(&st, "Pixel 7", b"\x89PNG fake").await.unwrap();
        assert_eq!(item.kind, "shot");
        assert_eq!(item.device, "Pixel_7");
        assert!(item.name.ends_with(".png"));

        // 列表包含它
        let l1 = list(&st).await.unwrap();
        let items = l1["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], item.name);

        // 文件名校验：拒绝穿越
        assert!(resolve_path(&st, "../evil.png").await.is_err());
        assert!(resolve_path(&st, "a/b.png").await.is_err());
        assert!(resolve_path(&st, "..\\evil.png").await.is_err());

        // 删除
        delete(&st, &item.name).await.unwrap();
        let l2 = list(&st).await.unwrap();
        assert_eq!(l2["items"].as_array().unwrap().len(), 0);

        // 批量删除：删不掉的（不存在的）文件列在 failed 里，其余照常删除
        let a = save_shot(&st, "Pixel 7", b"\x89PNG a").await.unwrap();
        let b = save_shot(&st, "Pixel 7", b"\x89PNG b").await.unwrap();
        let r = delete_many(&st, &[a.name.clone(), "missing.png".into(), b.name.clone()]).await;
        assert_eq!(r["ok"], false);
        let failed = r["failed"].as_array().unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0]["name"], "missing.png");
        assert!(list(&st).await.unwrap()["items"].as_array().unwrap().is_empty());
        assert_eq!(delete_many(&st, &[]).await["ok"], true);
        // 批量删除不会越过媒体目录：穿越、子目录、非法名字都删不到别处
        let outside = dir.join("outside.png");
        tokio::fs::write(&outside, b"x").await.unwrap();
        let r = delete_many(&st, &["../outside.png".into(), "sub/x.png".into(), "..\\outside.png".into()]).await;
        assert_eq!(r["ok"], false);
        assert_eq!(r["failed"].as_array().unwrap().len(), 3);
        assert!(tokio::fs::metadata(&outside).await.is_ok(), "媒体目录外的文件不能被删");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rec_flow_and_seq_conflict() {
        let dir = std::env::temp_dir().join(format!("droidbridge-rec-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = test_state(&dir);

        let id = rec_start(&st, "Pixel 7", "webm").await.unwrap();
        assert!(id.ends_with(".webm"));
        // seq 0 和 1 连续上传
        rec_chunk(&st, &id, 0, b"chunk0").await.unwrap();
        rec_chunk(&st, &id, 1, b"chunk1").await.unwrap();
        // 不连续的 seq 返回错误
        assert!(rec_chunk(&st, &id, 3, b"bad").await.is_err());
        // 完成
        let item = rec_finish(&st, &id).await.unwrap();
        assert_eq!(item.kind, "rec");
        assert_eq!(item.name, id);
        // .part 已改名，无残留
        assert!(list(&st).await.unwrap()["items"].as_array().unwrap().iter().any(|i| i["name"] == id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recover_stale_part_renames() {
        let dir = std::env::temp_dir().join(format!("droidbridge-recover-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = test_state(&dir);

        let id = "Pixel_7_20260101-120000.webm";
        let mdir = dir.join("media");
        tokio::fs::create_dir_all(&mdir).await.unwrap();
        let part = mdir.join(format!("{id}.part"));
        let seq = mdir.join(format!("{id}.part.seq"));
        tokio::fs::write(&part, b"partial-video").await.unwrap();
        tokio::fs::write(&seq, b"3").await.unwrap();

        // 把 .part 的修改时间设到 10 分钟前，模拟中断
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        let f = std::fs::OpenOptions::new().write(true).open(&part).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(old)).unwrap();
        drop(f);

        recover_stale_parts(&st).await;

        // .part 被改名为正式文件，sidecar 被删除
        assert!(mdir.join(id).exists());
        assert!(!part.exists());
        assert!(!seq.exists());

        // 恢复后的文件出现在列表中
        assert!(list(&st).await.unwrap()["items"].as_array().unwrap().iter().any(|i| i["name"] == id));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn recover_deletes_empty_part() {
        let dir = std::env::temp_dir().join(format!("droidbridge-recover-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = test_state(&dir);

        let id = "Pixel_7_20260101-120000.webm";
        let mdir = dir.join("media");
        tokio::fs::create_dir_all(&mdir).await.unwrap();
        let part = mdir.join(format!("{id}.part"));
        let seq = mdir.join(format!("{id}.part.seq"));
        // 0 字节：开始录屏后一块数据都没传上来
        tokio::fs::write(&part, b"").await.unwrap();
        tokio::fs::write(&seq, b"0").await.unwrap();

        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        let f = std::fs::OpenOptions::new().write(true).open(&part).unwrap();
        f.set_times(std::fs::FileTimes::new().set_modified(old)).unwrap();
        drop(f);

        recover_stale_parts(&st).await;

        // 0 字节 .part 被直接删除，不恢复成空文件
        assert!(!part.exists());
        assert!(!seq.exists());
        assert!(!mdir.join(id).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unique_path_avoids_existing_part() {
        let dir = std::env::temp_dir().join(format!("droidbridge-unique-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let (name1, _) = unique_path(&dir, "Dev", "webm").await;
        // 同一秒内已经开始了一次同名（.part 存在）
        tokio::fs::write(dir.join(format!("{name1}.part")), b"x").await.unwrap();

        let (name2, _) = unique_path(&dir, "Dev", "webm").await;
        assert_ne!(name1, name2, "unique_path 不应返回已存在 .part 的名字");
        // 返回的名字对应的 .part 也不应存在
        assert!(tokio::fs::metadata(dir.join(format!("{name2}.part"))).await.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn png_to_dib_encodes_bottom_up_bgr_with_padding() {
        // 构造一张 3x2 的 PNG（每行 9 字节，4 字节对齐后 stride = 12，需补 3 字节 0）
        let mut img = image::RgbImage::new(3, 2);
        // 顶行 (y=0)
        img.put_pixel(0, 0, image::Rgb([10, 20, 30]));
        img.put_pixel(1, 0, image::Rgb([40, 50, 60]));
        img.put_pixel(2, 0, image::Rgb([70, 80, 90]));
        // 底行 (y=1)
        img.put_pixel(0, 1, image::Rgb([100, 110, 120]));
        img.put_pixel(1, 1, image::Rgb([130, 140, 150]));
        img.put_pixel(2, 1, image::Rgb([160, 170, 180]));

        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();

        let dib = png_to_dib(&png).expect("应成功编码 DIB");
        assert_eq!(dib.len(), 40 + 12 * 2);

        // 检查 BITMAPINFOHEADER
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), 3);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(dib[12..14].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 24);
        assert_eq!(u32::from_le_bytes(dib[16..20].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(dib[20..24].try_into().unwrap()), 24);

        // 第一行应是原图底行 (y=1) 的 BGR + 3 字节 0 填充
        assert_eq!(&dib[40..52], &[120, 110, 100, 150, 140, 130, 180, 170, 160, 0, 0, 0]);
        // 第二行应是原图顶行 (y=0) 的 BGR + 3 字节 0 填充
        assert_eq!(&dib[52..64], &[30, 20, 10, 60, 50, 40, 90, 80, 70, 0, 0, 0]);
    }

    #[test]
    fn png_to_dib_rejects_invalid_bytes() {
        assert!(png_to_dib(b"not a png").is_none());
    }
}
