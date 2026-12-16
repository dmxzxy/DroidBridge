//! Python 边车后端：定位解释器、拉起 `bridge.py`、用 NDJSON 收发请求、崩溃重启。
//!
//! 边车协议见 `docs/ios/PROTOCOL.md` 第 1 节。这里刻意与 `plugins/host.rs` 保持同一套
//! 思路（子进程 + 行分帧 + 看门狗 + 退避重启），但完全独立实现，互不影响。
//!
//! 解释器发现顺序（第一个能起来且 `pymobiledevice3` 可用的胜出）：
//! 1. `DROIDBRIDGE_IOS_BRIDGE`：直接给一个可执行文件（PyInstaller 打包版，无需 Python）
//! 2. `DROIDBRIDGE_IOS_PYTHON`：指定解释器
//! 3. `<data>/ios/venv`：`POST /api/ios/setup` 装出来的虚拟环境
//! 4. `python3` / `python` / `py -3`（系统解释器）

use crate::ios::backend::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{oneshot, Mutex};

/// 读 handshake 的超时（导入 pymobiledevice3 在慢机器上要 1-2 秒）
const READY_TIMEOUT: Duration = Duration::from_secs(25);
/// 普通请求超时
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// `start` 可能要先挂载开发者镜像（首次会下载/解压 DDI）
const START_TIMEOUT: Duration = Duration::from_secs(240);
/// `devices` 冷启动时要先 import pymobiledevice3（几秒），再读 lockdown，给足时间
const LIST_TIMEOUT: Duration = Duration::from_secs(45);
/// 熔断：60 秒内连续失败这么多次就停下来，等用户手动重试
const FAIL_WINDOW: Duration = Duration::from_secs(60);
const FAIL_MAX: u32 = 3;

/// 一次「怎么把边车跑起来」的候选。
#[derive(Debug, Clone)]
struct Launch {
    program: OsString,
    args: Vec<OsString>,
    /// 展示给用户看的解释器描述
    label: String,
}

/// 请求/响应的配对表
struct Chan {
    pending: StdMutex<HashMap<u64, oneshot::Sender<Result<Value, IosError>>>>,
    next: AtomicU64,
}

impl Chan {
    fn new() -> Self {
        Self { pending: StdMutex::new(HashMap::new()), next: AtomicU64::new(1) }
    }

    /// 子进程没了：把所有在等的人叫醒
    fn abort_all(&self, msg: &str) {
        let mut p = self.pending.lock().unwrap();
        for (_, tx) in p.drain() {
            let _ = tx.send(Err(IosError::new("crashed", msg.to_string())));
        }
    }
}

struct Running {
    stdin: Mutex<ChildStdin>,
    child: StdMutex<Option<Child>>,
    chan: Arc<Chan>,
    alive: Arc<AtomicBool>,
    reader: tokio::task::JoinHandle<()>,
    errlog: tokio::task::JoinHandle<()>,
    python: String,
    version: String,
}

impl Running {
    fn kill(&self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.start_kill();
        }
        self.reader.abort();
        self.errlog.abort();
        self.chan.abort_all(&tr!("iOS 边车已停止", "The iOS bridge was stopped"));
    }
}

pub struct Sidecar {
    data_dir: PathBuf,
    script: PathBuf,
    run: Mutex<Option<Arc<Running>>>,
    state: StdMutex<Runtime>,
    /// 最近失败时刻，用于熔断
    fails: StdMutex<Vec<Instant>>,
    /// 设备日志广播（边车发上来 → 所有观看者）
    logs_tx: tokio::sync::broadcast::Sender<LogEvent>,
    /// 每台设备的日志订阅者数量（最后一个离开时才通知边车停）
    log_users: StdMutex<HashMap<String, usize>>,
}

impl Sidecar {
    pub fn new(data_dir: PathBuf, script: PathBuf) -> Self {
        Self {
            data_dir,
            script,
            run: Mutex::new(None),
            state: StdMutex::new(Runtime::default()),
            fails: StdMutex::new(Vec::new()),
            logs_tx: tokio::sync::broadcast::channel(512).0,
            log_users: StdMutex::new(HashMap::new()),
        }
    }

    /// 当前状态（给 `/api/ios/status`）：纯读，不拉起进程。
    fn set_state(&self, state: &'static str, python: &str, version: &str, detail: String) {
        let mut s = self.state.lock().unwrap();
        s.state = state;
        if !python.is_empty() {
            s.python = python.to_string();
        }
        if !version.is_empty() {
            s.pymobiledevice3 = version.to_string();
        }
        s.detail = detail;
    }

    /// 装/修 venv：`python -m venv` + `pip install pymobiledevice3`。
    /// 已经有能用的解释器时直接返回（不重复装）。
    async fn install(&self) -> Result<(), IosError> {
        self.set_state("installing", "", "", tr!("正在准备 iOS 组件…", "Preparing the iOS component…").to_string());
        let venv = self.data_dir.join("venv");
        let venv_py = venv_python(&venv);
        if !venv_py.exists() {
            let base = base_python().ok_or_else(|| {
                IosError::new(
                    "no_python",
                    tr!(
                        "这台电脑上没有找到 Python 3。iOS 支持需要一个 Python 3.10+（可从 python.org 安装，或安装 Pane）。",
                        "Python 3 was not found on this computer. iOS support needs Python 3.10+."
                    ),
                )
            })?;
            let _ = tokio::fs::create_dir_all(&self.data_dir).await;
            let mut args: Vec<OsString> = base.1.iter().map(|s| OsString::from(*s)).collect();
            args.push(OsString::from("-m"));
            args.push(OsString::from("venv"));
            args.push(venv.clone().into_os_string());
            run_quiet(&base.0, &args, Duration::from_secs(180)).await.map_err(|e| {
                IosError::new("install_failed", tr!("创建 Python 虚拟环境失败：{e}", "Cannot create the Python environment: {e}", e = e))
            })?;
        }
        if !venv_py.exists() {
            return Err(IosError::new(
                "install_failed",
                tr!("虚拟环境里没有解释器，请删除 {d} 后重试", "The environment has no interpreter; delete {d} and retry", d = venv.display().to_string()),
            ));
        }
        // pip 装依赖（走网络；失败时把 pip 的尾巴给用户看）
        let venv_py_os = venv_py.clone().into_os_string();
        let out = run_capture(
            &venv_py_os,
            &[OsString::from("-m"), OsString::from("pip"), OsString::from("install"), OsString::from("--upgrade"), OsString::from("pymobiledevice3")],
            Duration::from_secs(600),
        )
        .await?;
        if !out.0 {
            let tail: String = out.1.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
            return Err(IosError::new(
                "install_failed",
                tr!("安装 pymobiledevice3 失败：{e}", "Installing pymobiledevice3 failed: {e}", e = tail),
            ));
        }
        self.set_state("absent", "", "", tr!("iOS 组件已安装", "The iOS component is installed").to_string());
        Ok(())
    }

    /// 启动并完成握手；返回可用的子进程。
    async fn spawn(&self) -> Result<Arc<Running>, IosError> {
        // 熔断：短时间连续失败就先不重试了（避免用户每点一次就拉一次进程）
        {
            let mut f = self.fails.lock().unwrap();
            f.retain(|t| t.elapsed() < FAIL_WINDOW);
            if f.len() as u32 >= FAIL_MAX {
                return Err(IosError::new(
                    "failed",
                    tr!(
                        "iOS 组件反复启动失败，请检查 Python 与 pymobiledevice3 的安装，然后重启 DroidBridge",
                        "The iOS component keeps failing to start; check Python and pymobiledevice3, then restart DroidBridge"
                    ),
                ));
            }
        }
        if !self.script.exists() {
            return Err(IosError::internal(tr!(
                "缺少边车脚本 {p}",
                "The bridge script {p} is missing",
                p = self.script.display().to_string()
            )));
        }
        self.set_state("starting", "", "", tr!("正在启动 iOS 组件…", "Starting the iOS component…").to_string());

        let mut last_err: Option<IosError> = None;
        for cand in self.launch_candidates() {
            match self.try_launch(&cand).await {
                Ok(run) => {
                    self.fails.lock().unwrap().clear();
                    self.set_state("ready", &run.python, &run.version, String::new());
                    tracing::info!("ios: bridge ready ({} / pymobiledevice3 {})", run.python, run.version);
                    return Ok(run);
                }
                Err(e) => {
                    tracing::debug!("ios: bridge candidate {:?} failed: {e}", cand.label);
                    last_err = Some(e);
                }
            }
        }
        let e = last_err.unwrap_or_else(|| {
            IosError::new("no_python", tr!("没有找到可用的 Python 解释器", "No usable Python interpreter was found"))
        });
        self.fails.lock().unwrap().push(Instant::now());
        let detail = e.msg.clone();
        let state = if e.needs_install() { "absent" } else { "failed" };
        self.set_state(state, "", "", detail);
        Err(e)
    }

    async fn try_launch(&self, cand: &Launch) -> Result<Arc<Running>, IosError> {
        let mut cmd = tokio::process::Command::new(&cand.program);
        cmd.args(&cand.args)
            .env("DROIDBRIDGE_IOS_DATA", self.data_dir.as_os_str())
            .env("PYTHONUNBUFFERED", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // 桌面版是 GUI 进程：别给 python 弹出黑色控制台
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd.spawn().map_err(|e| {
            IosError::new(
                "no_python",
                tr!("无法启动 {p}：{e}", "Cannot start {p}: {e}", p = cand.label, e = e),
            )
        })?;

        let stdout = child.stdout.take().ok_or_else(|| IosError::internal("no stdout"))?;
        let stderr = child.stderr.take().ok_or_else(|| IosError::internal("no stderr"))?;
        let stdin = child.stdin.take().ok_or_else(|| IosError::internal("no stdin"))?;

        // 等第一行 ready
        let mut reader = BufReader::new(stdout);
        let mut first = String::new();
        let hello = tokio::time::timeout(READY_TIMEOUT, reader.read_line(&mut first)).await;
        let line = match hello {
            Err(_) => {
                let _ = child.start_kill();
                return Err(IosError::new(
                    "timeout",
                    tr!(
                        "iOS 组件启动超时（{p} 没有响应）",
                        "The iOS component timed out starting up ({p})",
                        p = cand.label
                    ),
                ));
            }
            Ok(Err(e)) => {
                let _ = child.start_kill();
                return Err(IosError::internal(e.to_string()));
            }
            Ok(Ok(0)) => {
                let _ = child.start_kill();
                return Err(IosError::new(
                    "no_python",
                    tr!("{p} 启动后立刻退出", "{p} exited immediately", p = cand.label),
                ));
            }
            Ok(Ok(_)) => first.trim().to_string(),
        };
        let ready: Value = serde_json::from_str(&line).map_err(|_| {
            IosError::new(
                "internal",
                tr!("iOS 组件的握手信息无法解析：{l}", "Cannot parse the iOS component handshake: {l}", l = line),
            )
        })?;
        if ready.get("ev").and_then(Value::as_str) != Some("ready") {
            let _ = child.start_kill();
            return Err(IosError::internal(tr!(
                "iOS 组件握手异常：{l}",
                "Unexpected iOS component handshake: {l}",
                l = line
            )));
        }
        let version = ready.get("pymobiledevice3").and_then(Value::as_str).map(str::to_string);
        let python = ready.get("python").and_then(Value::as_str).unwrap_or(&cand.label).to_string();
        let Some(version) = version else {
            let err = ready.get("error").and_then(Value::as_str).unwrap_or("缺少 pymobiledevice3");
            let _ = child.start_kill();
            return Err(IosError::new(
                "needs_install",
                tr!("缺少 pymobiledevice3：{e}", "pymobiledevice3 is missing: {e}", e = err),
            ));
        };

        let chan = Arc::new(Chan::new());
        let alive = Arc::new(AtomicBool::new(true));

        // stdout 读循环
        let reader_chan = chan.clone();
        let reader_logs = self.logs_tx.clone();
        let reader_alive = alive.clone();
        let reader_task = tokio::spawn(async move {
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let text = line.trim_end_matches(['\r', '\n']);
                        if !text.trim().is_empty() {
                            dispatch(&reader_chan, &reader_logs, text);
                        }
                    }
                    Err(e) => {
                        tracing::debug!("ios: bridge stdout read error: {e}");
                        break;
                    }
                }
            }
            reader_alive.store(false, Ordering::Relaxed);
            reader_chan.abort_all(&tr!("iOS 边车已退出", "The iOS bridge exited"));
            tracing::warn!("ios: bridge stdout closed");
        });

        // stderr → 主进程日志
        let errlog = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = lines.next_line().await {
                let t = l.trim();
                if !t.is_empty() {
                    tracing::info!("ios-bridge: {t}");
                }
            }
        });

        Ok(Arc::new(Running {
            stdin: Mutex::new(stdin),
            child: StdMutex::new(Some(child)),
            chan,
            alive,
            reader: reader_task,
            errlog,
            python,
            version,
        }))
    }

    /// 拿一个能用的子进程；没起来就起。
    async fn ensure(&self) -> Result<Arc<Running>, IosError> {
        let mut guard = self.run.lock().await;
        if let Some(r) = guard.as_ref() {
            if r.alive.load(Ordering::Relaxed) {
                return Ok(r.clone());
            }
        }
        if let Some(old) = guard.take() {
            old.kill();
        }
        let run = self.spawn().await?;
        *guard = Some(run.clone());
        Ok(run)
    }

    /// 发一个请求并等响应。
    async fn call(&self, m: &str, params: Value, timeout: Duration) -> Result<Value, IosError> {
        let run = self.ensure().await?;
        let id = run.chan.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        run.chan.pending.lock().unwrap().insert(id, tx);

        let mut msg = json!({"id": id, "m": m});
        if let (Some(dst), Some(src)) = (msg.as_object_mut(), params.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        let line = format!("{msg}\n");
        if let Err(e) = run.stdin.lock().await.write_all(line.as_bytes()).await {
            run.alive.store(false, Ordering::Relaxed);
            run.chan.pending.lock().unwrap().remove(&id);
            return Err(IosError::new(
                "crashed",
                tr!("无法向 iOS 边车发送请求：{e}", "Cannot send to the iOS bridge: {e}", e = e),
            ));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(IosError::new(
                "crashed",
                tr!("iOS 边车没有回应", "The iOS bridge did not reply"),
            )),
            Err(_) => {
                run.chan.pending.lock().unwrap().remove(&id);
                Err(IosError::new(
                    "timeout",
                    tr!("iOS 操作超时（{m}）", "The iOS operation timed out ({m})", m = m),
                ))
            }
        }
    }

    fn launch_candidates(&self) -> Vec<Launch> {
        let mut out = Vec::new();
        // 1) 直接给可执行文件（PyInstaller 版边车）
        if let Some(exe) = std::env::var_os("DROIDBRIDGE_IOS_BRIDGE").filter(|v| !v.is_empty()) {
            out.push(Launch { program: exe.clone(), args: vec![], label: exe.to_string_lossy().into_owned() });
        }
        let script = self.script.clone().into_os_string();
        // 2) 指定解释器
        if let Some(py) = std::env::var_os("DROIDBRIDGE_IOS_PYTHON").filter(|v| !v.is_empty()) {
            let label = py.to_string_lossy().into_owned();
            out.push(Launch { program: py, args: vec![OsString::from("-u"), script.clone()], label });
        }
        // 3) 自己的 venv
        let venv_py = venv_python(&self.data_dir.join("venv"));
        if venv_py.exists() {
            let label = venv_py.to_string_lossy().into_owned();
            out.push(Launch { program: venv_py.into_os_string(), args: vec![OsString::from("-u"), script.clone()], label });
        }
        // 4) 系统解释器
        if let Some((prog, pre)) = base_python() {
            let mut args: Vec<OsString> = pre.iter().map(OsString::from).collect();
            args.push(OsString::from("-u"));
            args.push(script.clone());
            out.push(Launch { program: prog.clone(), args, label: prog.to_string_lossy().into_owned() });
        }
        out
    }
}

/// 解析一行 JSON：响应 → 唤醒等待者；事件 → 日志 / 设备日志广播。
fn dispatch(chan: &Arc<Chan>, logs: &tokio::sync::broadcast::Sender<LogEvent>, line: &str) {
    let v: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => {
            // 边车往 stdout 写了非 JSON：只记日志，别把进程搞挂
            tracing::warn!("ios-bridge stdout: {line}");
            return;
        }
    };
    if let Some(id) = v.get("id").and_then(Value::as_u64) {
        let tx = chan.pending.lock().unwrap().remove(&id);
        if let Some(tx) = tx {
            let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let res = if ok {
                Ok(v.get("r").cloned().unwrap_or(Value::Null))
            } else {
                let msg = match v.get("e").and_then(Value::as_str) {
                    Some(s) => s.to_string(),
                    None => tr!("iOS 边车返回了错误", "The iOS bridge reported an error"),
                };
                Err(IosError::new(v.get("code").and_then(Value::as_str).unwrap_or("internal"), msg))
            };
            let _ = tx.send(res);
        }
        return;
    }
    match v.get("ev").and_then(Value::as_str) {
        Some("log") => {
            let msg = v.get("msg").and_then(Value::as_str).unwrap_or("");
            tracing::info!("ios-bridge: {msg}");
        }
        // 设备日志：边车攒批发上来，原样转给所有观看者
        Some("syslog") => {
            let udid = v.get("udid").and_then(Value::as_str).unwrap_or("").to_string();
            if udid.is_empty() {
                return;
            }
            if v.get("end").and_then(Value::as_bool).unwrap_or(false) {
                let msg = v.get("msg").and_then(Value::as_str).unwrap_or("").to_string();
                let _ = logs.send(LogEvent::End { udid, msg });
            } else if let Some(arr) = v.get("lines").and_then(Value::as_array) {
                let lines: Vec<String> = arr.iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
                if !lines.is_empty() {
                    let dropped = v.get("d").and_then(Value::as_u64).unwrap_or(0);
                    let _ = logs.send(LogEvent::Lines { udid, lines, dropped });
                }
            }
        }
        Some("ready") => {}
        // 当前应用 / 应用表：前端日志面板用来"只看这个应用"
        Some("app") => {
            let udid = v.get("udid").and_then(Value::as_str).unwrap_or("").to_string();
            if udid.is_empty() {
                return;
            }
            let app = json!({
                "bundle": v.get("bundle").cloned().unwrap_or(Value::Null),
                "name": v.get("name").cloned().unwrap_or(Value::Null),
                "exe": v.get("exe").cloned().unwrap_or(Value::Null),
                "pid": v.get("pid").cloned().unwrap_or(Value::Null),
            });
            let _ = logs.send(LogEvent::App { udid, app });
        }
        Some("apps") => {
            let udid = v.get("udid").and_then(Value::as_str).unwrap_or("").to_string();
            let apps = v.get("apps").cloned().unwrap_or_else(|| json!([]));
            if !udid.is_empty() {
                let _ = logs.send(LogEvent::Apps { udid, apps });
            }
        }
        Some(other) => tracing::debug!("ios-bridge event {other}: {v}"),
        None => tracing::debug!("ios-bridge: {v}"),
    }
}

impl IosBackend for Sidecar {
    fn list(&self) -> BackendFuture<'_, Vec<IosDevice>> {
        Box::pin(async move {
            let v = self.call("devices", json!({}), LIST_TIMEOUT).await?;
            let list = v.get("devices").cloned().unwrap_or_else(|| json!([]));
            serde_json::from_value::<Vec<IosDevice>>(list)
                .map_err(|e| IosError::internal(tr!("设备列表解析失败：{e}", "Cannot parse the device list: {e}", e = e)))
        })
    }

    fn start(&self, udid: &str, transport: Transport) -> BackendFuture<'_, SessionStart> {
        let udid = udid.to_string();
        Box::pin(async move {
            let v = self
                .call("start", json!({"udid": udid, "transport": transport.as_str()}), START_TIMEOUT)
                .await?;
            serde_json::from_value::<SessionStart>(v)
                .map_err(|e| IosError::internal(tr!("串流会话信息解析失败：{e}", "Cannot parse the session info: {e}", e = e)))
        })
    }

    fn stop(&self, session: &str) -> BackendFuture<'_, ()> {
        let session = session.to_string();
        Box::pin(async move {
            self.call("stop", json!({"session": session}), CALL_TIMEOUT).await.map(|_| ())
        })
    }

    fn status(&self) -> BackendFuture<'_, BridgeStatus> {
        Box::pin(async move {
            let v = self.call("status", json!({}), CALL_TIMEOUT).await?;
            serde_json::from_value::<BridgeStatus>(v)
                .map_err(|e| IosError::internal(tr!("状态解析失败：{e}", "Cannot parse the status: {e}", e = e)))
        })
    }

    fn pair_wifi(&self, udid: &str) -> BackendFuture<'_, bool> {
        let udid = udid.to_string();
        Box::pin(async move {
            let v = self.call("pair_wifi", json!({"udid": udid}), Duration::from_secs(60)).await?;
            Ok(v.get("paired").and_then(Value::as_bool).unwrap_or(false))
        })
    }

    fn screenshot(&self, session: &str) -> BackendFuture<'_, Vec<u8>> {
        let session = session.to_string();
        Box::pin(async move {
            let v = self.call("screenshot", json!({"session": session}), Duration::from_secs(30)).await?;
            let b64 = v
                .get("png")
                .and_then(Value::as_str)
                .ok_or_else(|| IosError::new("no_screenshot", tr!("这台 iPhone 不支持截图", "This iPhone does not support screenshots")))?;
            base64_decode(b64)
                .ok_or_else(|| IosError::new("no_screenshot", tr!("截图数据无法解码", "The screenshot data could not be decoded")))
        })
    }

    fn setup(&self) -> BackendFuture<'_, ()> {
        Box::pin(async move {
            // 先看系统里是不是已经有能用的解释器：有就当无事发生
            if let Ok(run) = self.ensure().await {
                if !run.version.is_empty() {
                    return Ok(());
                }
            }
            self.install().await
        })
    }

    fn runtime(&self) -> Runtime {
        self.state.lock().unwrap().clone()
    }

    fn log_start(&self, udid: &str) -> BackendFuture<'_, ()> {
        let udid = udid.to_string();
        Box::pin(async move {
            let first = {
                let mut users = self.log_users.lock().unwrap();
                let n = users.entry(udid.clone()).or_insert(0);
                *n += 1;
                *n == 1
            };
            if first {
                if let Err(e) = self.call("log_start", json!({"udid": udid}), CALL_TIMEOUT).await {
                    self.log_users.lock().unwrap().remove(&udid);
                    return Err(e);
                }
            }
            Ok(())
        })
    }

    fn log_stop(&self, udid: &str) -> BackendFuture<'_, ()> {
        let udid = udid.to_string();
        Box::pin(async move {
            let last = {
                let mut users = self.log_users.lock().unwrap();
                match users.get_mut(&udid) {
                    Some(n) if *n > 1 => {
                        *n -= 1;
                        false
                    }
                    Some(_) => {
                        users.remove(&udid);
                        true
                    }
                    None => false,
                }
            };
            if last {
                let _ = self.call("log_stop", json!({"udid": udid}), CALL_TIMEOUT).await;
            }
            Ok(())
        })
    }

    fn log_console(&self, udid: &str, bundle: &str, exe: &str) -> BackendFuture<'_, ()> {
        let udid = udid.to_string();
        let bundle = bundle.to_string();
        let exe = exe.to_string();
        Box::pin(async move {
            let _ = self
                .call("log_console", json!({"udid": udid, "bundle": bundle, "exe": exe}), CALL_TIMEOUT)
                .await?;
            Ok(())
        })
    }

    fn raw_call(&self, method: &str, params: serde_json::Value) -> BackendFuture<'_, serde_json::Value> {
        let method = method.to_string();
        Box::pin(async move { self.call(&method, params, Duration::from_secs(60)).await })
    }

    fn logs(&self) -> tokio::sync::broadcast::Receiver<LogEvent> {
        self.logs_tx.subscribe()
    }
}

/// 关掉边车（进程退出时用；现在由 `kill_on_drop` 兜底，这里给显式关闭留个口子）
impl Sidecar {
    pub async fn shutdown(&self) {
        if let Some(r) = self.run.lock().await.take() {
            r.kill();
        }
    }
}

fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        let p3 = venv.join("bin").join("python3");
        if p3.exists() {
            p3
        } else {
            venv.join("bin").join("python")
        }
    }
}

/// 系统基础解释器：`(程序, 前置参数)`。`py -3` 只在 Windows 上有。
fn base_python() -> Option<(OsString, Vec<&'static str>)> {
    #[cfg(windows)]
    {
        if which("py") {
            return Some((OsString::from("py"), vec!["-3"]));
        }
    }
    if which("python3") {
        return Some((OsString::from("python3"), vec![]));
    }
    if which("python") {
        return Some((OsString::from("python"), vec![]));
    }
    None
}

/// PATH 里有没有这个可执行文件（用 `--version` 试跑一次，成本可接受且跨平台可靠）。
fn which(name: &str) -> bool {
    let mut cmd = std::process::Command::new(name);
    cmd.arg("--version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

async fn run_quiet(program: &OsString, args: &[OsString], timeout: Duration) -> Result<(), String> {
    let (ok, _) = run_capture_impl(program, args, timeout, false).await?;
    if ok {
        Ok(())
    } else {
        Err(tr!("命令执行失败", "The command failed").to_string())
    }
}

async fn run_capture(program: &OsString, args: &[OsString], timeout: Duration) -> Result<(bool, String), String> {
    run_capture_impl(program, args, timeout, true).await
}

async fn run_capture_impl(program: &OsString, args: &[OsString], timeout: Duration, capture: bool) -> Result<(bool, String), String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(if capture { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stderr(if capture { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| tr!("命令超时", "The command timed out").to_string())?
        .map_err(|e| e.to_string())?;
    let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
    if text.trim().is_empty() {
        text = String::from_utf8_lossy(&out.stdout).into_owned();
    }
    Ok((out.status.success(), text))
}

/// 没有 base64 crate：边车截图用标准字母表、无换行，自己解就够。
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut rev = [255u8; 256];
    for (i, &c) in TABLE.iter().enumerate() {
        rev[c as usize] = i as u8;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4 + 3);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for &b in s.as_bytes() {
        if b == b'=' || b == b'\n' || b == b'\r' || b == b' ' {
            continue;
        }
        let v = rev[b as usize];
        if v == 255 {
            return None;
        }
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        // "PNG" 的前几个字节
        assert_eq!(base64_decode("iVBORw0KGgo=").unwrap(), b"\x89PNG\r\n\x1a\n");
        assert_eq!(base64_decode("").unwrap(), Vec::<u8>::new());
        assert!(base64_decode("!!!!").is_none());
    }

    #[test]
    fn venv_python_paths() {
        let p = venv_python(Path::new("/tmp/venv"));
        if cfg!(windows) {
            assert!(p.ends_with("Scripts/python.exe") || p.ends_with("Scripts\\python.exe") || p.to_string_lossy().contains("Scripts"));
        } else {
            assert!(p.to_string_lossy().ends_with("python3") || p.to_string_lossy().ends_with("python"));
        }
    }

    #[test]
    fn dispatch_resolves_pending() {
        let chan = Arc::new(Chan::new());
        let (logs, _rx) = tokio::sync::broadcast::channel(8);
        let (tx, mut rx) = oneshot::channel();
        chan.pending.lock().unwrap().insert(7, tx);
        dispatch(&chan, &logs, r#"{"id":7,"ok":true,"r":{"port":9999}}"#);
        let got = rx.try_recv().unwrap().unwrap();
        assert_eq!(got["port"], 9999);
        // 事件行不进 pending，也不 panic
        dispatch(&chan, &logs, r#"{"ev":"log","msg":"hi"}"#);
        dispatch(&chan, &logs, "not json");
    }

    #[test]
    fn dispatch_maps_error_code() {
        let chan = Arc::new(Chan::new());
        let (logs, _rx) = tokio::sync::broadcast::channel(8);
        let (tx, mut rx) = oneshot::channel();
        chan.pending.lock().unwrap().insert(3, tx);
        dispatch(&chan, &logs, r#"{"id":3,"ok":false,"code":"developer_mode","e":"打开开发者模式"}"#);
        let err = rx.try_recv().unwrap().unwrap_err();
        assert_eq!(err.code, "developer_mode");
        assert_eq!(err.msg, "打开开发者模式");
    }

    /// syslog 事件必须原样进广播通道（前端日志面板就靠它）
    #[test]
    fn dispatch_forwards_syslog() {
        let chan = Arc::new(Chan::new());
        let (logs, mut rx) = tokio::sync::broadcast::channel::<LogEvent>(8);
        dispatch(&chan, &logs, r#"{"ev":"syslog","udid":"U1","lines":["a","b"]}"#);
        match rx.try_recv().unwrap() {
            LogEvent::Lines { udid, lines, dropped } => {
                assert_eq!(udid, "U1");
                assert_eq!(lines, vec!["a".to_string(), "b".to_string()]);
                assert_eq!(dropped, 0);
            }
            other => panic!("{other:?}"),
        }
        dispatch(&chan, &logs, r#"{"ev":"syslog","udid":"U1","end":true,"msg":"done"}"#);
        match rx.try_recv().unwrap() {
            LogEvent::End { udid, msg } => {
                assert_eq!(udid, "U1");
                assert_eq!(msg, "done");
            }
            other => panic!("{other:?}"),
        }
        // 空行批次不广播
        dispatch(&chan, &logs, r#"{"ev":"syslog","udid":"U1","lines":[]}"#);
        assert!(rx.try_recv().is_err());
    }
}
