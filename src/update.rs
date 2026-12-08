//! 桌面版自我更新：检查 GitHub Releases 上是否有新版本，下载后替换程序并重启。
//!
//! 只用系统自带的 curl / PowerShell / tar，不引入额外的网络依赖。
//! 替换在程序退出后进行：先写一个临时脚本，脚本等本进程结束，解压新版本、覆盖安装目录，再启动。

use crate::AppState;
use serde_json::json;
use std::path::PathBuf;
use std::process::Stdio;
use tokio::process::Command;

const REPO: &str = "https://github.com/dmxzxy/DroidBridge";

/// 当前版本
pub fn current() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// "0.6.0" → [0, 6, 0]（忽略前缀 v 和后面的说明）
fn parts(v: &str) -> Vec<u32> {
    v.trim_start_matches('v')
        .split(['.', '-', '+', ' '])
        .take(3)
        .map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

/// a 是否比 b 新
pub fn newer(a: &str, b: &str) -> bool {
    let (a, b) = (parts(a), parts(b));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

/// 本平台桌面版的安装包文件名
pub fn asset_name(version: &str) -> Option<String> {
    let v = version.trim_start_matches('v');
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", _) => format!("DroidBridge-{v}-windows-x64.zip"),
        ("macos", _) => format!("DroidBridge-{v}-macos-universal.zip"),
        ("linux", "x86_64" | "amd64") => format!("droidbridge-desktop-{v}-linux-x86_64.tar.gz"),
        _ => return None,
    })
}

fn release_base() -> String {
    std::env::var("DROIDBRIDGE_RELEASE_BASE").unwrap_or_else(|_| REPO.to_string())
}

async fn curl(args: &[String]) -> Result<String, String> {
    let mut c = Command::new("curl");
    c.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // CREATE_NO_WINDOW：桌面版没有控制台，不加会在检查 / 下载更新时弹出黑色窗口
    #[cfg(windows)]
    c.creation_flags(0x0800_0000);
    let out = c
        .output()
        .await
        .map_err(|e| tr!("无法运行 curl：{e}", "Cannot run curl: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let e = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if e.is_empty() { tr!("网络请求失败（curl 退出码非 0）", "Request failed (curl returned an error)") } else { e })
    }
}

/// 重启时沿用原有的命令行参数
fn args_for_restart() -> Vec<String> {
    std::env::args().skip(1).collect()
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

/// 最新版本号：跟随 releases/latest 的重定向，避免使用有频率限制的 API
async fn latest() -> Result<String, String> {
    let url = format!("{}/releases/latest", release_base());
    let out = curl(&["-sS".into(), "-L".into(), "-o".into(), null_device().into(), "-w".into(), "%{url_effective}".into(), url]).await?;
    let tag = out.trim().rsplit('/').next().unwrap_or("").to_string();
    if tag.is_empty() || !tag.starts_with('v') || !tag.chars().nth(1).is_some_and(|c| c.is_ascii_digit()) {
        return Err(tr!("无法获取最新版本", "Cannot determine the latest version"));
    }
    Ok(tag)
}

/// 上次更新的脚本没能把 tailcat 复制进程序目录时会留下标记文件：记一条日志后删掉，便于排查“找不到 tailcat”
pub fn report_missing_tailcat(data_dir: &std::path::Path) {
    let marker = data_dir.join("update").join("tailcat-missing.txt");
    if let Ok(text) = std::fs::read_to_string(&marker) {
        tracing::warn!("update: {}", text.trim());
        let _ = std::fs::remove_file(&marker);
    }
}

/// 检查更新（不改动任何文件）
pub async fn check(_st: &AppState) -> Result<serde_json::Value, String> {
    let cur = current();
    let candidate = latest().await?;
    let ver = candidate.trim_start_matches('v').to_string();
    let asset = asset_name(&ver);
    Ok(json!({
        "current": cur,
        "latest": ver,
        "tag": candidate,
        "newer": newer(&ver, cur),
        "asset": asset,
        "supported": asset.is_some() && asset_supported(),
        "page": format!("{}/releases/tag/{candidate}", release_base()),
        "download": asset.map(|a| format!("{}/releases/download/{candidate}/{a}", release_base())),
    }))
}

/// 能否自动替换：需要能找到当前程序的安装目录，并且可写
fn asset_supported() -> bool {
    install_target().is_some()
}

fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("DroidBridge"))
}

/// 要替换的目标：Windows 为 exe 所在目录；macOS 为 .app 包；Linux 为 exe 所在目录
fn install_target() -> Option<PathBuf> {
    let exe = exe_path();
    if cfg!(target_os = "macos") {
        // .../DroidBridge.app/Contents/MacOS/DroidBridge → .../DroidBridge.app
        let app = exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app"))?;
        return writable(app.parent()?).then(|| app.to_path_buf());
    }
    let dir = exe.parent()?.to_path_buf();
    writable(&dir).then_some(dir)
}

/// 在目录里建一个临时文件测试是否可写
fn writable(dir: &std::path::Path) -> bool {
    let probe = dir.join(format!(".droidbridge-write-test-{:08x}", crate::util::random_scid()));
    match std::fs::write(&probe, b"x") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 从 SHA256SUMS.txt 文本里找出对应文件名的 64 位十六进制 SHA-256 摘要
fn parse_sha256_for(sums: &str, asset: &str) -> Option<String> {
    for line in sums.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        let hash = it.next()?;
        let rest = line[hash.len()..].trim_start();
        let name = rest.strip_prefix('*').unwrap_or(rest).trim();
        if name == asset && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// 流式计算本地文件的 SHA-256（十六进制小写）
fn sha256_file(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(ctx.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

/// 下载并安装新版本；成功后本进程会在脚本接管后退出
pub async fn apply(st: &AppState) -> Result<serde_json::Value, String> {
    let info = check(st).await?;
    if !info["newer"].as_bool().unwrap_or(false) {
        return Err(tr!("已经是最新版本", "Already up to date"));
    }
    if !info["supported"].as_bool().unwrap_or(false) {
        let page = info["page"].as_str().unwrap_or(REPO);
        return Err(tr!(
            "当前安装位置不支持自动更新，请从 {page} 下载新版本",
            "This install location cannot be updated automatically; download the new version from {page}"
        ));
    }
    let Some(url) = info["download"].as_str().map(String::from) else {
        return Err(tr!("这个版本没有提供本平台的安装包", "This release has no package for this platform"));
    };
    let Some(asset) = info["asset"].as_str().map(String::from) else {
        return Err(tr!("这个版本没有提供本平台的安装包", "This release has no package for this platform"));
    };
    let Some(tag) = info["tag"].as_str().map(String::from) else {
        return Err(tr!("无法获取最新版本标识", "Cannot determine the release tag"));
    };
    let target = install_target().ok_or_else(|| tr!("无法确定安装目录", "Cannot determine the install directory"))?;
    let ver = info["latest"].as_str().unwrap_or("new").to_string();

    // 先拉取并解析 SHA256SUMS.txt，缺少校验值直接中止
    let sums_url = format!("{}/releases/download/{tag}/SHA256SUMS.txt", release_base());
    let sums_text = curl(&["-fsSL".into(), "--connect-timeout".into(), "10".into(), "--max-time".into(), "60".into(), sums_url])
        .await
        .map_err(|e| tr!("无法下载校验文件 SHA256SUMS.txt：{e}", "Cannot download SHA256SUMS.txt: {e}"))?;
    let expected_sha = parse_sha256_for(&sums_text, &asset).ok_or_else(|| {
        tr!(
            "SHA256SUMS.txt 中缺少 {asset} 的校验值，已取消更新",
            "SHA256SUMS.txt has no checksum for {asset}; update aborted"
        )
    })?;

    // 下载到数据目录私有子目录（避免 /tmp 竞态劫持）
    let dir = st.cfg.data_dir.join("update");
    tokio::fs::create_dir_all(&dir).await.map_err(|e| tr!("无法创建目录：{e}", "Cannot create the directory: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let file = dir.join(&asset);
    let file_s = file.to_string_lossy().into_owned();
    curl(&["-fsSL".into(), "--max-time".into(), "1800".into(), "-o".into(), file_s.clone(), url.clone()]).await?;
    let size = tokio::fs::metadata(&file).await.map(|m| m.len()).unwrap_or(0);
    if size < 1024 * 1024 {
        let _ = tokio::fs::remove_file(&file).await;
        return Err(tr!("下载的文件不完整（{size} 字节）", "The downloaded file is incomplete ({size} bytes)"));
    }

    // 校验安装包 SHA-256
    let file_for_hash = file.clone();
    let actual_sha = tokio::task::spawn_blocking(move || sha256_file(&file_for_hash))
        .await
        .map_err(|e| e.to_string())??;
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        let _ = tokio::fs::remove_file(&file).await;
        return Err(tr!(
            "安装包 SHA-256 校验失败，已取消更新",
            "Package SHA-256 verification failed; update aborted"
        ));
    }

    let work = dir.join(format!("run-{:08x}", crate::util::random_scid()));
    std::fs::create_dir_all(&work).map_err(|e| tr!("无法创建临时更新目录：{e}", "Cannot create update staging directory: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700));
    }

    let (script, envs) = if cfg!(windows) {
        write_windows_script(&target, &file, &work, &ver)?
    } else {
        (write_unix_script(&target, &file, &work)?, Vec::new())
    };
    // 脱离父进程启动脚本，然后本进程退出
    let mut cmd = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
    #[cfg(windows)]
    {
        // cmd 处理 /C 后的参数时会去掉首尾引号再执行，路径里的空格或 & 就失去了保护；多包一层引号才能原样保留
        cmd.raw_arg(format!("/C \"\"{}\"\"", script.display()));
    }
    #[cfg(not(windows))]
    {
        cmd.arg(&script);
    }
    cmd.envs(envs);
    // Windows：隐藏窗口运行（CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP），本进程退出后脚本继续执行
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000 | 0x0000_0200);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().map_err(|e| tr!("无法启动更新脚本：{e}", "Cannot start the update script: {e}"))?;
    tracing::info!("update to {ver}: restarting via {}", script.display());

    let script = script.to_string_lossy().into_owned();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        tracing::info!("exiting for update: {script}");
        std::process::exit(0);
    });
    Ok(json!({"ok": true, "version": ver, "size": size}))
}

/// Windows：等本进程退出 → 解压 → 覆盖 → 启动 → 删除脚本所在的工作目录（必须是最后一行）。
/// 脚本只能是 ASCII，路径全部放在环境变量里由调用方设置：cmd 按系统代码页（中文系统是 GBK）读 .bat，
/// 直接写进去的 UTF-8 中文路径会变成乱码，解压和覆盖都会落到不存在的目录上。
fn write_windows_script(target: &std::path::Path, archive: &std::path::Path, work: &std::path::Path, version: &str) -> Result<(PathBuf, Vec<(&'static str, String)>), String> {
    let exe = exe_path();
    let name = exe.file_name().and_then(|n| n.to_str()).unwrap_or("DroidBridge.exe").to_string();
    let tmp = work.join("extracted");
    let pid = std::process::id();
    let args = args_for_restart().iter().map(|a| format!("\"{}\"", a.replace('"', ""))).collect::<Vec<_>>().join(" ");
    let script = format!(
        "@echo off\r\n\
         setlocal DisableDelayedExpansion\r\n\
         :wait\r\n\
         taskkill /F /PID {pid} >nul 2>&1\r\n\
         ping -n 2 127.0.0.1 >nul\r\n\
         if exist \"%DB_DEST%\\%DB_EXE%\" ren \"%DB_DEST%\\%DB_EXE%\" \"%DB_EXE%.old\" >nul 2>&1\r\n\
         if exist \"%DB_DEST%\\%DB_EXE%\" goto wait\r\n\
         if exist \"%DB_TMP%\" rmdir /s /q \"%DB_TMP%\"\r\n\
         powershell -NoProfile -ExecutionPolicy Bypass -Command \"Expand-Archive -LiteralPath $env:DB_ZIP -DestinationPath $env:DB_TMP -Force\"\r\n\
         xcopy \"%DB_TMP%\\*\" \"%DB_DEST%\\\" /E /Y /I /Q /C >nul 2>&1\r\n\
         if exist \"%DB_TMP%\\tailcat\\tailcat.exe\" if not exist \"%DB_DEST%\\tailcat\\tailcat.exe\" echo The update to %DB_VER% could not copy tailcat.exe into %DB_DEST% (blocked by security software, or in use?) > \"%DB_DEST%\\data\\update\\tailcat-missing.txt\"\r\n\
         if exist \"%DB_DEST%\\%DB_EXE%\" (del \"%DB_DEST%\\%DB_EXE%.old\" >nul 2>&1) else ren \"%DB_DEST%\\%DB_EXE%.old\" \"%DB_EXE%\" >nul 2>&1\r\n\
         if exist \"%DB_DEST%\\%DB_EXE%\" start \"\" \"%DB_DEST%\\%DB_EXE%\" %DB_ARGS%\r\n\
         (goto) 2>nul & rmdir /s /q \"%DB_WORK%\" >nul 2>&1\r\n"
    );
    let file = work.join("droidbridge-update.bat");
    std::fs::write(&file, script).map_err(|e| tr!("无法写入更新脚本：{e}", "Cannot write the update script: {e}"))?;
    let envs = vec![
        ("DB_DEST", target.to_string_lossy().into_owned()),
        ("DB_ZIP", archive.to_string_lossy().into_owned()),
        ("DB_TMP", tmp.to_string_lossy().into_owned()),
        ("DB_EXE", name),
        ("DB_WORK", work.to_string_lossy().into_owned()),
        ("DB_ARGS", args),
        ("DB_VER", version.to_string()),
    ];
    Ok((file, envs))
}

/// macOS / Linux：等本进程退出 → 解压 → 覆盖 → 启动
fn write_unix_script(target: &std::path::Path, archive: &std::path::Path, work: &std::path::Path) -> Result<PathBuf, String> {
    let exe = exe_path();
    let tmp = work.join("extracted");
    let pid = std::process::id();
    let mac = cfg!(target_os = "macos");
    let dq = |p: &std::path::Path| format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"));
    let body = if mac {
        // target 是 .app 包
        format!(
            "TARGET={target}\nARCHIVE={archive}\nTMP={tmp}\nWORK={work}\n\
             while kill -0 {pid} 2>/dev/null; do sleep 1; done\n\
             rm -rf \"$TMP\" && mkdir -p \"$TMP\"\n\
             unzip -q \"$ARCHIVE\" -d \"$TMP\"\n\
             if [ ! -d \"$TMP/DroidBridge.app\" ]; then \"$TARGET/Contents/MacOS/DroidBridge\" {args} >/dev/null 2>&1 & exit 1; fi\n\
             rm -rf \"$TARGET.old\"\n\
             mv \"$TARGET\" \"$TARGET.old\" || {{ \"$TARGET/Contents/MacOS/DroidBridge\" {args} >/dev/null 2>&1 & exit 1; }}\n\
             if ! cp -R \"$TMP/DroidBridge.app\" \"$TARGET\"; then rm -rf \"$TARGET\"; mv \"$TARGET.old\" \"$TARGET\"; \"$TARGET/Contents/MacOS/DroidBridge\" {args} >/dev/null 2>&1 & exit 1; fi\n\
             rm -rf \"$TARGET.old\"\n\
             rm -rf \"$WORK\"\n\
             \"$TARGET/Contents/MacOS/DroidBridge\" {args} >/dev/null 2>&1 &\n",
            target = dq(target),
            archive = dq(archive),
            tmp = dq(&tmp),
            work = dq(work),
            args = args_for_restart().iter().map(|a| format!("'{}'", a.replace('\'', "'\\''"))).collect::<Vec<_>>().join(" "),
        )
    } else {
        format!(
            "TARGET={target}\nARCHIVE={archive}\nTMP={tmp}\nWORK={work}\nEXE={exe}\n\
             while kill -0 {pid} 2>/dev/null; do sleep 1; done\n\
             rm -rf \"$TMP\" && mkdir -p \"$TMP\" && tar -xzf \"$ARCHIVE\" -C \"$TMP\"\n\
             SRCDIR=$(find \"$TMP\" -maxdepth 2 -name droidbridge-desktop -exec dirname {{}} \\; | head -1)\n\
             [ -n \"$SRCDIR\" ] && cp -Rf \"$SRCDIR\"/. \"$TARGET\"/\n\
             chmod +x \"$EXE\" 2>/dev/null\n\
             rm -rf \"$WORK\"\n\
             (cd \"$TARGET\" && nohup \"$EXE\" {args} >/dev/null 2>&1 &)\n",
            target = dq(target),
            archive = dq(archive),
            tmp = dq(&tmp),
            work = dq(work),
            exe = dq(&exe),
            args = args_for_restart().iter().map(|a| format!("'{}'", a.replace('\'', "'\\''"))).collect::<Vec<_>>().join(" "),
        )
    };
    let file = work.join("droidbridge-update.sh");
    std::fs::write(&file, format!("#!/bin/sh\n{body}")).map_err(|e| tr!("无法写入更新脚本：{e}", "Cannot write the update script: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(newer("v0.7.0", "0.6.0"));
        assert!(newer("0.10.1", "0.9.9"));
        assert!(newer("1.0", "0.99.9"));
        assert!(!newer("0.6.0", "0.6.0"));
        assert!(!newer("0.6.0", "0.7.0"));
        assert!(!newer("v0.6.0-beta", "0.6.0"));
        assert_eq!(parts("v1.2.3-beta"), vec![1, 2, 3]);
    }

    #[test]
    fn assets() {
        let a = asset_name("0.7.0").unwrap();
        if cfg!(windows) {
            assert_eq!(a, "DroidBridge-0.7.0-windows-x64.zip");
        }
        assert_eq!(asset_name("v0.7.0").unwrap(), asset_name("0.7.0").unwrap());
    }

    #[test]
    fn windows_script_stays_ascii_with_paths_in_env() {
        let work = std::env::temp_dir().join(format!("db-upd-script-{:08x}", crate::util::random_scid()));
        std::fs::create_dir_all(&work).unwrap();
        let dir = PathBuf::from(r"D:\软件\DroidBridge");
        let (file, envs) = write_windows_script(&dir, &dir.join("data/update/a.zip"), &work, "9.9.9").unwrap();
        let script = std::fs::read_to_string(&file).unwrap();
        let _ = std::fs::remove_dir_all(&work);
        assert!(script.is_ascii(), "cmd reads .bat in the system code page; non-ASCII bytes become mojibake");
        assert_eq!(envs.iter().map(|(k, _)| *k).collect::<Vec<_>>(), ["DB_DEST", "DB_ZIP", "DB_TMP", "DB_EXE", "DB_WORK", "DB_ARGS", "DB_VER"]);
        assert_eq!(envs[0].1, dir.to_string_lossy());
        assert!(envs[..5].iter().all(|(_, v)| !v.is_empty()));
        // xcopy 必须带 /C：更新期间常驻的 platform-tools\adb.exe 可能仍被锁定，不加 /C 会遇错即停，导致排在后面的 tailcat\ 漏拷
        assert!(script.contains("/E /Y /I /Q /C"), "{script}");
        // 解压出来的 tailcat.exe 没能复制进程序目录时留下标记，启动时记日志
        assert!(script.contains("tailcat-missing.txt"), "{script}");
        for var in ["DB_DEST", "DB_ZIP", "DB_TMP", "DB_EXE", "DB_WORK", "DB_VER"] {
            assert!(script.contains(&format!("%{var}%")) || script.contains(&format!("$env:{var}")), "{var} unused");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_xcopy_continues_past_locked_adb_to_copy_tailcat() {
        use std::os::windows::fs::OpenOptionsExt;
        let base = std::env::temp_dir().join(format!("db-upd-xcopy-{:08x}", crate::util::random_scid()));
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(src.join("platform-tools")).unwrap();
        std::fs::create_dir_all(src.join("tailcat")).unwrap();
        std::fs::create_dir_all(dst.join("platform-tools")).unwrap();
        std::fs::write(src.join("DroidBridge.exe"), b"new-exe").unwrap();
        std::fs::write(src.join("platform-tools").join("adb.exe"), b"new-adb").unwrap();
        std::fs::write(src.join("tailcat").join("tailcat.exe"), b"new-tailcat").unwrap();
        let locked_adb = dst.join("platform-tools").join("adb.exe");
        std::fs::write(&locked_adb, b"old-adb").unwrap();

        // 模拟正在运行的 adb.exe：禁止其他进程写入（只允许 FILE_SHARE_READ = 1）
        let _lock = std::fs::OpenOptions::new().read(true).share_mode(1).open(&locked_adb).unwrap();
        let status = std::process::Command::new("xcopy")
            .arg(src.join("*"))
            .arg(format!("{}\\", dst.display()))
            .args(["/E", "/Y", "/I", "/Q", "/C"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "xcopy /C failed: {status}");
        assert_eq!(std::fs::read(dst.join("DroidBridge.exe")).unwrap(), b"new-exe");
        assert_eq!(std::fs::read(dst.join("tailcat").join("tailcat.exe")).unwrap(), b"new-tailcat");
        assert_eq!(std::fs::read(&locked_adb).unwrap(), b"old-adb");

        drop(_lock);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn checksum_verification() {
        let tmp = std::env::temp_dir().join(format!("db-upd-sha-{:08x}", crate::util::random_scid()));
        std::fs::write(&tmp, b"hello droidbridge").unwrap();
        let actual = sha256_file(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(actual.len(), 64);

        let sums = format!(
            "0000000000000000000000000000000000000000000000000000000000000000  other.zip\n\
             {} *DroidBridge-0.9.6-windows-x64.zip\n",
            actual.to_ascii_uppercase()
        );
        assert_eq!(parse_sha256_for(&sums, "DroidBridge-0.9.6-windows-x64.zip"), Some(actual));
        assert_eq!(parse_sha256_for(&sums, "missing.zip"), None);
        assert_eq!(parse_sha256_for("not-a-valid-sha  DroidBridge-0.9.6-windows-x64.zip", "DroidBridge-0.9.6-windows-x64.zip"), None);
    }
}
