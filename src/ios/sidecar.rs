//! Optional Python sidecar backend for high-FPS iOS mirroring (`pymobiledevice3` + optional `PyAV`).
//!
//! Used primarily on Windows/Linux (and iOS 17.4+) where macOS CoreMediaIO is unavailable and
//! native CoreDevice `DisplayService` either falls back to low-FPS screenshots or outputs HEVC
//! that Windows WebView2 cannot decode without the paid HEVC Video Extensions.
//!
//! Interpreter discovery order (first one that passes handshake with `pymobiledevice3 >= 11.28`):
//! 1. `DROIDBRIDGE_IOS_BRIDGE`: standalone executable
//! 2. `DROIDBRIDGE_IOS_PYTHON`: explicit Python interpreter
//! 3. `<data>/ios/venv`: managed virtual environment created by `install()`
//! 4. System Python (`python3` / `python` / `py -3`)

use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::{Mutex, oneshot};

pub(super) const BRIDGE_PY: &str = include_str!("../../tools/ios/bridge.py");

const READY_TIMEOUT: Duration = Duration::from_secs(20);
const CALL_TIMEOUT: Duration = Duration::from_secs(20);
const START_TIMEOUT: Duration = Duration::from_secs(240);
const FAIL_WINDOW: Duration = Duration::from_secs(60);
const FAIL_MAX: u32 = 3;

#[derive(Debug, Clone)]
pub(super) struct SidecarError {
    pub code: String,
    pub msg: String,
}

impl SidecarError {
    pub fn new(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            msg: msg.into(),
        }
    }
    /// True when the sidecar environment itself is missing/unusable (caller should fall back
    /// to native Rust CoreDevice without treating it as a fatal device error).
    pub fn is_env_missing(&self) -> bool {
        matches!(
            self.code.as_str(),
            "no_python" | "needs_install" | "failed" | "disabled"
        )
    }
}

impl std::fmt::Display for SidecarError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct SessionStart {
    pub session: String,
    pub port: u16,
}

#[derive(Debug, Clone)]
pub(super) struct Runtime {
    /// absent / installing / starting / ready / failed
    pub state: &'static str,
    pub python: String,
    pub pymobiledevice3: String,
    pub has_av: bool,
    pub detail: String,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            state: "absent",
            python: String::new(),
            pymobiledevice3: String::new(),
            has_av: false,
            detail: String::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct Launch {
    program: OsString,
    args: Vec<OsString>,
    label: String,
}

struct Chan {
    pending: StdMutex<HashMap<u64, oneshot::Sender<Result<Value, SidecarError>>>>,
    next: AtomicU64,
}

impl Chan {
    fn new() -> Self {
        Self {
            pending: StdMutex::new(HashMap::new()),
            next: AtomicU64::new(1),
        }
    }
    fn abort_all(&self, msg: &str) {
        let mut p = self.pending.lock().unwrap();
        for (_, tx) in p.drain() {
            let _ = tx.send(Err(SidecarError::new("crashed", msg.to_string())));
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
    has_av: bool,
}

impl Running {
    fn kill(&self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.start_kill();
        }
        self.reader.abort();
        self.errlog.abort();
        self.chan.abort_all(&crate::tr!(
            "iOS 高速投屏组件已停止",
            "The iOS streaming sidecar stopped"
        ));
    }
}

pub(super) struct Sidecar {
    data_dir: PathBuf,
    script: PathBuf,
    run: Mutex<Option<Arc<Running>>>,
    state: StdMutex<Runtime>,
    fails: StdMutex<Vec<Instant>>,
    installing: AtomicBool,
}

impl Sidecar {
    pub(super) fn new(base_data_dir: &Path) -> Self {
        let data_dir = base_data_dir.join("ios");
        let _ = std::fs::create_dir_all(&data_dir);
        let script = data_dir.join("bridge.py");
        let _ = std::fs::write(&script, BRIDGE_PY);
        Self {
            data_dir,
            script,
            run: Mutex::new(None),
            state: StdMutex::new(Runtime::default()),
            fails: StdMutex::new(Vec::new()),
            installing: AtomicBool::new(false),
        }
    }

    pub(super) fn disabled() -> bool {
        matches!(
            std::env::var("DROIDBRIDGE_IOS_SIDECAR").ok().as_deref(),
            Some("0" | "off" | "false")
        )
    }

    pub(super) fn runtime(&self) -> Runtime {
        self.state.lock().unwrap().clone()
    }

    pub(super) fn status_json(&self) -> Value {
        let rt = self.runtime();
        let installing = self.installing.load(Ordering::Relaxed);
        json!({
            "available": rt.state == "ready",
            "state": if installing { "installing" } else { rt.state },
            "python": rt.python,
            "pymobiledevice3": rt.pymobiledevice3,
            "has_av": rt.has_av,
            "detail": rt.detail,
            "installing": installing,
            "venv_exists": venv_python(&self.data_dir.join("venv")).exists(),
        })
    }

    /// Fast check whether the sidecar is worth attempting during `auto` video selection.
    pub(super) fn can_try(&self) -> bool {
        if Self::disabled() {
            return false;
        }
        let rt = self.runtime();
        if rt.state == "ready" {
            return true;
        }
        if rt.state == "installing" {
            return false;
        }
        // If we already probed and know pymobiledevice3 is missing, don't stall every mirror open.
        if rt.state == "absent" && !rt.detail.is_empty() {
            return false;
        }
        if rt.state == "failed" {
            let f = self.fails.lock().unwrap();
            if f.iter().filter(|t| t.elapsed() < FAIL_WINDOW).count() as u32 >= FAIL_MAX {
                return false;
            }
        }
        !self.launch_candidates().is_empty()
    }

    fn set_state(
        &self,
        state: &'static str,
        python: &str,
        version: &str,
        has_av: Option<bool>,
        detail: String,
    ) {
        let mut s = self.state.lock().unwrap();
        s.state = state;
        if !python.is_empty() {
            s.python = python.to_string();
        }
        if !version.is_empty() {
            s.pymobiledevice3 = version.to_string();
        }
        if let Some(av) = has_av {
            s.has_av = av;
        }
        s.detail = detail;
    }

    /// Probe whether a working sidecar is available right now (best-effort, non-fatal).
    pub(super) async fn probe(&self) -> Value {
        if Self::disabled() {
            self.set_state("absent", "", "", Some(false), "disabled".into());
            return self.status_json();
        }
        if self.installing.load(Ordering::Relaxed) {
            return self.status_json();
        }
        let _ = self.ensure().await;
        self.status_json()
    }

    /// Create `<data>/ios/venv` and install `pymobiledevice3` + `av` (PyAV for H.264 transcoding).
    pub(super) async fn install(&self) -> Result<Value, String> {
        if Self::disabled() {
            return Err(crate::tr!(
                "已通过环境变量禁用 iOS 高速投屏组件",
                "The iOS streaming sidecar is disabled via environment variable"
            ));
        }
        if self.installing.swap(true, Ordering::SeqCst) {
            return Err(crate::tr!(
                "正在安装 iOS 高速投屏组件，请稍候…",
                "The iOS streaming sidecar is already being installed…"
            ));
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _guard = Reset(&self.installing);

        self.set_state(
            "installing",
            "",
            "",
            None,
            crate::tr!(
                "正在准备 Python 虚拟环境并安装 pymobiledevice3 / PyAV…",
                "Creating Python virtual environment and installing pymobiledevice3 / PyAV…"
            ),
        );

        // Shut down any old process before updating the venv.
        {
            let mut g = self.run.lock().await;
            if let Some(old) = g.take() {
                old.kill();
            }
        }

        let venv = self.data_dir.join("venv");
        let venv_py = venv_python(&venv);
        if !venv_py.exists() {
            let candidates = base_pythons();
            let base = candidates.first().ok_or_else(|| {
                let msg = crate::tr!(
                    "这台电脑上没有找到 Python 3。请先安装 Python 3.10–3.13（勾选 Add to PATH）后再重试。",
                    "Python 3 was not found on this computer. Install Python 3.10–3.13 and retry."
                );
                self.set_state("absent", "", "", Some(false), msg.clone());
                msg
            })?;
            let _ = tokio::fs::create_dir_all(&self.data_dir).await;
            let mut args: Vec<OsString> = base.1.iter().map(OsString::from).collect();
            args.push(OsString::from("-m"));
            args.push(OsString::from("venv"));
            args.push(venv.clone().into_os_string());
            if let Err(e) = run_capture(&base.0, &args, Duration::from_secs(180)).await {
                let msg = crate::tr!(
                    "创建 Python 虚拟环境失败：{e}",
                    "Cannot create Python virtual environment: {e}"
                );
                self.set_state("failed", "", "", Some(false), msg.clone());
                return Err(msg);
            }
        }
        if !venv_py.exists() {
            let d = venv.display().to_string();
            let msg = crate::tr!(
                "虚拟环境里没有找到 Python 解释器，请删除 {d} 后重试",
                "Python interpreter not found in virtual environment; delete {d} and retry"
            );
            self.set_state("failed", "", "", Some(false), msg.clone());
            return Err(msg);
        }

        let venv_py_os = venv_py.clone().into_os_string();
        // Install both pymobiledevice3 and av (PyAV enables HEVC -> H.264 real-time transcoding).
        let both = run_capture(
            &venv_py_os,
            &[
                OsString::from("-m"),
                OsString::from("pip"),
                OsString::from("install"),
                OsString::from("--upgrade"),
                OsString::from("pymobiledevice3"),
                OsString::from("av"),
            ],
            Duration::from_secs(540),
        )
        .await;

        let mut av_warning: Option<String> = None;
        match both {
            Ok((true, _)) => {}
            Ok((false, combined_out)) => {
                // Retry pymobiledevice3 alone in case PyAV lacks a prebuilt wheel for this Python.
                tracing::warn!(
                    "ios sidecar: pip install pymobiledevice3 av failed, retrying pymobiledevice3 alone"
                );
                let only_pmd = run_capture(
                    &venv_py_os,
                    &[
                        OsString::from("-m"),
                        OsString::from("pip"),
                        OsString::from("install"),
                        OsString::from("--upgrade"),
                        OsString::from("pymobiledevice3"),
                    ],
                    Duration::from_secs(480),
                )
                .await?;
                if !only_pmd.0 {
                    let tail = tail_lines(&only_pmd.1, 6);
                    let msg = crate::tr!(
                        "安装 pymobiledevice3 失败：{tail}",
                        "Installing pymobiledevice3 failed: {tail}"
                    );
                    self.set_state("failed", "", "", Some(false), msg.clone());
                    return Err(msg);
                }
                av_warning = Some(tail_lines(&combined_out, 3));
            }
            Err(e) => {
                self.set_state("failed", "", "", Some(false), e.clone());
                return Err(e);
            }
        }

        // Clear circuit breaker and verify handshake immediately.
        self.fails.lock().unwrap().clear();
        self.set_state(
            "absent",
            "",
            "",
            None,
            String::new(),
        );
        self.ensure().await.map_err(|e| e.msg)?;
        let mut info = self.status_json();
        if let Some(w) = av_warning {
            info["av_warning"] = json!(w);
        }
        Ok(info)
    }

    pub(super) async fn start_session(
        &self,
        udid: &str,
        wireless: bool,
    ) -> Result<SessionStart, SidecarError> {
        if Self::disabled() {
            return Err(SidecarError::new("disabled", "sidecar disabled"));
        }
        let transport = if wireless { "wifi" } else { "usb" };
        let v = self
            .call(
                "start",
                json!({ "udid": udid, "transport": transport }),
                START_TIMEOUT,
            )
            .await?;
        serde_json::from_value(v).map_err(|e| {
            SidecarError::new(
                "internal",
                crate::tr!(
                    "无法解析 iOS 会话信息：{e}",
                    "Cannot parse iOS session reply: {e}"
                ),
            )
        })
    }

    pub(super) async fn stop_session(&self, session_id: &str) {
        if session_id.is_empty() {
            return;
        }
        let _ = self
            .call("stop", json!({ "session": session_id }), CALL_TIMEOUT)
            .await;
    }

    async fn ensure(&self) -> Result<Arc<Running>, SidecarError> {
        let mut guard = self.run.lock().await;
        if let Some(r) = guard.as_ref()
            && r.alive.load(Ordering::Relaxed)
        {
            return Ok(r.clone());
        }
        if let Some(old) = guard.take() {
            old.kill();
        }
        let run = self.spawn().await?;
        *guard = Some(run.clone());
        Ok(run)
    }

    async fn call(
        &self,
        m: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, SidecarError> {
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
            return Err(SidecarError::new(
                "crashed",
                crate::tr!(
                    "无法向 iOS 边车发送请求：{e}",
                    "Cannot send request to the iOS sidecar: {e}"
                ),
            ));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(SidecarError::new(
                "crashed",
                crate::tr!(
                    "iOS 边车没有回应",
                    "The iOS sidecar did not respond"
                ),
            )),
            Err(_) => {
                run.chan.pending.lock().unwrap().remove(&id);
                Err(SidecarError::new(
                    "timeout",
                    crate::tr!(
                        "iOS 边车操作超时（{m}）",
                        "iOS sidecar operation timed out ({m})"
                    ),
                ))
            }
        }
    }

    async fn spawn(&self) -> Result<Arc<Running>, SidecarError> {
        {
            let mut f = self.fails.lock().unwrap();
            f.retain(|t| t.elapsed() < FAIL_WINDOW);
            if f.len() as u32 >= FAIL_MAX {
                return Err(SidecarError::new(
                    "failed",
                    crate::tr!(
                        "iOS 高速投屏组件反复启动失败，请在「iPhone 初始化」中重新安装组件",
                        "The iOS streaming sidecar failed repeatedly; reinstall it in iPhone Setup"
                    ),
                ));
            }
        }
        if !self.script.exists() {
            let _ = std::fs::create_dir_all(&self.data_dir);
            let _ = std::fs::write(&self.script, BRIDGE_PY);
        }
        self.set_state(
            "starting",
            "",
            "",
            None,
            crate::tr!(
                "正在启动 iOS 高速投屏组件…",
                "Starting the iOS streaming sidecar…"
            ),
        );

        let candidates = self.launch_candidates();
        if candidates.is_empty() {
            let msg = crate::tr!(
                "未找到 Python 3.10+（如需高帧率投屏，请先安装 Python 3.10–3.13，再在「iPhone 初始化」中安装高速投屏组件）",
                "Python 3.10+ not found (install Python 3.10–3.13, then install the high-FPS component in iPhone Setup)"
            );
            self.set_state("absent", "", "", Some(false), msg.clone());
            return Err(SidecarError::new("no_python", msg));
        }

        let mut last_err: Option<SidecarError> = None;
        for cand in candidates {
            match self.try_launch(&cand).await {
                Ok(run) => {
                    self.fails.lock().unwrap().clear();
                    self.set_state(
                        "ready",
                        &run.python,
                        &run.version,
                        Some(run.has_av),
                        String::new(),
                    );
                    tracing::info!(
                        "ios sidecar ready ({} / pymobiledevice3 {} / pyav={})",
                        run.python,
                        run.version,
                        run.has_av
                    );
                    return Ok(run);
                }
                Err(e) => {
                    tracing::debug!("ios sidecar candidate {} failed: {}", cand.label, e.msg);
                    last_err = Some(e);
                }
            }
        }

        let err = last_err.unwrap_or_else(|| {
            SidecarError::new(
                "needs_install",
                crate::tr!(
                    "尚未安装 pymobiledevice3（可在「iPhone 初始化」中一键安装高速投屏组件）",
                    "pymobiledevice3 is not installed (install the high-FPS component in iPhone Setup)"
                ),
            )
        });
        if err.code == "needs_install" {
            self.set_state("absent", "", "", Some(false), err.msg.clone());
        } else {
            self.fails.lock().unwrap().push(Instant::now());
            self.set_state("failed", "", "", Some(false), err.msg.clone());
        }
        Err(err)
    }

    async fn try_launch(&self, cand: &Launch) -> Result<Arc<Running>, SidecarError> {
        let mut cmd = tokio::process::Command::new(&cand.program);
        cmd.args(&cand.args)
            .env("DROIDBRIDGE_IOS_DATA", &self.data_dir)
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUTF8", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            cmd.creation_flags(0x0800_0000);
        }

        let mut child = cmd.spawn().map_err(|e| {
            SidecarError::new(
                "no_python",
                format!("Cannot spawn {}: {e}", cand.label),
            )
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            SidecarError::new("internal", "sidecar stdin unavailable")
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            SidecarError::new("internal", "sidecar stdout unavailable")
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            SidecarError::new("internal", "sidecar stderr unavailable")
        })?;

        let mut lines = BufReader::new(stdout).lines();
        let ready_line = tokio::time::timeout(READY_TIMEOUT, lines.next_line())
            .await
            .map_err(|_| {
                let _ = child.start_kill();
                SidecarError::new("timeout", "sidecar handshake timed out")
            })?
            .map_err(|e| {
                let _ = child.start_kill();
                SidecarError::new("crashed", format!("sidecar read failed: {e}"))
            })?;

        let Some(first) = ready_line else {
            let _ = child.start_kill();
            return Err(SidecarError::new(
                "crashed",
                "sidecar exited before handshake",
            ));
        };
        let hello: Value = serde_json::from_str(&first).map_err(|_| {
            let _ = child.start_kill();
            SidecarError::new("crashed", format!("sidecar invalid handshake: {first}"))
        })?;
        if hello.get("ev").and_then(Value::as_str) != Some("ready") {
            let _ = child.start_kill();
            return Err(SidecarError::new("crashed", "unexpected sidecar greeting"));
        }

        let python = hello
            .get("python")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let version = hello
            .get("pymobiledevice3")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let has_av = hello
            .get("has_av")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if version.is_empty() {
            let _ = child.start_kill();
            let reason = hello
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("pymobiledevice3 missing");
            return Err(SidecarError::new(
                "needs_install",
                crate::tr!(
                    "尚未安装 pymobiledevice3（{reason}），可在「iPhone 初始化」中一键安装高速投屏组件",
                    "pymobiledevice3 is unavailable ({reason}); install the high-FPS component in iPhone Setup"
                ),
            ));
        }

        let chan = Arc::new(Chan::new());
        let alive = Arc::new(AtomicBool::new(true));
        let reader_chan = chan.clone();
        let reader_alive = alive.clone();
        let reader = tokio::spawn(async move {
            loop {
                match lines.next_line().await {
                    Ok(Some(l)) => {
                        let t = l.trim();
                        if !t.is_empty() {
                            dispatch(&reader_chan, t);
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        tracing::debug!("ios sidecar stdout error: {e}");
                        break;
                    }
                }
            }
            reader_alive.store(false, Ordering::Relaxed);
            reader_chan.abort_all(&crate::tr!(
                "iOS 高速投屏组件已退出",
                "The iOS streaming sidecar exited"
            ));
            tracing::warn!("ios sidecar stdout closed");
        });

        let errlog = tokio::spawn(async move {
            let mut elines = BufReader::new(stderr).lines();
            while let Ok(Some(l)) = elines.next_line().await {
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
            reader,
            errlog,
            python: if python.is_empty() {
                cand.label.clone()
            } else {
                format!("Python {python}")
            },
            version,
            has_av,
        }))
    }

    fn launch_candidates(&self) -> Vec<Launch> {
        let mut out = Vec::new();
        if let Some(exe) = std::env::var_os("DROIDBRIDGE_IOS_BRIDGE").filter(|v| !v.is_empty()) {
            let label = exe.to_string_lossy().into_owned();
            out.push(Launch {
                program: exe,
                args: vec![],
                label,
            });
        }
        let script = self.script.clone().into_os_string();
        if let Some(py) = std::env::var_os("DROIDBRIDGE_IOS_PYTHON").filter(|v| !v.is_empty()) {
            let label = py.to_string_lossy().into_owned();
            out.push(Launch {
                program: py,
                args: vec![OsString::from("-u"), script.clone()],
                label,
            });
        }
        let venv_py = venv_python(&self.data_dir.join("venv"));
        if venv_py.exists() {
            let label = venv_py.to_string_lossy().into_owned();
            out.push(Launch {
                program: venv_py.into_os_string(),
                args: vec![OsString::from("-u"), script.clone()],
                label,
            });
        }
        for (prog, pre) in base_pythons() {
            let mut args: Vec<OsString> = pre.iter().map(OsString::from).collect();
            args.push(OsString::from("-u"));
            args.push(script.clone());
            let label = prog.to_string_lossy().into_owned();
            out.push(Launch {
                program: prog,
                args,
                label,
            });
        }
        out
    }
}

fn dispatch(chan: &Arc<Chan>, line: &str) {
    let v: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => {
            tracing::warn!("ios-bridge stdout: {line}");
            return;
        }
    };
    if let Some(id) = v.get("id").and_then(Value::as_u64) {
        if let Some(tx) = chan.pending.lock().unwrap().remove(&id) {
            let res = if v.get("ok").and_then(Value::as_bool) == Some(true) {
                Ok(v.get("r").cloned().unwrap_or(Value::Null))
            } else {
                let code = v
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("internal")
                    .to_string();
                let msg = v
                    .get("e")
                    .and_then(Value::as_str)
                    .unwrap_or("iOS sidecar error")
                    .to_string();
                Err(SidecarError::new(code, msg))
            };
            let _ = tx.send(res);
        }
    }
}

fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python3")
    }
}

/// Find usable system Python 3 launchers (`(program, prefix_args)`).
/// Prefer Python 3.10–3.13 first when choosing a base for creating a venv (better wheel coverage
/// for PyAV/pymobiledevice3), and on macOS/Linux also probe standard Homebrew/Framework/pyenv/conda/uv
/// locations because launchd/SSH server processes often run with a minimal PATH containing only Apple Python 3.9.
fn base_pythons() -> Vec<(OsString, Vec<&'static str>)> {
    let mut candidates: Vec<(OsString, Vec<&'static str>)> = Vec::new();
    if cfg!(windows) {
        for (prog, pre) in [
            ("py", &["-3.12"][..]),
            ("py", &["-3.11"][..]),
            ("py", &["-3.13"][..]),
            ("py", &["-3.10"][..]),
            ("python", &[][..]),
            ("py", &["-3"][..]),
            ("python3", &[][..]),
        ] {
            candidates.push((OsString::from(prog), pre.to_vec()));
        }
    } else {
        for name in [
            "python3.12",
            "python3.11",
            "python3.13",
            "python3.10",
            "python3",
            "python",
        ] {
            candidates.push((OsString::from(name), Vec::new()));
        }
        // Standard macOS / Linux absolute paths for headless launchd / SSH environments.
        for path in [
            "/opt/homebrew/bin/python3.12",
            "/opt/homebrew/bin/python3.11",
            "/opt/homebrew/bin/python3.13",
            "/opt/homebrew/bin/python3.10",
            "/opt/homebrew/bin/python3",
            "/usr/local/bin/python3.12",
            "/usr/local/bin/python3.11",
            "/usr/local/bin/python3.13",
            "/usr/local/bin/python3.10",
            "/usr/local/bin/python3",
            "/Library/Frameworks/Python.framework/Versions/3.12/bin/python3",
            "/Library/Frameworks/Python.framework/Versions/3.11/bin/python3",
            "/Library/Frameworks/Python.framework/Versions/3.13/bin/python3",
            "/Library/Frameworks/Python.framework/Versions/3.10/bin/python3",
            "/opt/anaconda3/bin/python3",
            "/opt/miniconda3/bin/python3",
        ] {
            if Path::new(path).is_file() {
                candidates.push((OsString::from(path), Vec::new()));
            }
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            for rel in [
                ".pyenv/shims/python3",
                ".local/bin/python3.12",
                ".local/bin/python3.11",
                ".local/bin/python3.13",
                ".local/bin/python3.10",
                ".local/bin/python3",
                "miniconda3/bin/python3",
                "miniforge3/bin/python3",
                "anaconda3/bin/python3",
                "mambaforge/bin/python3",
            ] {
                let p = home.join(rel);
                if p.is_file() {
                    candidates.push((p.into_os_string(), Vec::new()));
                }
            }
            // Check uv-managed Python installs (`~/.local/share/uv/python/cpython-3.*/bin/python3`).
            let uv_dir = home.join(".local/share/uv/python");
            if let Ok(rd) = std::fs::read_dir(uv_dir) {
                let mut uv_bins: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path().join("bin/python3"))
                    .filter(|p| p.is_file())
                    .collect();
                uv_bins.sort();
                uv_bins.reverse();
                for p in uv_bins {
                    candidates.push((p.into_os_string(), Vec::new()));
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut seen_exe = std::collections::HashSet::new();
    for (prog, pre) in candidates {
        let mut cmd = std::process::Command::new(&prog);
        cmd.args(&pre)
            .args([
                "-c",
                "import sys; sys.exit(0 if sys.version_info >= (3, 10) else 1)",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        if cmd.status().is_ok_and(|s| s.success()) {
            let key = (prog.clone(), pre.clone());
            if seen_exe.insert(key) {
                out.push((prog, pre));
            }
        }
    }
    out
}

async fn run_capture(
    program: &OsString,
    args: &[OsString],
    timeout: Duration,
) -> Result<(bool, String), String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| crate::tr!("命令执行超时", "Command timed out"))?
        .map_err(|e| e.to_string())?;
    let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
    if text.trim().is_empty() {
        text = String::from_utf8_lossy(&out.stdout).into_owned();
    }
    Ok((out.status.success(), text))
}

fn tail_lines(text: &str, max: usize) -> String {
    text.lines()
        .rev()
        .take(max)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn venv_python_paths() {
        let p = venv_python(Path::new("/tmp/venv"));
        if cfg!(windows) {
            assert!(p.to_string_lossy().contains("Scripts"));
        } else {
            assert!(p.to_string_lossy().ends_with("python3"));
        }
    }

    #[test]
    fn dispatch_resolves_and_maps_errors() {
        let chan = Arc::new(Chan::new());
        let (tx, mut rx) = oneshot::channel();
        chan.pending.lock().unwrap().insert(7, tx);
        dispatch(&chan, r#"{"id":7,"ok":true,"r":{"port":9999}}"#);
        let got = rx.try_recv().unwrap().unwrap();
        assert_eq!(got["port"], 9999);

        let (tx2, mut rx2) = oneshot::channel();
        chan.pending.lock().unwrap().insert(3, tx2);
        dispatch(
            &chan,
            r#"{"id":3,"ok":false,"code":"developer_mode","e":"enable dev mode"}"#,
        );
        let err = rx2.try_recv().unwrap().unwrap_err();
        assert_eq!(err.code, "developer_mode");
        assert_eq!(err.msg, "enable dev mode");
    }
}
