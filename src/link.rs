//! 电脑之间的连接方式（跨网络，实验性）：本机对外发布一个端口、按对方给的地址建立连接、管理子进程。
//! 上层只依赖 [`Link`] 这个小接口；tailcat 是第一种实现（附带的命令行程序，不嵌入它的 Go 库）。
//!
//! 发布时 tailcat 不直接指向本机的 HTTP 端口，而是指向单独的“跨网络入口”端口（见 [`INGRESS_IP`]）：
//! 从这里进来的请求来源不是回环地址，仍要经过“仅本机 / 需要我批准”的检查。

use crate::{peers, AppState};
use serde::Serialize;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::future::Future;
use std::path::PathBuf;
#[cfg(test)]
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex as AsyncMutex;

/// 经跨网络入口进来的请求在本机看到的来源地址
pub const INGRESS_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(100, 127, 255, 254));
/// 对方 DroidBridge 的 HTTP 端口
pub const REMOTE_PORT: u16 = peers::DEFAULT_PORT;
/// 等待子进程打印地址 / 本地端口的时间
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// 保留的最后几行输出
const TAIL_LINES: usize = 30;
/// 检查子进程是否还在的时间间隔
const WATCH_INTERVAL: Duration = Duration::from_secs(1);
/// 环境变量 DROIDBRIDGE_TAILCAT_VERBOSE=1：子进程输出逐行写进日志（地址已打码），用于排查问题
static VERBOSE: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("DROIDBRIDGE_TAILCAT_VERBOSE").is_ok_and(|v| v == "1"));

/// 装箱的异步结果
pub type BoxFut<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 连接走的路径：直连（点对点），还是经中继转发
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Default)]
pub enum LinkPath {
    /// 还没建立起连接
    #[default]
    #[serde(rename = "unknown")]
    Unknown,
    #[serde(rename = "direct")]
    Direct,
    #[serde(rename = "relay")]
    Relay,
}

impl LinkPath {
    pub fn as_str(&self) -> &'static str {
        match self {
            LinkPath::Unknown => "unknown",
            LinkPath::Direct => "direct",
            LinkPath::Relay => "relay",
        }
    }
}

/// 走中继时投屏的上限：公共中继带宽只有几 Mbit/s
pub const RELAY_BIT_RATE: u32 = 2_000_000;
pub const RELAY_MAX_FPS: u32 = 15;

/// 一种电脑之间的连接方式
pub trait Link: Send + Sync {
    /// 实现的名字（界面显示用）
    fn name(&self) -> &'static str;
    /// 实现是否可用；不可用时返回给用户看的原因
    fn check(&self) -> Result<(), String>;
    /// 把本机的 `port` 发布出去，返回可以交给其他电脑的地址；`allow` 非空时只有这些电脑（公钥）能连上
    fn publish(&self, port: u16, allow: Vec<String>) -> BoxFut<'_, Result<Published, String>>;
    /// 用对方给的 `address` 连接到对方的 `remote_port`，映射为本机 `127.0.0.1:<端口>`；
    /// `prefer_port` 为 0 时由系统分配端口，否则尽量用它（被占用时换端口）
    fn forward(&self, address: String, remote_port: u16, prefer_port: u16) -> BoxFut<'_, Result<Forwarded, String>>;
    /// 从实现的输出里认出连接路径的变化（直连 / 中继）
    fn path_from_output(&self, line: &str) -> Option<LinkPath> {
        let _ = line;
        None
    }
    /// 本机作为连接方的公钥（交给对方放进“只允许这些电脑”）；不能用时返回 None
    fn client_key(&self) -> Option<String> {
        None
    }
    /// 电脑公钥的格式是否正确
    fn valid_client_key(&self, k: &str) -> bool {
        let _ = k;
        false
    }
    /// 走中继时投屏的码率与帧率上限
    fn relay_limits(&self) -> (u32, u32) {
        (RELAY_BIT_RATE, RELAY_MAX_FPS)
    }
}

/// 限制投屏请求里的码率与帧率（不超过上限；请求里没写的按上限补上）
pub fn limit_stream_query(raw: Option<&str>, bit_rate: u32, max_fps: u32) -> Option<String> {
    let q = crate::util::parse_query(raw);
    let mut parts: Vec<(String, String)> = q
        .into_iter()
        .map(|(k, v)| {
            let cap = match k.as_str() {
                "bit_rate" => Some(bit_rate),
                "max_fps" => Some(max_fps),
                _ => None,
            };
            match cap {
                Some(cap) => {
                    let v = v.parse::<u32>().unwrap_or(cap).min(cap);
                    (k, v.to_string())
                }
                None => (k, v),
            }
        })
        .collect();
    for (k, cap) in [("bit_rate", bit_rate), ("max_fps", max_fps)] {
        if !parts.iter().any(|(p, _)| p == k) {
            parts.push((k.to_string(), cap.to_string()));
        }
    }
    Some(parts.iter().map(|(k, v)| format!("{}={}", crate::util::url_encode(k), crate::util::url_encode(v))).collect::<Vec<_>>().join("&"))
}

pub struct Published {
    pub address: String,
    pub proc: Proc,
}

pub struct Forwarded {
    pub local_port: u16,
    pub proc: Proc,
    /// 当前路径（随子进程输出更新）
    pub path: Arc<Mutex<LinkPath>>,
}

// ---------------------------------------------------------------- 子进程

/// 由 DroidBridge 启动、随 DroidBridge 一起结束的子进程
pub struct Proc {
    child: Child,
    /// 最后几行输出（地址已打码），出错时给界面看
    tail: Arc<Mutex<Vec<String>>>,
    /// 作业对象句柄（以整数保存：句柄本身不能跨线程）
    #[cfg(windows)]
    job: Option<usize>,
}

impl Proc {
    /// 启动子进程，等 `want` 从它的输出里认出需要的那一行（stdout 为 `true`）；
    /// 之后继续收集输出。超时或进程提前退出时返回错误（附最后几行输出）
    pub async fn start(mut cmd: Command, want: impl FnMut(&str, bool) -> Option<String> + Send + 'static, watch: impl Fn(&str) + Send + Sync + 'static) -> Result<(Self, String), String> {
        let watch = Arc::new(watch);
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        unsafe {
            use std::os::unix::process::CommandExt;
            // 父进程不在时让内核结束它（DroidBridge 被强制结束时也不留下子进程）
            cmd.as_std_mut().pre_exec(|| {
                unsafe extern "C" {
                    fn prctl(option: i32, ...) -> i32;
                }
                let _ = prctl(1 /* PR_SET_PDEATHSIG */, 9 /* SIGKILL */);
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| tr!("无法启动子进程：{e}", "Cannot start the helper program: {e}"))?;
        #[cfg(windows)]
        let job = kill_with_parent(&child);
        let tail = Arc::new(Mutex::new(Vec::new()));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, bool)>(64);
        if let Some(out) = child.stdout.take() {
            tokio::spawn(read_lines(out, true, tail.clone(), tx.clone(), watch.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(read_lines(err, false, tail.clone(), tx.clone(), watch.clone()));
        }
        drop(tx);
        let mut want = want;
        let mut proc = Self {
            child,
            tail,
            #[cfg(windows)]
            job,
        };
        let found = tokio::time::timeout(READY_TIMEOUT, async {
            while let Some((l, stdout)) = rx.recv().await {
                if let Some(v) = want(&l, stdout) {
                    return Some(v);
                }
            }
            None
        })
        .await;
        let found = match found {
            Ok(v) => v,
            Err(_) => None,
        };
        match found {
            Some(v) => Ok((proc, v)),
            None => {
                let status = proc.child.try_wait().ok().flatten();
                let tail = proc.tail();
                proc.kill();
                let _ = proc.child.wait().await;
                Err(match status {
                    Some(s) if !s.success() => tr!("{name} 已退出（{s}）：{tail}", "{name} exited ({s}): {tail}", name = name_of(&cmd), s = s, tail = tail),
                    _ => tr!("{name} 没有在 {secs} 秒内给出地址：{tail}", "{name} did not report an address within {secs} s: {tail}", name = name_of(&cmd), secs = READY_TIMEOUT.as_secs(), tail = tail),
                })
            }
        }
    }

    /// 进程是否还在运行（顺便回收已退出进程的状态）
    pub fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.wait().await.ok()
    }

    pub fn kill(&mut self) {
        let _ = self.child.start_kill();
        // 关闭作业对象句柄：其中的进程一并结束
        #[cfg(windows)]
        if let Some(h) = self.job.take() {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(h as windows_sys::Win32::Foundation::HANDLE) };
        }
    }

    /// 最后几行输出
    pub fn tail(&self) -> String {
        self.tail.lock().unwrap().join("\n")
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.kill();
    }
}

/// 逐行读取子进程的输出：记下最后几行（地址打码），原文转给等待地址的调用方
async fn read_lines<R: tokio::io::AsyncRead + Unpin>(out: R, stdout: bool, tail: Arc<Mutex<Vec<String>>>, tx: tokio::sync::mpsc::Sender<(String, bool)>, watch: Arc<dyn Fn(&str) + Send + Sync>) {
    let mut lines = BufReader::new(out).lines();
    while let Ok(Some(l)) = lines.next_line().await {
        watch(&l);
        {
            let line = redact(&l);
            if *VERBOSE {
                tracing::info!(target: "tailcat", "{line}");
            }
            let mut t = tail.lock().unwrap();
            t.push(line);
            if t.len() > TAIL_LINES {
                let n = t.len() - TAIL_LINES;
                t.drain(..n);
            }
        }
        // 等待地址的调用方可能已经返回：之后只需要记录输出与路径变化
        let _ = tx.send((l, stdout)).await;
    }
}

fn name_of(cmd: &Command) -> String {
    cmd.as_std().get_program().to_string_lossy().to_string()
}

/// 输出里的 tailcat 地址相当于钥匙：只留开头
pub fn redact(line: &str) -> String {
    let b = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b't' && b.get(i + 1) == Some(&b'c') {
            let mut j = i + 2;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'-' || b[j] == b'_') {
                j += 1;
            }
            if j - i >= 40 {
                out.push_str("tc…");
                i = j;
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Windows：把子进程放进“随句柄关闭而结束”的作业对象。DroidBridge 被强制结束时句柄由系统关闭，子进程不会留下来
#[cfg(windows)]
fn kill_with_parent(child: &Child) -> Option<usize> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    };
    let Some(raw) = child.raw_handle() else { return None };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const _, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32) != 0
            && AssignProcessToJobObject(job, raw as HANDLE) != 0;
        if ok {
            Some(job as usize)
        } else {
            windows_sys::Win32::Foundation::CloseHandle(job);
            None
        }
    }
}

// ---------------------------------------------------------------- tailcat

/// 地址格式：以 tc 开头，只含字母、数字、- 和 _
pub fn valid_address(s: &str) -> bool {
    let s = s.trim();
    (20..=512).contains(&s.len()) && s.starts_with("tc") && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub struct Tailcat {
    exe: PathBuf,
    /// 找不到时给用户看的查找位置（程序目录下的几个候选，不列 PATH 里的每一项）
    searched: Vec<PathBuf>,
}

impl Tailcat {
    /// 查找 tailcat：环境变量 DROIDBRIDGE_TAILCAT → 程序目录下的 tailcat/（含 macOS .app Resources） → 程序目录 → PATH
    pub fn find() -> Self {
        let exe_name = if cfg!(windows) { "tailcat.exe" } else { "tailcat" };
        let mut candidates = Vec::new();
        let mut searched = Vec::new();
        if let Some(p) = std::env::var_os("DROIDBRIDGE_TAILCAT").filter(|p| !p.is_empty()) {
            let p = PathBuf::from(p);
            searched.push(p.clone());
            candidates.push(p);
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                // macOS 应用包：Contents/MacOS/程序 → Contents/Resources/tailcat
                for rel in [["tailcat", exe_name].as_slice().join("/"), ["../Resources/tailcat", exe_name].join("/"), exe_name.to_string()] {
                    let p = dir.join(&rel);
                    searched.push(p.clone());
                    candidates.push(p);
                }
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                if !dir.as_os_str().is_empty() {
                    candidates.push(dir.join(exe_name));
                }
            }
        }
        let exe = candidates.into_iter().find(|p| p.is_file());
        if exe.is_none() {
            let shown: Vec<String> = searched.iter().map(|p| p.display().to_string()).collect();
            tracing::warn!(target: "tailcat", "tailcat not found; looked at {} and PATH", shown.join(", "));
        }
        Self { exe: exe.unwrap_or_else(|| PathBuf::from(exe_name)), searched }
    }

    /// 测试用：指定可执行文件路径，不查找
    #[cfg(test)]
    pub(crate) fn at(exe: impl Into<PathBuf>) -> Self {
        Self { exe: exe.into(), searched: Vec::new() }
    }

    /// 找不到 tailcat 时的说明：列出查找过的位置，提示环境变量
    fn missing_error(&self) -> String {
        let shown: Vec<String> = self.searched.iter().map(|p| p.display().to_string()).collect();
        tr!(
            "找不到 tailcat（应随 DroidBridge 一起发布），查找过：{}；也可以用环境变量 DROIDBRIDGE_TAILCAT 指定它的路径",
            "tailcat was not found (it ships with DroidBridge); looked in {} ; set the DROIDBRIDGE_TAILCAT environment variable to its path",
            shown.join("; ")
        )
    }

    fn command(&self) -> Command {
        let mut c = Command::new(&self.exe);
        // 自建中继：环境变量 DROIDBRIDGE_TAILCAT_DERPMAP 指定中继列表地址
        if let Some(url) = std::env::var("DROIDBRIDGE_TAILCAT_DERPMAP").ok().filter(|u| !u.trim().is_empty()) {
            c.arg(format!("--derpmap-url={}", url.trim()));
        }
        c
    }
}

impl Default for Tailcat {
    fn default() -> Self {
        Self::find()
    }
}

/// tailcat --verbose 的输出里，连接路径的变化：
/// `magicsock: disco: node [x] now using 10.0.0.1:41641`（转为直连）、`new contact: peer=[x] ... via=direct` / `via=derp`
fn tailcat_path(line: &str) -> Option<LinkPath> {
    if let Some(rest) = line.split("now using ").nth(1) {
        let first = rest.split_whitespace().next()?;
        if first.parse::<std::net::SocketAddr>().is_ok() {
            return Some(LinkPath::Direct);
        }
    }
    if line.contains("new contact: peer=") {
        if line.contains("via=direct") {
            return Some(LinkPath::Direct);
        }
        if line.contains("via=derp") {
            return Some(LinkPath::Relay);
        }
    }
    None
}

/// tailcat 保存客户端身份密钥的位置（与 tailcat 的 keyPath 一致）
fn tailcat_client_key_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| {
            let mut p = PathBuf::from(h);
            if cfg!(target_os = "macos") {
                p.push("Library/Application Support");
            } else {
                p.push(".config");
            }
            p
        }));
    base.map(|b| b.join("tailcat").join("keys").join("client-default.private.json"))
}

impl Link for Tailcat {
    fn name(&self) -> &'static str {
        "tailcat"
    }

    /// tailcat --verbose 的输出
    fn path_from_output(&self, line: &str) -> Option<LinkPath> {
        tailcat_path(line)
    }

    /// `tailcat genkey --client --key=client-default`：第一次生成并打印公钥；已存在时从密钥文件里读
    fn client_key(&self) -> Option<String> {
        if !self.check().is_ok() {
            return None;
        }
        let mut c = std::process::Command::new(&self.exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0800_0000);
        }
        if let Some(url) = std::env::var("DROIDBRIDGE_TAILCAT_DERPMAP").ok().filter(|u| !u.trim().is_empty()) {
            c.arg(format!("--derpmap-url={}", url.trim()));
        }
        let out = c.args(["genkey", "--client", "--key=client-default"]).output().ok()?;
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if let Some(k) = text.lines().map(str::trim).find(|l| l.starts_with("nodekey:") && self.valid_client_key(l)) {
            return Some(k.to_string());
        }
        let file = std::fs::read_to_string(tailcat_client_key_path()?).ok()?;
        let v: serde_json::Value = serde_json::from_str(&file).ok()?;
        v.get("Public")?.get("ServerPublic")?.as_str().filter(|k| self.valid_client_key(k)).map(String::from)
    }

    /// 公钥形如 nodekey:<64 位十六进制>
    fn valid_client_key(&self, k: &str) -> bool {
        let Some(hex) = k.trim().strip_prefix("nodekey:") else { return false };
        hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit())
    }

    fn check(&self) -> Result<(), String> {
        if self.exe.is_file() {
            Ok(())
        } else {
            Err(self.missing_error())
        }
    }

    /// `tailcat serve --key=new --json 8730:127.0.0.1:<port>`：对外固定是对方的 8730 端口，转到这里给的入口端口；
    /// 临时密钥，进程结束地址即失效；地址以 JSON 写到 stdout
    fn publish(&self, port: u16, allow: Vec<String>) -> BoxFut<'_, Result<Published, String>> {
        Box::pin(async move {
            self.check()?;
            let mut c = self.command();
            c.args(["serve", "--key=new", "--json"]);
            if *VERBOSE {
                c.arg("--verbose");
            }
            // 只允许指定的电脑：对方的公钥（tailcat 的 --allow）
            let allow: Vec<String> = allow.into_iter().filter(|k| self.valid_client_key(k)).collect();
            if !allow.is_empty() {
                c.arg(format!("--allow={}", allow.join(",")));
            }
            c.arg(format!("{REMOTE_PORT}:127.0.0.1:{port}"));
            let (proc, address) = Proc::start(c, |line, stdout| {
                if !stdout {
                    return None;
                }
                let v: serde_json::Value = serde_json::from_str(line).ok()?;
                v.get("listenAddr")?.as_str().filter(|a| valid_address(a)).map(String::from)
            }, |_| {}) 
            .await?;
            Ok(Published { address, proc })
        })
    }

    /// `tailcat forward --verbose <address> <port>:<remote_port>`：
    /// 不指定 --key，这样已生成 `client-default` 密钥时会自动使用（配合对方的 `--allow`），否则使用临时密钥；
    /// 本地端口为 0 时由系统分配，监听后把端口写到 stderr；`prefer_port` 非 0 且绑定失败时退回 0 重新分配
    fn forward(&self, address: String, remote_port: u16, prefer_port: u16) -> BoxFut<'_, Result<Forwarded, String>> {
        Box::pin(async move {
            self.check()?;
            if !valid_address(&address) {
                return Err(tr!("跨网络地址格式不正确", "Invalid cross-network address"));
            }
            let addr = address.trim().to_string();
            let start_once = |local_pref: u16| {
                let mut c = self.command();
                // 输出里的路径信息（直连 / 中继）只有 --verbose 才有
                c.args(["forward", "--verbose"]);
                c.arg(&addr).arg(format!("{local_pref}:{remote_port}"));
                let path = Arc::new(Mutex::new(LinkPath::Unknown));
                let watch_path = path.clone();
                async move {
                    let (proc, port) = Proc::start(c, |line, stdout| {
                        if stdout {
                            return None;
                        }
                        let rest = line.trim().strip_prefix("# forwarding ")?;
                        let host = rest.split_whitespace().next()?;
                        let port = host.rsplit_once(':')?.1.parse::<u16>().ok()?;
                        Some(port.to_string())
                    }, move |line| {
                        if let Some(p) = tailcat_path(line) {
                            *watch_path.lock().unwrap() = p;
                        }
                    })
                    .await?;
                    let local_port = port.parse().unwrap_or(0);
                    if local_port == 0 {
                        return Err(tr!("tailcat 没有报告本地端口", "tailcat did not report a local port"));
                    }
                    Ok(Forwarded { local_port, proc, path })
                }
            };
            match start_once(prefer_port).await {
                Ok(fwd) => Ok(fwd),
                Err(_) if prefer_port != 0 => start_once(0).await,
                Err(e) => Err(e),
            }
        })
    }
}

/// 从一行输出里取 tailcat 的监听地址（`{"listenAddr": ...}`）
#[allow(dead_code)]
fn parse_listen_addr(line: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    v.get("listenAddr")?.as_str().filter(|a| valid_address(a)).map(String::from)
}

/// 从一行输出里取 tailcat forward 的本地端口（`# forwarding 127.0.0.1:1234 -> remote ...`）
#[allow(dead_code)]
fn parse_forward_port(line: &str) -> Option<u16> {
    let rest = line.trim().strip_prefix("# forwarding ")?;
    rest.split_whitespace().next()?.rsplit_once(':')?.1.parse().ok()
}

// ---------------------------------------------------------------- 管理

#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum State {
    Starting,
    Running,
    /// 启动失败或进程意外退出
    #[serde(rename = "failed")]
    Failed,
}

impl State {
    fn as_str(&self) -> &'static str {
        match self {
            State::Starting => "starting",
            State::Running => "running",
            State::Failed => "failed",
        }
    }
}

struct Publish {
    proc: Option<Proc>,
    address: String,
    state: State,
    error: Option<String>,
}

struct Forward {
    address: String,
    local_port: u16,
    proc: Option<Proc>,
    path: Arc<Mutex<LinkPath>>,
    state: State,
    error: Option<String>,
}

/// 本机的发布与各远程电脑的连接
pub struct Manager {
    link: Arc<dyn Link>,
    ingress: Mutex<u16>,
    publish: AsyncMutex<Publish>,
    forwards: AsyncMutex<HashMap<String, Forward>>,
}

impl Manager {
    pub fn new(link: Arc<dyn Link>) -> Self {
        Self {
            link,
            ingress: Mutex::new(0),
            publish: AsyncMutex::new(Publish { proc: None, address: String::new(), state: State::Failed, error: None }),
            forwards: AsyncMutex::new(HashMap::new()),
        }
    }

    /// 跨网络入口端口（由 start 绑定）
    pub fn set_ingress_port(&self, port: u16) {
        *self.ingress.lock().unwrap() = port;
    }

    pub fn link_name(&self) -> &'static str {
        self.link.name()
    }

    /// 实现是否可用（例如 tailcat 可执行文件是否存在）
    pub fn link_available(&self) -> bool {
        self.link.check().is_ok()
    }

    /// 本机发布状态（给界面）
    pub async fn publish_json(&self) -> serde_json::Value {
        let p = self.publish.lock().await;
        serde_json::json!({
            "state": p.state.as_str(),
            "address": p.address,
            "error": p.error,
        })
    }

    /// 打开或关闭本机发布
    pub async fn set_enabled(self: &Arc<Self>, st: &AppState, on: bool) -> Result<(), String> {
        st.access.set_cross_network(on)?;
        if on {
            self.start_publish(st).await
        } else {
            self.stop_publish().await;
            Ok(())
        }
    }

    /// 结束发布进程：旧地址随之失效
    pub async fn stop_publish(&self) {
        let mut p = self.publish.lock().await;
        if let Some(mut proc) = p.proc.take() {
            proc.kill();
            let _ = proc.wait().await;
        }
        p.address.clear();
        p.state = State::Failed;
        p.error = None;
    }

    pub async fn start_publish(self: &Arc<Self>, st: &AppState) -> Result<(), String> {
        self.stop_publish().await;
        let port = *self.ingress.lock().unwrap();
        let mut p = self.publish.lock().await;
        p.state = State::Starting;
        p.error = None;
        let started = self.link.publish(port, st.access.link_allow()).await;
        match started {
            Ok(publ) => {
                p.proc = Some(publ.proc);
                p.address = publ.address;
                p.state = State::Running;
                tracing::info!("cross-network publishing enabled via {}", self.link.name());
                drop(p);
                // 只拿弱引用：程序退出、状态释放时，子进程随之结束
                let weak = Arc::downgrade(&st.links);
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(WATCH_INTERVAL).await;
                        let Some(m) = weak.upgrade() else { break };
                        let mut p = m.publish.lock().await;
                        let alive = p.proc.as_mut().is_some_and(|c| c.running());
                        if !alive {
                            if p.state == State::Running {
                                p.state = State::Failed;
                                p.error = Some(tr!("tailcat 已意外退出，地址失效", "tailcat exited unexpectedly; the address no longer works"));
                            }
                            break;
                        }
                    }
                });
                Ok(())
            }
            Err(e) => {
                p.state = State::Failed;
                p.error = Some(e.clone());
                Err(e)
            }
        }
    }

    /// 程序启动时：为列表里用跨网络地址添加的远程电脑重建连接
    pub async fn restore(self: &Arc<Self>, st: &AppState) {
        for peer in st.peers.list_all().await {
            if let Some(address) = &peer.link {
                let _ = self.start_forward(st, &peer.id, address).await;
            }
        }
    }

    /// 为远程电脑 `id` 启动（或重启）到 `address` 的连接；成功后把它的地址改为本机的转发端口
    pub async fn start_forward(self: &Arc<Self>, st: &AppState, id: &str, address: &str) -> Result<u16, String> {
        let Some(peer) = st.peers.get(id).await else {
            return Err(tr!("远程电脑不存在", "Remote computer not found"));
        };
        let prefer = peer.addr.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok()).filter(|_| peer.addr.starts_with("127.0.0.1:")).unwrap_or(0);
        {
            let mut m = self.forwards.lock().await;
            if let Some(mut f) = m.remove(id) {
                if let Some(mut proc) = f.proc.take() {
                    proc.kill();
                    let _ = proc.wait().await;
                }
            }
            m.insert(id.to_string(), Forward { address: address.to_string(), local_port: 0, proc: None, path: Arc::new(Mutex::new(LinkPath::Unknown)), state: State::Starting, error: None });
        }
        let started = self.link.forward(address.to_string(), REMOTE_PORT, prefer).await;
        let mut m = self.forwards.lock().await;
        let Some(f) = m.get_mut(id) else { return Ok(0) };
        match started {
            Ok(fwd) => {
                f.proc = Some(fwd.proc);
                f.local_port = fwd.local_port;
                f.path = fwd.path;
                f.state = State::Running;
                let addr = format!("127.0.0.1:{}", fwd.local_port);
                drop(m);
                if addr != peer.addr {
                    let mut peer = peer.clone();
                    peer.addr = addr;
                    if let Err(e) = st.peers.update(peer).await {
                        tracing::warn!("save forwarded address: {e}");
                    }
                }
                tracing::info!("cross-network link to remote computer {id} is up on port {}", fwd.local_port);
                let weak = Arc::downgrade(&st.links);
                let id = id.to_string();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(WATCH_INTERVAL).await;
                        let Some(m) = weak.upgrade() else { break };
                        let mut m = m.forwards.lock().await;
                        let alive = m.get_mut(&id).is_some_and(|f| f.proc.as_mut().is_some_and(|c| c.running()));
                        if !alive {
                            if let Some(f) = m.get_mut(&id) {
                                if f.state == State::Running {
                                    f.state = State::Failed;
                                    f.error = Some(tr!("跨网络连接已断开", "The cross-network connection closed"));
                                }
                            }
                            break;
                        }
                    }
                });
                Ok(fwd.local_port)
            }
            Err(e) => {
                f.state = State::Failed;
                f.error = Some(e.clone());
                Err(e)
            }
        }
    }

    /// 删除远程电脑时结束它的连接
    pub async fn remove_forward(&self, id: &str) {
        if let Some(mut f) = self.forwards.lock().await.remove(id) {
            if let Some(mut proc) = f.proc.take() {
                proc.kill();
                let _ = proc.wait().await;
            }
        }
    }

    /// 某台远程电脑的连接状态（给界面）
    pub async fn forward_json(&self, id: &str, manage: bool) -> Option<serde_json::Value> {
        let m = self.forwards.lock().await;
        let f = m.get(id)?;
        Some(serde_json::json!({
            "kind": self.link.name(),
            "state": f.state.as_str(),
            "error": f.error,
            "port": f.local_port,
            "path": f.path.lock().unwrap().as_str(),
            // 走中继时的投屏上限 [码率, 帧率]（界面显示与按上限执行）
            "relay_limits": if *f.path.lock().unwrap() == LinkPath::Relay { Some(self.link.relay_limits()) } else { None },
            "address": if manage { Some(f.address.clone()) } else { None },
        }))
    }

    /// 某台远程电脑当前走中继时的投屏上限（码率, 帧率）；直连、路径未知或不是跨网络连接时为 None
    pub async fn stream_limits(&self, id: &str) -> Option<(u32, u32)> {
        let m = self.forwards.lock().await;
        let f = m.get(id)?;
        (*f.path.lock().unwrap() == LinkPath::Relay).then(|| self.link.relay_limits())
    }

    /// 本机作为连接方的公钥（交给对方，让对方只允许这台电脑连接）
    pub fn client_key(&self) -> Option<String> {
        self.link.client_key()
    }

    pub fn valid_client_key(&self, k: &str) -> bool {
        self.link.valid_client_key(k)
    }
}

/// 子进程的进程号（测试用）
#[cfg(test)]
impl Proc {
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! 假的 tailcat：行为由脚本旁的 fake.conf 决定（forward_port=、exit_after_ms=），用来测试进程管理
    use std::path::{Path, PathBuf};

    pub fn write(dir: &Path, conf: &str) -> PathBuf {
        let _ = std::fs::create_dir_all(dir);
        std::fs::write(dir.join("fake.conf"), conf).unwrap();
        if cfg!(windows) {
            let p = dir.join("tailcat.cmd");
            let script = "@echo off\r\n\
for /f \"usebackq tokens=1,* delims==\" %%a in (`type \"%~dp0fake.conf\"`) do if \"%%a\"==\"forward_port\" set PORT=%%b\r\n\
if \"%1\"==\"serve\" (\r\n  echo {\"listenAddr\":\"tcFAKE_SERVE_ADDRESS_0000000000000000000000000000000000000000\"}\r\n  goto run\r\n)\r\n\
if \"%1\"==\"forward\" (\r\n  echo # forwarding 127.0.0.1:%PORT% -^> remote localhost:8730 1>&2\r\n  findstr \"relay=1\" \"%~dp0fake.conf\" >nul && echo [v1] magicsock: new contact: peer=[x] usec=1 cached=false via=derp 1>&2\r\n  findstr \"direct=1\" \"%~dp0fake.conf\" >nul && echo [v1] magicsock: new contact: peer=[x] usec=1 cached=false via=direct 1>&2\r\n  goto run\r\n)\r\n\
exit /b 2\r\n\
:run\r\n\
findstr \"exit_after_ms\" \"%~dp0fake.conf\" >nul && ( ping -n 3 127.0.0.1 >nul & echo fake tailcat: giving up 1>&2 & exit /b 1 )\r\n\
ping -n 600 127.0.0.1 >nul\r\nexit /b 0\r\n";
            std::fs::write(&p, script).unwrap();
            p
        } else {
            let p = dir.join("tailcat");
            let script = "#!/bin/sh\n\
. \"$(dirname \"$0\")/fake.conf\"\n\
case \"$1\" in\n\
  serve) echo '{\"listenAddr\":\"tcFAKE_SERVE_ADDRESS_0000000000000000000000000000000000000000\"}' ;;\n\
  forward) echo \"# forwarding 127.0.0.1:$forward_port -> remote localhost:8730\" >&2;\n    [ -z \"$relay\" ] || echo '[v1] magicsock: new contact: peer=[x] usec=1 cached=false via=derp' >&2;\n    [ -z \"$direct\" ] || echo '[v1] magicsock: new contact: peer=[x] usec=1 cached=false via=direct' >&2 ;;\n\
  *) exit 2 ;;\n\
esac\n\
[ -z \"$exit_after_ms\" ] || { sleep \"$(echo \"$exit_after_ms\" | awk '{printf \"%.3f\", $1/1000}')\"; echo 'fake tailcat: giving up' >&2; exit 1; }\n\
sleep 600\n";
            std::fs::write(&p, script).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            p
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access, agent, discovery, logcat, plugins, scrcpy, wireless, Config};

    fn state(dir: PathBuf, link: Arc<dyn Link>) -> Arc<AppState> {
        let _ = std::fs::create_dir_all(&dir);
        let cfg = Config {
            bind: "127.0.0.1".into(),
            port: 0,
            https_port: 0,
            token: None,
            name: "LinkTest".into(),
            adb: "adb-not-installed".into(),
            data_dir: dir.clone(),
            server_jar: PathBuf::new(),
            discovery: false,
            media_dir: None,
            open: false,
            allow_hosts: vec![],
            no_plugins: false,
        };
        Arc::new(AppState {
            peers: peers::PeerStore::load(dir.join("peers.json")),
            jobs: std::sync::Mutex::new(HashMap::new()),
            discovery: discovery::Discovery::new(),
            wireless: wireless::Wireless::load(dir.join("wireless.json")),
            uids: std::sync::Mutex::new(HashMap::new()),
            media_dir_override: None,
            agent: agent::AgentState::default(),
            access: access::Access::load(&dir, vec![], &[]),
            plugins: plugins::Plugins::new(&dir),
            mirrors: scrcpy::Mirrors::default(),
            logs: logcat::Hub::default(),
            links: Arc::new(Manager::new(link)),
            cfg,
        })
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("droidbridge-link-{name}-{:08x}", crate::util::random_scid()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    fn fake_state(dir: &Path, conf: &str) -> Arc<AppState> {
        let exe = fake::write(dir, conf);
        state(dir.to_path_buf(), Arc::new(Tailcat::at(exe)))
    }

    /// 最多等 15 秒，直到 f() 为真；返回最后一位是否为真
    async fn wait_until(mut f: impl FnMut() -> bool) -> bool {
        for _ in 0..150 {
            if f() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        f()
    }

    fn pid_alive(pid: u32) -> bool {
        #[cfg(windows)]
        {
            let out = std::process::Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH"]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).contains(&pid.to_string())
        }
        #[cfg(not(windows))]
        {
            std::process::Command::new("kill").args(["-0", &pid.to_string()]).status().map(|s| s.success()).unwrap_or(false)
        }
    }

    /// 起一个作为“对方”的 DroidBridge，返回它的地址端口
    async fn remote_node(dir: PathBuf) -> u16 {
        let remote = state(dir, Arc::new(Tailcat::at("unused")));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // 对方通过跨网络入口接收连接：来源不是本机，需要令牌
        let app = crate::ingress_router(crate::router(remote.clone()));
        tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.unwrap() });
        port
    }

    async fn forward_pid(st: &AppState, id: &str) -> u32 {
        st.links.forwards.lock().await[id].proc.as_ref().and_then(|p| p.id()).unwrap()
    }

    #[test]
    fn relay_path_and_limits() {
        use super::LinkPath as P;
        assert_eq!(tailcat_path("[v1] magicsock: new contact: peer=[aB] usec=1 cached=false via=derp"), Some(P::Relay));
        assert_eq!(tailcat_path("[v1] magicsock: new contact: peer=[aB] usec=1 cached=false via=direct"), Some(P::Direct));
        assert_eq!(tailcat_path("magicsock: disco: node [aB] d:1 now using 192.0.2.10:41641 mtu=1360 tx=1"), Some(P::Direct));
        assert_eq!(tailcat_path("magicsock: derp route for [aB] set to derp-304 (their home)"), None);
        assert_eq!(tailcat_path("2026/12/05 netcheck: [v1] report: udp=true"), None);
        // 走中继时把码率和帧率限制在公共中继能承载的范围内；请求里没有的参数也补上
        let q = limit_stream_query(Some("serial=S1&bit_rate=8000000&max_fps=60&audio=1"), RELAY_BIT_RATE, RELAY_MAX_FPS).unwrap();
        let m = crate::util::parse_query(Some(&q));
        assert_eq!((m["bit_rate"].as_str(), m["max_fps"].as_str(), m["serial"].as_str(), m["audio"].as_str()), ("2000000", "15", "S1", "1"));
        let q = limit_stream_query(Some("serial=S1&bit_rate=1000000"), RELAY_BIT_RATE, RELAY_MAX_FPS).unwrap();
        let m = crate::util::parse_query(Some(&q));
        assert_eq!((m["bit_rate"].as_str(), m["max_fps"].as_str()), ("1000000", "15"), "低于上限的保持不变");
        assert!(limit_stream_query(None, 1, 2).unwrap().contains("bit_rate=1"));
        // 公钥格式
        let t = Tailcat::at("x");
        assert!(t.valid_client_key("nodekey:6478eeba76db90c2a08e90e4d544507085b6b36f41f3ed2dc56a396221373742"));
        assert!(!t.valid_client_key("nodekey:short"));
        assert!(!t.valid_client_key("m:abc"));
    }

    #[test]
    fn redact_and_parse() {
        assert_eq!(redact("# 🐈 Server listening with new address: tcAbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcdefghij"), "# 🐈 Server listening with new address: tc…");
        // 短的 tc 开头单词不是地址
        assert_eq!(redact("tcp 8080 tc: ok"), "tcp 8080 tc: ok");
        assert!(valid_address("tcFAKE_SERVE_ADDRESS_0000000000000000000000000000000000000000"));
        assert!(!valid_address("tc short"), "含空格");
        assert!(!valid_address("https://example.com/xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"), "不是 tc 开头");
        assert_eq!(parse_forward_port("# forwarding 127.0.0.1:52341 -> remote localhost:8730"), Some(52341));
        assert_eq!(parse_listen_addr(r#"{"listenAddr":"tcFAKE_SERVE_ADDRESS_0000000000000000000000000000000000000000"}"#).as_deref(), Some("tcFAKE_SERVE_ADDRESS_0000000000000000000000000000000000000000"));
    }

    #[tokio::test]
    async fn missing_tailcat() {
        let t = Tailcat::at("no-such-dir/tailcat");
        let err = t.check().unwrap_err();
        assert!(err.contains("DROIDBRIDGE_TAILCAT"), "{err}");
        // 提示里列出查找过的位置
        let t = Tailcat { exe: PathBuf::from("tailcat.exe"), searched: vec![PathBuf::from("C:/Apps/DroidBridge/tailcat/tailcat.exe")] };
        let err = t.check().unwrap_err();
        assert!(err.contains("C:/Apps/DroidBridge/tailcat/tailcat.exe"), "{err}");
        // find() 找到时记下程序目录下的候选位置，供找不到时提示
        let found = Tailcat::find();
        assert!(found.searched.iter().any(|p| p.ends_with("tailcat/tailcat.exe") || p.ends_with("tailcat/tailcat")), "{:?}", found.searched);
        // 没有可执行文件时打开发布：提示找不到，状态为失败
        let dir = tmp("missing");
        let st = state(dir.clone(), Arc::new(Tailcat::at("no-such-dir/tailcat")));
        st.links.set_ingress_port(8730);
        let err = st.links.set_enabled(&st, true).await.unwrap_err();
        assert!(err.contains("DROIDBRIDGE_TAILCAT"), "{err}");
        let j = st.links.publish_json().await;
        assert_eq!(j["state"], "failed", "{j}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 打开开关：启动子进程并给出地址；关闭：进程结束、地址清空
    #[tokio::test]
    async fn publish_start_and_stop() {
        let dir = tmp("pub");
        let st = fake_state(&dir, "forward_port=53000\n");
        st.links.set_ingress_port(8730);
        assert!(!st.access.cross_network(), "默认关闭");
        st.links.set_enabled(&st, true).await.unwrap();
        assert!(st.access.cross_network(), "开关写入设置");
        let j = st.links.publish_json().await;
        assert_eq!(j["state"], "running", "{j}");
        assert_eq!(j["address"], "tcFAKE_SERVE_ADDRESS_0000000000000000000000000000000000000000");
        let pid = st.links.publish.lock().await.proc.as_ref().and_then(|p| p.id()).expect("应有子进程");
        assert!(pid_alive(pid));
        st.links.set_enabled(&st, false).await.unwrap();
        assert!(!st.access.cross_network());
        let j = st.links.publish_json().await;
        assert_eq!(j["state"], "failed", "{j}");
        assert_eq!(j["address"], "", "关闭后地址清空");
        assert!(wait_until(|| !pid_alive(pid)).await, "关闭开关后子进程应结束");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 子进程意外退出：状态变为失败并给出原因
    #[tokio::test]
    async fn publish_process_exit_is_reported() {
        let dir = tmp("exit");
        let st = fake_state(&dir, "forward_port=53001\nexit_after_ms=200\n");
        st.links.set_ingress_port(8730);
        st.links.set_enabled(&st, true).await.unwrap();
        let ok = wait_until(|| st.links.publish.try_lock().map_or(false, |p| p.state == State::Failed)).await;
        assert!(ok, "子进程退出后状态应为失败");
        let j = st.links.publish_json().await;
        assert!(j["error"].as_str().is_some_and(|e| !e.is_empty()), "{j}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 进程管理器结束（程序退出）时子进程一并结束
    #[tokio::test]
    async fn processes_die_with_manager() {
        let dir = tmp("drop");
        let st = fake_state(&dir, "forward_port=53002\n");
        st.links.set_ingress_port(8730);
        st.links.set_enabled(&st, true).await.unwrap();
        let pid = st.links.publish.lock().await.proc.as_ref().and_then(|p| p.id()).unwrap();
        drop(st);
        assert!(wait_until(|| !pid_alive(pid)).await, "管理器释放后子进程应结束");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 从地址添加远程电脑：启动 forward、把 127.0.0.1:<端口> 作为地址保存；删除远程电脑时结束进程
    #[tokio::test]
    async fn forward_add_and_remove_peer() {
        let base = tmp("fwd");
        let port = remote_node(base.join("remote")).await;
        let st = fake_state(&base.join("local"), &format!("forward_port={port}\n"));
        let res = crate::save_link_peer(&st, None, "tcFAKE_REMOTE_ADDRESS_00000000000000000000000000000000000000", "Far PC", None).await.unwrap();
        assert_eq!(res["need_pair"], true, "对方需要批准：{res}");
        let id = res["id"].as_str().unwrap().to_string();
        let peer = st.peers.get(&id).await.unwrap();
        assert_eq!(peer.addr, format!("127.0.0.1:{port}"));
        assert_eq!(peer.link.as_deref(), Some("tcFAKE_REMOTE_ADDRESS_00000000000000000000000000000000000000"));
        let j = st.links.forward_json(&id, true).await.unwrap();
        assert_eq!((j["state"].as_str(), j["port"].as_u64()), (Some("running"), Some(port as u64)));
        let pid = forward_pid(&st, &id).await;
        assert!(pid_alive(pid));
        // 对方批准后可以像局域网的远程电脑一样使用；删除远程电脑时结束 forward 进程
        st.peers.remove(&id).await.unwrap();
        st.links.remove_forward(&id).await;
        assert!(wait_until(|| !pid_alive(pid)).await, "删除远程电脑后子进程应结束");
        assert!(st.links.forward_json(&id, true).await.is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 程序启动时重建连接：沿用上次的端口；forward 进程退出后状态为失败
    /// 走中继的连接：界面能看到路径，投屏请求被限制码率与帧率
    #[tokio::test]
    async fn forward_reports_relay_path() {
        let base = tmp("relay");
        let port = remote_node(base.join("remote")).await;
        let st = fake_state(&base.join("local"), &format!("forward_port={port}\nrelay=1\n"));
        let id = crate::save_link_peer(&st, None, "tcFAKE_REMOTE_ADDRESS_00000000000000000000000000000000000000", "Far PC", None).await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut ok = false;
        for _ in 0..50 {
            if st.links.stream_limits(&id).await == Some((RELAY_BIT_RATE, RELAY_MAX_FPS)) {
                ok = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(ok, "中继连接应给出投屏上限");
        let j = st.links.forward_json(&id, true).await.unwrap();
        assert_eq!(j["path"], "relay");
        // 直连：不限制
        let st2 = fake_state(&base.join("local2"), &format!("forward_port={port}\ndirect=1\n"));
        let id2 = crate::save_link_peer(&st2, None, "tcFAKE_REMOTE_ADDRESS_00000000000000000000000000000000000000", "Far PC", None).await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        for _ in 0..50 {
            if st2.links.forward_json(&id2, true).await.unwrap()["path"] == "direct" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(st2.links.stream_limits(&id2).await, None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn forward_restore_and_exit() {
        let base = tmp("restore");
        let port = remote_node(base.join("remote")).await;
        let dir = base.join("local");
        let st = fake_state(&dir, &format!("forward_port={port}\n"));
        let id = crate::save_link_peer(&st, None, "tcFAKE_REMOTE_ADDRESS_00000000000000000000000000000000000000", "Far PC", None).await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        let first_pid = forward_pid(&st, &id).await;
        drop(st);
        // 重新加载：按保存的记录重建连接，沿用上次的端口
        let st2 = fake_state(&dir, &format!("forward_port={port}\nexit_after_ms=300\n"));
        st2.links.restore(&st2).await;
        let j = st2.links.forward_json(&id, true).await.unwrap();
        assert_eq!(j["state"], "running", "{j}");
        assert_eq!(st2.peers.get(&id).await.unwrap().addr, format!("127.0.0.1:{port}"));
        assert!(!pid_alive(first_pid), "原来的管理器释放后旧进程已结束");
        // 进程退出后界面能看到断开
        let ok = wait_until(|| st2.links.forwards.try_lock().map_or(false, |m| m.get(&id).is_some_and(|f| f.state == State::Failed))).await;
        assert!(ok, "forward 进程退出后状态应为失败");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 添加失败（例如对方不是 DroidBridge）：回滚已写入的远程电脑记录，并停止 forward 进程
    #[tokio::test]
    async fn save_link_peer_rolls_back_on_failure() {
        let base = tmp("rollback");
        // 起一个返回非 DroidBridge JSON 的假 HTTP 服务，避免等 4 次超时
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route("/api/info", axum::routing::get(|| async { axum::Json(serde_json::json!({"app": "other"})) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let st = fake_state(&base.join("local"), &format!("forward_port={port}\n"));
        let err = crate::save_link_peer(&st, None, "tcFAKE_REMOTE_ADDRESS_00000000000000000000000000000000000000", "Bad PC", None).await.unwrap_err();
        assert!(err.contains("DroidBridge"), "{err}");
        assert!(st.peers.list_all().await.is_empty(), "失败后不应残留远程电脑记录");
        assert!(st.links.forwards.lock().await.is_empty(), "失败后不应残留 forward 进程");
        let _ = std::fs::remove_dir_all(&base);
    }
}
