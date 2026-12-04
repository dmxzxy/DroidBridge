//! 鸿蒙设备的文件管理：只能访问“文档”目录（手机上“文件”应用里的 Documents），
//! 支持浏览、上传、下载、删除；系统不允许调试通道在里面新建文件夹或重命名。

use crate::hdc;
use crate::AppState;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// 允许访问的根目录
pub(crate) const ROOT: &str = "/storage/media/100/local/files/Docs";

fn tool(_st: &AppState) -> Result<PathBuf, String> {
    hdc::path().ok_or_else(|| tr!("这台电脑上没有找到 hdc", "hdc was not found on this computer"))
}

async fn shell(hdc: &Path, serial: &str, cmd: &str, secs: u64) -> Result<String, String> {
    hdc::shell(hdc, serial, cmd, Duration::from_secs(secs)).await
}

/// 校验并规范化设备路径：只允许根目录及其子路径
pub(crate) fn check_path(p: &str, allow_root: bool) -> Result<String, String> {
    let p = if p.trim().is_empty() { ROOT } else { p.trim() };
    if !p.starts_with('/') {
        return Err(tr!("路径必须是以 / 开头的绝对路径", "Path must be absolute (start with /)"));
    }
    if p.contains(['\\', '\n', '\r', '`', '$']) {
        return Err(tr!("路径包含不支持的字符", "Path contains unsupported characters"));
    }
    let mut parts = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => return Err(tr!("路径不能包含 ..", "Path cannot contain ..")),
            s => parts.push(s),
        }
    }
    let norm = format!("/{}", parts.join("/"));
    if norm != ROOT && !norm.starts_with(&format!("{ROOT}/")) {
        return Err(tr!("只能浏览鸿蒙设备的文档目录", "Only the Documents folder of a HarmonyOS device can be browsed"));
    }
    if !allow_root && norm == ROOT {
        return Err(tr!("不能对该目录执行此操作", "This operation is not allowed on this folder"));
    }
    Ok(norm)
}

fn parent_of(p: &str) -> Option<String> {
    (p != ROOT).then(|| p.rsplit_once('/').map_or_else(|| ROOT.to_string(), |(dir, _)| dir.to_string()))
}

/// 列出目录内容
pub(crate) async fn list(st: &AppState, serial: &str, path: &str) -> Result<Value, String> {
    let path = check_path(path, true)?;
    let hdc = tool(st)?;
    let q = crate::files::sh_quote(&path);
    // 进入目录后一次 stat 读出所有项（含隐藏文件），再带上剩余空间
    let cmd = format!(
        "if [ ! -e {q} ]; then echo '@@missing'; elif ! cd {q} 2>/dev/null; then echo '@@denied'; else stat -c '%F|%s|%Y|%n' -- * .[!.]* ..?* 2>/dev/null; echo '@@df'; df -k /data 2>/dev/null | tail -1; fi; true"
    );
    let out = shell(&hdc, serial, &cmd, 30).await?;
    if out.contains("@@missing") {
        return Err(tr!("文件夹不存在：{path}", "Folder not found: {path}"));
    }
    if out.contains("@@denied") {
        return Err(tr!("没有权限打开：{path}", "Permission denied: {path}"));
    }
    let (listing, df) = out.split_once("@@df").unwrap_or((out.as_str(), ""));
    let mut entries = crate::files::parse_list(listing);
    crate::files::sort_entries(&mut entries);
    let items: Vec<_> = entries.iter().map(|e| json!({"name": e.name, "dir": e.dir, "size": e.size, "mtime": e.mtime})).collect();
    // 剩余空间；df -k 的列：文件系统 1K 块总数 已用 可用
    let v: Vec<u64> = df.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    let space = (v.len() >= 3).then(|| json!({"total": v[0] * 1024, "free": v[2] * 1024}));
    Ok(json!({"path": path, "parent": parent_of(&path), "items": items, "space": space}))
}

/// 把本机文件传到设备的 `dir` 目录，文件名为 `name`
pub(crate) async fn upload(st: &AppState, serial: &str, dir: &str, name: &str, local: &Path) -> Result<Value, String> {
    let dir = check_path(dir, true)?;
    let name = crate::files::check_name(name)?;
    let dest = format!("{dir}/{name}");
    hdc::file_send(&tool(st)?, serial, &local.to_string_lossy(), &dest, Duration::from_secs(600)).await?;
    Ok(json!({"ok": true, "path": dest}))
}

/// 拖到投屏画面上的文件：传到文档目录
pub(crate) async fn push(st: &AppState, serial: &str, local: &Path, name: &str) -> Result<String, String> {
    let dest = format!("{ROOT}/{name}");
    hdc::file_send(&tool(st)?, serial, &local.to_string_lossy(), &dest, Duration::from_secs(600)).await?;
    Ok(tr!("已传到手机 Documents/{name}", "Copied to Documents/{name} on the device"))
}

/// 把设备上的文件取回本机
pub(crate) async fn download(st: &AppState, serial: &str, path: &str, local: &Path) -> Result<(), String> {
    let path = check_path(path, false)?;
    hdc::file_recv(&tool(st)?, serial, &path, &local.to_string_lossy(), Duration::from_secs(900))
        .await
        .map_err(|e| tr!("下载失败：{e}", "Download failed: {e}"))
}

/// 预览用的文件内容，最多 `limit` 字节。
///
/// 只取开头：在设备上用 head 截取后传回，不下载整个文件。设备的 shell 通道会丢掉 0x00 字节，
/// 截取的内容先编码成 base64 再传回。
/// 图片必须完整才能解码，所以改为先看大小：超过 `limit` 的直接拒绝，不超过才整个取回。
/// 设备上没有 head 或 base64 时，其他文件也按这个办法处理。
pub(crate) async fn read(st: &AppState, serial: &str, path: &str, limit: u64, image: bool) -> Result<Vec<u8>, String> {
    let path = check_path(path, false)?;
    let hdc = tool(st)?;
    if !image {
        let cmd = format!("head -c {limit} {} | base64", crate::files::sh_quote(&path));
        let head = hdc::output(&hdc, &["-t", serial, "shell", &cmd], Duration::from_secs(60)).await.and_then(|out| decode_base64(&out));
        match head {
            Ok(data) => return Ok(data),
            Err(e) => tracing::debug!("[{serial}] cannot read the head of the file on the device, checking its size instead: {e}"),
        }
    }
    let size = file_size(&hdc, serial, &path).await?;
    if size > limit {
        return Err(tr!("文件太大（{size} 字节），无法预览", "The file is too large ({size} bytes) to preview"));
    }
    let dir = st.cfg.data_dir.join("uploads");
    let _ = tokio::fs::create_dir_all(&dir).await;
    let tmp = dir.join(format!("dl-{:08x}.bin", crate::util::random_scid()));
    let got = async {
        download(st, serial, &path, &tmp).await?;
        tokio::fs::read(&tmp).await.map_err(|e| tr!("读取临时文件失败：{e}", "Cannot read the temporary file: {e}"))
    }
    .await;
    let _ = tokio::fs::remove_file(&tmp).await;
    got
}

/// 解开 `head … | base64` 的输出。设备的报错和内容走同一个输出流：只有 base64 的行是内容，其余的行都是报错
fn decode_base64(out: &[u8]) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let mut data = String::new();
    for line in String::from_utf8_lossy(out).lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !line.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)) {
            return Err(line.to_string());
        }
        data.push_str(line);
    }
    base64::engine::general_purpose::STANDARD.decode(&data).map_err(|e| format!("base64: {e}"))
}

/// 文件大小（字节）
async fn file_size(hdc: &Path, serial: &str, path: &str) -> Result<u64, String> {
    let out = shell(hdc, serial, &format!("stat -c %s {}", crate::files::sh_quote(path)), 15).await?;
    out.trim().parse::<u64>().map_err(|_| tr!("无法读取文件：{out}", "Cannot read the file: {out}"))
}

/// 删除文件或文件夹
pub(crate) async fn delete(st: &AppState, serial: &str, paths: &[String]) -> Result<(), String> {
    let hdc = tool(st)?;
    let mut failed = Vec::new();
    for p in paths {
        let p = check_path(p, false)?;
        let q = crate::files::sh_quote(&p);
        let out = shell(&hdc, serial, &format!("rm -rf {q} 2>&1; [ -e {q} ] && echo still-there"), 30).await?;
        if out.contains("still-there") {
            failed.push(p);
        }
    }
    if !failed.is_empty() {
        let list = failed.join(", ");
        return Err(tr!("无法删除：{list}", "Cannot delete: {list}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        assert_eq!(check_path("", true).unwrap(), ROOT);
        assert_eq!(check_path(&format!("{ROOT}//a/"), true).unwrap(), format!("{ROOT}/a"));
        assert_eq!(check_path(&format!("{ROOT}/a"), false).unwrap(), format!("{ROOT}/a"));
        assert!(check_path(ROOT, false).is_err(), "根目录不能删除");
        assert!(check_path("/sdcard/a", true).is_err(), "只能访问文档目录");
        assert!(check_path("/storage/media/100/local/files/Photo", true).is_err(), "相册目录不在范围内");
        assert!(check_path(&format!("{ROOT}/../a"), true).is_err());
        assert!(check_path(&format!("{ROOT}/a`id`"), true).is_err());
        assert_eq!(parent_of(ROOT), None);
        assert_eq!(parent_of(&format!("{ROOT}/a/b")).as_deref(), Some(format!("{ROOT}/a").as_str()));
    }

    #[test]
    fn base64_head_output() {
        use base64::Engine;
        // 设备上的 base64 每 76 个字符换一行；内容里各种字节值都有（含 0x00、换行、回车）
        let content: Vec<u8> = (0..1000).map(|i| (i % 256) as u8).collect();
        let flat = base64::engine::general_purpose::STANDARD.encode(&content);
        let mut wrapped = flat.as_bytes().chunks(76).map(|c| String::from_utf8_lossy(c).into_owned() + "\r\n").collect::<String>();
        assert_eq!(decode_base64(wrapped.as_bytes()).unwrap(), content);
        assert!(decode_base64(b"").unwrap().is_empty(), "空文件没有内容");
        // 报错和内容走同一个输出流：有报错的行就算失败
        wrapped.insert_str(0, "/bin/sh: head: inaccessible or not found\n");
        assert_eq!(decode_base64(wrapped.as_bytes()), Err("/bin/sh: head: inaccessible or not found".to_string()));
        assert_eq!(decode_base64(b"head: '/storage/media/100/local/files/Docs/a.txt': No such file or directory\n"), Err("head: '/storage/media/100/local/files/Docs/a.txt': No such file or directory".to_string()));
    }
}
