//! hdc（鸿蒙设备调试工具）调用封装。电脑上找不到 hdc 时，鸿蒙相关的功能整体不启用。

use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;
use tokio::process::Command;

/// 命令行 `--hdc` 指定的路径（优先级最高）
static OVERRIDE: Mutex<Option<PathBuf>> = Mutex::new(None);
/// 数据目录（设置文件所在的位置）
static DATA_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
/// 查找结果：外层为 None 表示还没查找过
static RESOLVED: Mutex<Option<Option<PathBuf>>> = Mutex::new(None);
/// 设备显示名称缓存：连接键 → 名称
static NAMES: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// hdc 命令的默认超时：普通查询不应无限等待
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(20);

pub fn command(hdc: &Path) -> Command {
    let mut c = Command::new(hdc);
    c.stdin(Stdio::null());
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW：避免每次调用 hdc 都弹出控制台窗口
        c.creation_flags(0x0800_0000);
    }
    c
}

/// 记录 hdc 的查找依据：命令行指定的路径和数据目录（里面的 settings.json 可以指定路径）
pub fn init(cli: Option<PathBuf>, data_dir: &Path) {
    *OVERRIDE.lock().unwrap() = cli;
    *DATA_DIR.lock().unwrap() = Some(data_dir.to_path_buf());
    *RESOLVED.lock().unwrap() = None;
}

/// 设置文件可能变了：下次使用时重新查找
pub fn refresh() {
    *RESOLVED.lock().unwrap() = None;
}

/// hdc 可执行文件的路径；这台电脑上没有 hdc 时为 None
pub fn path() -> Option<PathBuf> {
    if let Some(p) = RESOLVED.lock().unwrap().clone() {
        return p;
    }
    let p = locate();
    *RESOLVED.lock().unwrap() = Some(p.clone());
    p
}

fn settings_hdc() -> Option<PathBuf> {
    let dir = DATA_DIR.lock().unwrap().clone()?;
    let raw = std::fs::read(dir.join("settings.json")).ok()?;
    let v = serde_json::from_slice::<serde_json::Value>(&raw).ok()?;
    let s = v.get("hdc")?.as_str()?.trim().to_string();
    (!s.is_empty()).then(|| PathBuf::from(s))
}

/// 查找 hdc：命令行 > 设置文件 > `HDC` 环境变量 > 程序目录 > SDK 目录 > PATH > 常见安装位置
fn locate() -> Option<PathBuf> {
    if let Some(p) = OVERRIDE.lock().unwrap().clone() {
        return Some(p);
    }
    if let Some(p) = settings_hdc() {
        return Some(p);
    }
    let exe_name = if cfg!(windows) { "hdc.exe" } else { "hdc" };
    let mut candidates = Vec::new();
    if let Ok(p) = std::env::var("HDC") {
        if !p.is_empty() {
            candidates.push(PathBuf::from(p));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("toolchains").join(exe_name));
            candidates.push(dir.join(exe_name));
            // macOS 应用包：Contents/MacOS/程序 → Contents/Resources/toolchains
            candidates.push(dir.join("../Resources/toolchains").join(exe_name));
        }
    }
    for var in ["DEVECO_SDK_HOME", "HOS_SDK_HOME", "OHOS_SDK_HOME"] {
        let Ok(base) = std::env::var(var) else { continue };
        let base = PathBuf::from(base);
        // SDK 的目录结构随版本不同：<sdk>/default/openharmony/toolchains 或 <sdk>/openharmony/<版本>/toolchains
        for sub in ["default/openharmony", "default", "openharmony", ""] {
            let dir = base.join(sub);
            candidates.push(dir.join("toolchains").join(exe_name));
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for e in entries.flatten() {
                    candidates.push(e.path().join("toolchains").join(exe_name));
                    candidates.push(e.path().join("openharmony/toolchains").join(exe_name));
                }
            }
        }
    }
    // PATH 里的 hdc
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let p = dir.join(exe_name);
            if p.is_file() {
                candidates.push(p);
            }
        }
    }
    for var in ["LOCALAPPDATA", "HOME"] {
        if let Some(base) = std::env::var_os(var) {
            let base = PathBuf::from(base);
            candidates.push(base.join("Huawei/Sdk/default/openharmony/toolchains").join(exe_name));
            candidates.push(base.join("Library/Huawei/Sdk/default/openharmony/toolchains").join(exe_name));
        }
    }
    if cfg!(windows) {
        for base in [r"C:\Program Files\Huawei\DevEco Studio\sdk\default\openharmony\toolchains", r"C:\Program Files\Huawei\DevEco Studio\tools"] {
            candidates.push(PathBuf::from(base).join(exe_name));
        }
    } else {
        candidates.push(PathBuf::from("/Applications/DevEco-Studio.app/Contents/sdk/default/openharmony/toolchains/hdc"));
        candidates.push(PathBuf::from("/usr/local/lib/harmony-toolchains/hdc"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// 执行 hdc 命令并返回 stdout + stderr；输出里带 `[Fail]` 时视为失败（hdc 的退出码不可靠）
pub async fn run(hdc: &Path, args: &[&str]) -> Result<String, String> {
    run_timeout(hdc, args, DEFAULT_TIMEOUT).await
}

/// 同 run，带超时
pub async fn run_timeout(hdc: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let out = capture(hdc, args, timeout).await?;
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let text = text.replace('\r', "");
    if text.contains("[Fail]") {
        let msg: String = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("；");
        return Err(tr!("hdc 失败：{msg}", "hdc failed: {msg}"));
    }
    Ok(text)
}

/// 执行 hdc 命令，只返回 stdout 的原始内容：stderr 不混进来，也不改写任何字符。
/// hdc 自己在 stderr 上输出了内容（连接失败等）时算失败
pub async fn output(hdc: &Path, args: &[&str], timeout: Duration) -> Result<Vec<u8>, String> {
    let out = capture(hdc, args, timeout).await?;
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if !err.is_empty() {
        return Err(tr!("hdc 失败：{err}", "hdc failed: {err}"));
    }
    Ok(out.stdout)
}

/// 启动 hdc 并等它结束；无法启动或超时时报错
async fn capture(hdc: &Path, args: &[&str], timeout: Duration) -> Result<std::process::Output, String> {
    let out = command(hdc)
        .args(args)
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(timeout, out).await {
        Ok(r) => r.map_err(|e| { let p = hdc.display(); tr!("无法执行 hdc（{p}）：{e}", "Cannot run hdc ({p}): {e}") }),
        Err(_) => {
            let a = args.join(" ");
            Err(tr!("hdc {a} 超时", "hdc {a} timed out"))
        }
    }
}

/// 在设备上执行一条 shell 命令
pub async fn shell(hdc: &Path, key: &str, cmd: &str, timeout: Duration) -> Result<String, String> {
    run_timeout(hdc, &["-t", key, "shell", cmd], timeout).await
}

/// `hdc list targets -v` 里的一台设备
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Target {
    /// 连接键（USB 设备就是序列号）
    pub key: String,
    pub transport: String,
    pub state: String,
}

/// 解析 `hdc list targets -v`：每行 `<连接键> <传输方式> <状态> <主机>`，没有设备时只有一行 `[Empty]`
pub fn parse_targets(out: &str) -> Vec<Target> {
    out.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let key = fields.next()?;
            if key == "[Empty]" {
                return None;
            }
            let transport = fields.next().unwrap_or_default().to_string();
            let state = fields.next().unwrap_or_default().to_string();
            Some(Target { key: key.to_string(), transport, state })
        })
        .collect()
}

pub async fn list_targets(hdc: &Path) -> Result<Vec<Target>, String> {
    Ok(parse_targets(&run(hdc, &["list", "targets", "-v"]).await?))
}

/// 设备的显示名称（`const.product.name`，例如 “HUAWEI Mate 60”）；读不到时为空字符串。结果按设备缓存
pub async fn display_name(hdc: &Path, key: &str) -> String {
    if let Some(n) = NAMES.lock().unwrap().as_ref().and_then(|m| m.get(key).cloned()) {
        return n;
    }
    let name = match shell(hdc, key, "param get const.product.name", Duration::from_secs(4)).await {
        Ok(s) => s.trim().to_string(),
        Err(_) => String::new(),
    };
    NAMES.lock().unwrap().get_or_insert_with(HashMap::new).insert(key.to_string(), name.clone());
    name
}

/// hdc 能看到的鸿蒙设备，转换成设备列表使用的格式；查不到或超时返回空列表
pub async fn devices(hdc: &Path) -> Vec<crate::adb::Device> {
    let listed = tokio::time::timeout(Duration::from_secs(8), list_targets(hdc)).await;
    let targets = match listed {
        Ok(Ok(list)) => list,
        Ok(Err(e)) => {
            tracing::warn!("hdc list targets failed: {e}");
            return Vec::new();
        }
        Err(_) => {
            tracing::warn!("hdc list targets timed out");
            return Vec::new();
        }
    };
    use futures_util::{stream, StreamExt};
    stream::iter(targets).map(|t| async move {
        let key = t.key;
        let model = display_name(hdc, &key).await;
        crate::adb::Device {
            serial: key.clone(),
            state: if t.state == "Connected" { "device" } else { "offline" }.to_string(),
            model,
            product: String::new(),
            device: String::new(),
            transport_id: String::new(),
            wireless: t.transport.eq_ignore_ascii_case("TCP"),
            uid: key,
            also: Vec::new(),
            kind: crate::adb::DeviceKind::Harmony,
        }
    }).buffered(6).collect().await
}

/// 把本机文件传到设备
pub async fn file_send(hdc: &Path, key: &str, local: &str, remote: &str, timeout: Duration) -> Result<(), String> {
    run_timeout(hdc, &["-t", key, "file", "send", local, remote], timeout).await.map(|_| ())
}

/// 把设备上的文件取回本机
pub async fn file_recv(hdc: &Path, key: &str, remote: &str, local: &str, timeout: Duration) -> Result<(), String> {
    run_timeout(hdc, &["-t", key, "file", "recv", remote, local], timeout).await.map(|_| ())
}

/// 找一个空闲的本机端口
pub fn free_port() -> Option<u16> {
    std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?.local_addr().ok().map(|a| a.port())
}

/// 等本机端口可以连接（端口转发建立后要过一会儿才生效）
pub async fn wait_port(port: u16, secs: u64) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    loop {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 建立端口转发：本机 `tcp:<port>` → 设备上的 `remote`（如 `localabstract:名称`、`tcp:端口`）
pub async fn fport_add(hdc: &Path, key: &str, port: u16, remote: &str) -> Result<(), String> {
    let local = format!("tcp:{port}");
    run(hdc, &["-t", key, "fport", &local, remote]).await.map(|_| ())
}

/// 撤销端口转发（参数必须与建立时一致）
pub async fn fport_rm(hdc: &Path, key: &str, port: u16, remote: &str) {
    let local = format!("tcp:{port}");
    let _ = run_timeout(hdc, &["-t", key, "fport", "rm", &local, remote], Duration::from_secs(8)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_target_list() {
        let list = parse_targets("9CN0223B23035165\t\tUSB\tConnected\tlocalhost\n");
        assert_eq!(list, vec![Target { key: "9CN0223B23035165".into(), transport: "USB".into(), state: "Connected".into() }]);
        assert!(parse_targets("[Empty]\n").is_empty());
        assert!(parse_targets("").is_empty());
        let list = parse_targets("A\t\tUSB\tConnected\tlocalhost\n192.168.1.8:5555\t\tTCP\tOffline\tlocalhost\n");
        assert_eq!(list.len(), 2);
        assert_eq!((list[1].key.as_str(), list[1].state.as_str()), ("192.168.1.8:5555", "Offline"));
    }

    #[test]
    fn settings_path_is_optional() {
        assert_eq!(settings_hdc(), None);
    }
}
