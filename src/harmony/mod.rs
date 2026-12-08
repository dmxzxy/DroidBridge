//! 鸿蒙画面来源：把采集库交给系统测试工具（uitest）加载，经 hdc 端口转发读取 H.264 画面；
//! 触摸走测试工具的控制通道，按键走 `uinput`。
//!
//! - 设备端的采集进程只服务一路连接，画面断了要重新启动它；
//! - 屏幕熄灭或锁定时设备不出画面，所以投屏期间把设备的息屏时间调长，结束时恢复；
//! - 设备只在画面变化时才发帧，静止画面长时间没有数据是正常的。

pub(crate) mod files;
pub(crate) mod apk;
pub(crate) mod install;
mod grpc;
pub(crate) mod input;
mod sps;

use crate::hdc;
use crate::mirror::{self, Cmd, Mirror, Source, SourceCtx};
use axum::body::Bytes;
use serde_json::json;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};

/// 设备端放临时文件的目录
const TMP: &str = "/data/local/tmp";
/// 设备端画面服务的 socket
const CAST_SOCKET: &str = "localabstract:scrcpy_grpc_socket";
/// 设备端控制通道的地址取决于扩展的版本：随包附带的 1.1.12 版监听设备的本机 8012 端口，
/// 2.0 及以上的版本监听抽象 socket。启动后两种都探测，哪个开始监听就用哪个
const INPUT_TCP: &str = "tcp:8012";
const INPUT_PORT: u16 = 8012;
const INPUT_SOCKET: &str = "localabstract:uitest_socket";
const INPUT_SOCKET_NAME: &str = "@uitest_socket";
/// 投屏期间设备的息屏时间（24 小时）
const AWAKE_MS: u32 = 86_400_000;
/// 画面刚连上不到这么久就断开，算作一次连接失败
const STABLE: Duration = Duration::from_secs(30);
/// 两次“控制通道还没就绪”的提示之间至少隔这么久
const INPUT_NOTICE_INTERVAL: Duration = Duration::from_secs(3);
/// 等设备送出第一帧的时间：第一个采集库等这么久，设备刚启动慢也不至于被换掉
const FIRST_FRAME: Duration = Duration::from_secs(20);
/// 其余采集库的等待时间：能出画面的库几秒内就会有第一帧
const NEXT_FRAME: Duration = Duration::from_secs(8);

/// 采集库：按顺序尝试，第一个能在设备上加载的生效
const CAST_LIBS: [(&str, &[u8]); 5] = [
    ("libscreen_casting_6.6-20260418.z.so", include_bytes!("../../third_party/hosscrcpy/libscrcpy_server_unix_6.6-20260418.z.so")),
    ("libscreen_casting_6.5-20260313.z.so", include_bytes!("../../third_party/hosscrcpy/libscrcpy_server_unix_6.5-20260313.z.so")),
    ("libscreen_casting_6.4-20260113.z.so", include_bytes!("../../third_party/hosscrcpy/libscrcpy_server_unix_6.4-20260113.z.so")),
    ("libscreen_casting_6.3.1-20260113.z.so", include_bytes!("../../third_party/hosscrcpy/libscrcpy_server_unix_6.3.1-20260113.z.so")),
    ("libscreen_casting_6.6-20260629.z.so", include_bytes!("../../third_party/hosscrcpy/libscrcpy_server_unix_6.6-20260629.z.so")),
];
/// 控制通道用到的扩展
const AGENT_LIB: (&str, &[u8]) = ("agent.so", include_bytes!("../../third_party/hosscrcpy/uitest_agent_1.1.12.so"));

/// 鸿蒙画面来源
pub(crate) struct HarmonySource;

impl Source for HarmonySource {
    fn kind(&self) -> &'static str {
        "harmony"
    }

    fn validate(&self, ctl: &crate::control::Ctl) -> Result<(), String> {
        input::validate(ctl)
    }

    fn run<'a>(&'a self, ctx: SourceCtx) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(run(ctx))
    }
}

/// 设备端为这次投屏启动的服务；丢弃时在设备上清理
#[derive(Clone)]
struct DeviceService {
    hdc: PathBuf,
    key: String,
    /// 本机上通往设备画面服务的端口
    video_port: u16,
    /// 设备控制通道的状态：它在后台启动，启动好后给出本机的转发端口
    input: watch::Receiver<Input>,
    /// 启动控制通道的后台任务
    input_task: Option<tokio::task::AbortHandle>,
    /// 推送到设备上的文件
    pushed: Vec<&'static str>,
    /// 这台设备上能加载的采集库（重连时直接用它，不用再逐个尝试）
    cast_lib: &'static str,
    /// 投屏期间调过设备的息屏时间，结束时要恢复
    keep_awake: bool,
    /// 已经清理过
    stopped: Arc<AtomicBool>,
    /// 丢弃时是否需要安排清理；交给清理任务的那一份关掉它，免得任务被丢弃时再次触发
    auto_stop: bool,
}

/// 设备控制通道的启动情况
#[derive(Debug, Clone, Copy, PartialEq)]
enum Input {
    Starting,
    /// 已就绪：本机的转发端口，以及它通向设备上的哪个地址
    Ready { port: u16, remote: &'static str },
    Failed,
}

impl DeviceService {
    /// 在设备上用采集库 `cast_lib` 启动画面服务并建立端口转发；控制通道在后台启动
    async fn start(hdc: &Path, key: &str, dir: &Path, opts: &mirror::StreamOpts, cast_lib: &'static str) -> Result<Self, String> {
        // 上一次没清理干净的进程和转发先收掉
        kill_daemons(hdc, key).await;
        clear_forwards(hdc, key).await;

        let video_port = start_cast(hdc, key, dir, opts, cast_lib).await?;
        let (input_tx, input) = watch::channel(Input::Starting);
        let input_task = tokio::spawn(start_input(hdc.to_path_buf(), key.to_string(), dir.to_path_buf(), input_tx)).abort_handle();
        let mut service = Self {
            hdc: hdc.to_path_buf(),
            key: key.to_string(),
            video_port,
            input,
            input_task: Some(input_task),
            pushed: vec![cast_lib],
            cast_lib,
            keep_awake: false,
            stopped: Arc::new(AtomicBool::new(false)),
            auto_stop: true,
        };
        service.pushed.push(AGENT_LIB.0);

        if opts.stay_awake {
            let cmd = format!("power-shell wakeup; power-shell timeout -o {AWAKE_MS}");
            service.keep_awake = hdc::shell(hdc, key, &cmd, Duration::from_secs(8)).await.is_ok();
        }
        Ok(service)
    }

    /// 在设备上清理：撤销转发、结束进程、删除文件、恢复息屏时间
    async fn stop(&self) {
        if self.stopped.swap(true, Ordering::Relaxed) {
            return;
        }
        if let Some(t) = &self.input_task {
            t.abort();
        }
        hdc::fport_rm(&self.hdc, &self.key, self.video_port, CAST_SOCKET).await;
        let input = *self.input.borrow();
        if let Input::Ready { port, remote } = input {
            hdc::fport_rm(&self.hdc, &self.key, port, remote).await;
        }
        kill_daemons(&self.hdc, &self.key).await;
        for name in &self.pushed {
            let _ = hdc::shell(&self.hdc, &self.key, &format!("rm -f {TMP}/{name}"), Duration::from_secs(8)).await;
        }
        if self.keep_awake {
            let _ = hdc::shell(&self.hdc, &self.key, "power-shell timeout -r", Duration::from_secs(8)).await;
        }
    }
}

impl Drop for DeviceService {
    fn drop(&mut self) {
        // 会话没有正常结束（任务被取消、程序退出）时也要在设备上清理
        if !self.auto_stop || self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let mut service = self.clone();
        service.auto_stop = false;
        tokio::spawn(async move { service.stop().await });
    }
}

/// 采集库的尝试顺序：这台设备上次出过画面的库排在最前，其余按默认顺序
fn lib_order(known: Option<&'static str>) -> Vec<&'static str> {
    let mut order: Vec<&'static str> = CAST_LIBS.iter().map(|(name, _)| *name).filter(|name| Some(*name) != known).collect();
    if let Some(known) = known {
        order.insert(0, known);
    }
    order
}

/// 依次尝试采集库，直到有一路画面真正出来，返回设备端的服务和这一路画面。
/// 能加载的库不一定能出画面（有的版本在这台设备的系统上编码器起不来），所以要等到第一帧才算这个库可用；
/// 记录里的库要是出不了画面，也会在这里换掉
async fn start_until_video(hdc: &Path, key: &str, dir: &Path, opts: &mirror::StreamOpts, known: Option<&'static str>) -> Result<(DeviceService, (grpc::Client, grpc::Stream)), String> {
    let (mut no_video, mut no_load) = (None, None);
    let mut first = true;
    for lib in lib_order(known) {
        let service = match DeviceService::start(hdc, key, dir, opts, lib).await {
            Ok(service) => service,
            Err(e) => {
                tracing::info!("[{key}] capture library {lib} cannot be used on this device");
                no_load = Some(e);
                continue;
            }
        };
        // 出得了画面的库几秒内就会有第一帧；第一个库多等一会儿，免得设备刚启动慢就被换掉
        let wait = if std::mem::replace(&mut first, false) { FIRST_FRAME } else { NEXT_FRAME };
        let video = connect_video(service.video_port, wait).await;
        match video {
            Ok(stream) => return Ok((service, stream)),
            Err(e) => {
                tracing::warn!("[{key}] capture library {lib} loaded but sent no video");
                service.stop().await;
                no_video = Some(e);
            }
        }
    }
    // 有库能加载却都没有画面，多半是屏幕熄灭或锁定了；这时原样报出“没有画面”的原因
    Err(no_video.or(no_load).unwrap_or_else(|| tr!("没有可用的采集库", "No screen-capturing library is available")))
}

/// 连接设备的画面服务并等第一帧；`wait` 之内没有画面算失败
async fn connect_video(port: u16, wait: Duration) -> Result<(grpc::Client, grpc::Stream), String> {
    let mut client = grpc::Client::connect(port).await?;
    let stream = client.start(port, wait).await?;
    Ok((client, stream))
}

/// 用采集库 `name` 启动设备端的画面服务，返回本机的转发端口
async fn start_cast(hdc: &Path, key: &str, dir: &Path, opts: &mirror::StreamOpts, name: &'static str) -> Result<u16, String> {
    let Some(&(_, bytes)) = CAST_LIBS.iter().find(|(lib, _)| *lib == name) else {
        return Err(tr!("没有这个采集库：{name}", "Unknown screen-capturing library: {name}"));
    };
    let fps = if opts.max_fps > 0 { opts.max_fps } else { 60 };
    push(hdc, key, dir, name, bytes).await?;
    let cmd = format!(
        "cd {TMP} && setsid uitest start-daemon singleness --extension-name {name} -scale 1 -frameRate {fps} -bitRate {} -p 5000 -iFrameInterval 2000 >/dev/null 2>&1 < /dev/null &",
        opts.bit_rate.max(1)
    );
    let _ = tokio::time::timeout(Duration::from_secs(6), hdc::shell(hdc, key, &cmd, Duration::from_secs(10))).await;
    if !wait_cast(hdc, key, name).await {
        // 这个版本在这台设备上加载不了：进程已经退出，推上去的文件也删掉
        kill_daemons(hdc, key).await;
        let _ = hdc::shell(hdc, key, &format!("rm -f {TMP}/{name}"), Duration::from_secs(8)).await;
        return Err(tr!("采集库无法在这台设备上加载，可能暂不支持这个系统版本", "The screen-capturing library cannot be loaded on this device; this HarmonyOS version may not be supported yet"));
    }
    forward(hdc, key, CAST_SOCKET).await.ok_or_else(|| tr!("无法建立到设备的端口转发", "Cannot forward a port to the device"))
}

/// 在后台启动设备的控制通道并建立端口转发。真机上它可能要十几秒才就绪，所以不挡着画面先出
async fn start_input(hdc: PathBuf, key: String, dir: PathBuf, state: watch::Sender<Input>) {
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        match start_input_once(&hdc, &key, &dir).await {
            Ok((port, remote)) => {
                let _ = state.send(Input::Ready { port, remote });
                return;
            }
            Err(e) => tracing::warn!("[{key}] HarmonyOS input channel, attempt {}: {e}", attempt + 1),
        }
    }
    let _ = state.send(Input::Failed);
}

/// 启动一次设备的控制通道，返回本机的转发端口和它在设备上的地址
async fn start_input_once(hdc: &Path, key: &str, dir: &Path) -> Result<(u16, &'static str), String> {
    push(hdc, key, dir, AGENT_LIB.0, AGENT_LIB.1).await?;
    kill_input_daemon(hdc, key).await;
    let cmd = format!("cd {TMP} && setsid uitest start-daemon singleness >/dev/null 2>&1 < /dev/null &");
    let _ = tokio::time::timeout(Duration::from_secs(6), hdc::shell(hdc, key, &cmd, Duration::from_secs(10))).await;
    let Some(remote) = wait_input(hdc, key, 20).await else {
        return Err(tr!("控制通道没有启动", "The input channel did not start"));
    };
    let port = forward(hdc, key, remote).await.ok_or_else(|| tr!("无法建立到设备的端口转发", "Cannot forward a port to the device"))?;
    Ok((port, remote))
}

/// 建立一条到设备端 `remote` 的端口转发并等它可用；换几个端口重试
async fn forward(hdc: &Path, key: &str, remote: &'static str) -> Option<u16> {
    for _ in 0..3 {
        if let Some(port) = hdc::free_port() {
            if hdc::fport_add(hdc, key, port, remote).await.is_ok() && hdc::wait_port(port, 3).await {
                return Some(port);
            }
            hdc::fport_rm(hdc, key, port, remote).await;
        }
    }
    None
}

/// 把内嵌的文件写到数据目录再推到设备上（先删掉旧的：覆盖已有的库会失败）
async fn push(hdc: &Path, key: &str, dir: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    let local = dir.join("hosscrcpy").join(name);
    tokio::fs::create_dir_all(local.parent().unwrap_or(dir)).await.map_err(|e| tr!("无法创建目录：{e}", "Cannot create a folder: {e}"))?;
    tokio::fs::write(&local, bytes).await.map_err(|e| tr!("无法写入文件：{e}", "Cannot write a file: {e}"))?;
    let local = local.to_string_lossy().into_owned();
    let _ = hdc::shell(hdc, key, &format!("rm -f {TMP}/{name}"), Duration::from_secs(8)).await;
    hdc::run(hdc, &["-t", key, "file", "send", &local, &format!("{TMP}/{name}")])
        .await
        .map(|_| ())
        .map_err(|e| tr!("推送 {name} 失败：{e}", "Failed to push {name}: {e}"))
}

/// 等采集服务开始监听。加载失败的采集库会让进程立刻退出，这时不用等到超时
async fn wait_cast(hdc: &Path, key: &str, name: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // 两个数字：监听中的 socket 数、加载这个采集库的进程数（grep 自身的那一行不会被匹配到）
        let cmd = format!("cat /proc/net/unix | grep -c scrcpy_grpc_socket; ps -ef | grep -c '[u]itest start-daemon.*{name}'");
        if let Ok(out) = hdc::shell(hdc, key, &cmd, Duration::from_secs(8)).await {
            let mut nums = out.split_whitespace().filter_map(|t| t.parse::<u32>().ok());
            if let Some(sockets) = nums.next() {
                if sockets > 0 {
                    return true;
                }
                if nums.next() == Some(0) {
                    return false;
                }
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 等控制通道开始监听，返回它在设备上的地址
async fn wait_input(hdc: &Path, key: &str, secs: u64) -> Option<&'static str> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Ok(out) = hdc::shell(hdc, key, "cat /proc/net/tcp /proc/net/tcp6 /proc/net/unix", Duration::from_secs(8)).await {
            if let Some(remote) = input_endpoint(&out) {
                return Some(remote);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// 从 `/proc/net/tcp`、`/proc/net/tcp6`、`/proc/net/unix` 的内容里找控制通道的监听地址；两处都有时用 8012 端口
fn input_endpoint(tables: &str) -> Option<&'static str> {
    let mut socket = None;
    for line in tables.lines() {
        if tcp_listening(line, INPUT_PORT) {
            return Some(INPUT_TCP);
        }
        if unix_listening(line, INPUT_SOCKET_NAME) {
            socket = Some(INPUT_SOCKET);
        }
    }
    socket
}

/// `/proc/net/tcp` 的一行是不是监听 `port` 端口的套接字：第 2 列是本机地址，第 4 列 `0A` 表示监听中
fn tcp_listening(line: &str, port: u16) -> bool {
    let suffix = format!(":{port:04X}");
    let mut fields = line.split_whitespace().skip(1);
    matches!((fields.next(), fields.next(), fields.next()), (Some(addr), _, Some("0A")) if addr.ends_with(&suffix))
}

/// `/proc/net/unix` 的一行是不是监听 `name` 这个 socket：第 4 列 Flags 带着监听标记（0x10000），最后一列是名字
fn unix_listening(line: &str, name: &str) -> bool {
    let fields: Vec<&str> = line.split_whitespace().collect();
    fields.len() >= 8 && u32::from_str_radix(fields[3], 16).is_ok_and(|flags| flags & 0x10000 != 0) && fields[7] == name
}

/// 结束设备上由投屏启动的进程（采集服务和控制通道）
async fn kill_daemons(hdc: &Path, key: &str) {
    let Ok(out) = hdc::shell(hdc, key, "ps -ef", Duration::from_secs(10)).await else { return };
    for line in out.lines().filter(|l| l.contains("uitest") && l.contains("start-daemon")) {
        if let Some(pid) = line.split_whitespace().nth(1) {
            let _ = hdc::shell(hdc, key, &format!("kill -9 {pid}"), Duration::from_secs(8)).await;
        }
    }
}

/// 只结束设备的控制通道进程（采集服务保持运行）
async fn kill_input_daemon(hdc: &Path, key: &str) {
    let Ok(out) = hdc::shell(hdc, key, "ps -ef", Duration::from_secs(10)).await else { return };
    for line in out.lines().filter(|l| l.contains("uitest") && l.contains("start-daemon") && !l.contains("--extension-name")) {
        if let Some(pid) = line.split_whitespace().nth(1) {
            let _ = hdc::shell(hdc, key, &format!("kill -9 {pid}"), Duration::from_secs(8)).await;
        }
    }
}

/// 记住这台设备上能出画面的采集库（保存在数据目录，下次先用它）
async fn remember_lib(dir: &Path, key: &str, lib: &'static str) {
    let file = dir.join("hosscrcpy").join("devices.json");
    let mut map: std::collections::BTreeMap<String, String> = tokio::fs::read(&file).await.ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if map.insert(key.to_string(), lib.to_string()).as_deref() == Some(lib) {
        return;
    }
    let _ = tokio::fs::write(&file, serde_json::to_vec(&map).unwrap_or_default()).await;
}

/// 这台设备上次出过画面的采集库。记录里是程序里已经没有的库（升级之后）时，当作没有记录
async fn known_lib(dir: &Path, key: &str) -> Option<&'static str> {
    let bytes = tokio::fs::read(dir.join("hosscrcpy").join("devices.json")).await.ok()?;
    let map: std::collections::BTreeMap<String, String> = serde_json::from_slice(&bytes).ok()?;
    let name = map.get(key)?;
    CAST_LIBS.iter().find(|(lib, _)| *lib == name).map(|(lib, _)| *lib)
}

/// 撤销这台设备上指向画面服务和控制通道的端口转发
async fn clear_forwards(hdc: &Path, key: &str) {
    let Ok(list) = hdc::run(hdc, &["-t", key, "fport", "ls"]).await else { return };
    for (local, remote) in list.lines().filter_map(forward_of) {
        if remote == CAST_SOCKET || is_input(remote) {
            let _ = hdc::run(hdc, &["-t", key, "fport", "rm", local, remote]).await;
        }
    }
}

/// 是不是控制通道在设备上的地址（两种扩展版本各用一种）
fn is_input(remote: &str) -> bool {
    remote == INPUT_TCP || remote == INPUT_SOCKET
}

/// `fport ls` 的一行：返回本机端口和设备端的地址
fn forward_of(line: &str) -> Option<(&str, &str)> {
    let mut fields = line.split_whitespace().skip_while(|t| !t.starts_with("tcp:"));
    Some((fields.next()?, fields.next()?))
}

/// 启动设备端的服务，把画面送给观看者，直到会话结束
async fn run(ctx: SourceCtx) -> Result<(), String> {
    let SourceCtx { mirror, state, opts, ctl, stop, ready } = ctx;
    let key = mirror.serial.clone();
    let not_found = tr!("这台电脑上没有找到 hdc，无法给鸿蒙设备投屏", "hdc was not found on this computer, so HarmonyOS devices cannot be mirrored");
    let Some(hdc) = hdc::path() else {
        let _ = ready.send(Err(not_found.clone()));
        return Err(not_found);
    };
    let dir = state.cfg.data_dir.clone();
    let started = start_until_video(&hdc, &key, &dir, &opts, known_lib(&dir, &key).await).await;
    let (mut service, first) = match started {
        Ok(started) => started,
        Err(e) => {
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    };
    // 画面已经出来了，才把这次的采集库记为这台设备能用的
    remember_lib(&dir, &key, service.cast_lib).await;
    let name = hdc::display_name(&hdc, &key).await;
    mirror.publish_meta(json!({"type":"meta","device_name":name,"codec":"h264","serial":key,"nav_buttons":null,"kind":"harmony"}));
    if opts.audio {
        let msg = tr!("鸿蒙设备暂不支持声音转发", "Audio forwarding is not available for HarmonyOS devices yet");
        mirror.publish_audio_state(json!({"type":"audio","state":"unsupported","msg":msg}));
    }
    tracing::info!("[{key}] HarmonyOS session start {opts:?}");
    let _ = ready.send(Ok(()));

    let result = serve(&mirror, &state, &hdc, &mut service, opts, ctl, stop, Some(first)).await;
    service.stop().await;
    result
}

/// 一轮连接里结束的原因
enum Ended {
    /// 会话被要求停止
    Stop,
    /// 画面或控制通道断了，原因里的字符串用于日志
    Broke(String),
}

/// 反复连接设备直到会话停止：画面断了就重新启动设备端的服务再连。
/// `first` 是会话开始时已经连上、已经出了画面的那一路
async fn serve(
    mirror: &Arc<Mirror>,
    state: &Arc<crate::AppState>,
    hdc: &Path,
    service: &mut DeviceService,
    opts: mirror::StreamOpts,
    mut ctl: mpsc::UnboundedReceiver<Cmd>,
    mut stop: oneshot::Receiver<()>,
    mut first: Option<(grpc::Client, grpc::Stream)>,
) -> Result<(), String> {
    let key = service.key.clone();
    let mut quick_failures = 0u32;
    // 上一次提示“控制通道还没就绪”的时间，整个会话共用
    let mut input_notice_at: Option<Instant> = None;
    loop {
        if service.stopped.load(Ordering::Relaxed) {
            mirror.broadcast_status(&tr!("正在重新连接画面…", "Reconnecting to the screen…"));
            let cast_lib = service.cast_lib;
            *service = DeviceService::start(hdc, &key, &state.cfg.data_dir, &opts, cast_lib).await?;
        }
        // 设备会定期结束画面：重新连接几次都失败才算断开
        let (client, stream) = match first.take() {
            Some(connected) => connected,
            None => match connect_video(service.video_port, FIRST_FRAME).await {
                Ok(connected) => connected,
                Err(e) => {
                    quick_failures += 1;
                    if quick_failures > 3 {
                        return Err(e);
                    }
                    service.stop().await;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            },
        };
        let since = Instant::now();

        let (idr_tx, idr_rx) = mpsc::channel::<()>(8);
        let (touch_tx, touch_rx) = mpsc::channel::<input::Touch>(256);
        let mut video = tokio::spawn(video_loop(mirror.clone(), stream));
        // 关键帧请求在单独的任务里发出和等待，不占着读取画面的循环；它失败时这条连接也一并结束
        let mut keyframes = tokio::spawn(keyframe_loop(client, service.video_port, idr_rx));
        // 控制通道可能还在后台启动：就绪后再开始转发触摸；它断开时通过 input_dead 通知
        let (input_dead_tx, mut input_dead_rx) = mpsc::unbounded_channel::<String>();
        let mut touch_task: Option<tokio::task::JoinHandle<()>> = None;
        let mut touch_rx = Some(touch_rx);
        if let Input::Ready { port, .. } = *service.input.borrow() {
            touch_task = Some(spawn_touch(touch_rx.take().expect("touch receiver"), port, input_dead_tx.clone()));
        }
        let agent = tokio::spawn(mirror::agent_events(mirror.clone(), state.clone()));
        let tick = tokio::spawn(mirror::idle_ticker(mirror.clone()));

        let mut pointer: Option<i64> = None;
        let mut view_only = false;
        let ended = loop {
            tokio::select! {
                _ = &mut stop => break Ended::Stop,
                r = &mut video => break Ended::Broke(joined(r).err().unwrap_or_default()),
                r = &mut keyframes => break Ended::Broke(joined(r).err().unwrap_or_default()),
                _ = service.input.changed() => {
                    match *service.input.borrow() {
                        Input::Ready { port, .. } => {
                            if let Some(rx) = touch_rx.take() {
                                touch_task = Some(spawn_touch(rx, port, input_dead_tx.clone()));
                            }
                        }
                        Input::Failed if !view_only => {
                            // 控制通道起不来：这次只能观看
                            view_only = true;
                            let msg = tr!("设备的控制通道没有启动，这次只能观看，不能操作", "The device input channel did not start; this session is view-only");
                            mirror.broadcast(&axum::extract::ws::Message::Text(json!({"type":"log","msg":msg}).to_string().into()));
                        }
                        _ => {}
                    }
                }
                Some(e) = input_dead_rx.recv() => break Ended::Broke(e),
                cmd = ctl.recv() => {
                    let Some(cmd) = cmd else { break Ended::Stop };
                    match cmd {
                        Cmd::ResetVideo => {
                            let _ = idr_tx.try_send(());
                        }
                        Cmd::Ctl(c) => {
                            // 控制通道就绪之前（或者这次没起来）触摸发不出去：告诉观看者
                            if matches!(c, crate::control::Ctl::Touch { .. }) && touch_task.is_none() {
                                note_input_pending(mirror, view_only, &mut input_notice_at);
                            }
                            input::apply(hdc, &key, &c, &touch_tx, &mut pointer, mirror.session_size());
                        }
                    }
                }
            }
        };
        video.abort();
        keyframes.abort();
        if let Some(t) = touch_task {
            t.abort();
        }
        agent.abort();
        tick.abort();
        match ended {
            Ended::Stop => return Ok(()),
            Ended::Broke(e) => {
                tracing::warn!("[{key}] HarmonyOS session interrupted: {e}");
                // 刚连上就断说明设备端有问题；连上很久之后断开（设备会定期结束画面）则重新连接
                quick_failures = if since.elapsed() < STABLE { quick_failures + 1 } else { 0 };
                if quick_failures > 3 {
                    return Err(e);
                }
                service.stop().await;
                mirror.broadcast_status(&tr!("正在重新连接画面…", "Reconnecting to the screen…"));
            }
        }
    }
}

/// 触摸发不出去时提示观看者。`failed` 表示这次会话的控制通道起不来（只能观看）；
/// 同一会话里两次提示至少间隔 `INPUT_NOTICE_INTERVAL`，连续点击不会刷屏
fn note_input_pending(mirror: &Mirror, failed: bool, last: &mut Option<Instant>) {
    let now = Instant::now();
    if last.is_some_and(|t| now.duration_since(t) < INPUT_NOTICE_INTERVAL) {
        return;
    }
    *last = Some(now);
    let msg = if failed {
        tr!("设备的控制通道没有启动，这次只能观看，不能操作", "The device input channel did not start; this session is view-only")
    } else {
        tr!("控制通道正在启动，请稍候再试", "The input channel is starting; try again in a moment")
    };
    mirror.broadcast(&crate::mirror::text(json!({"type":"notice","msg":msg})));
}

/// 在后台把触摸事件发给设备的控制通道；连接断开时把原因交给 `dead`
fn spawn_touch(mut rx: mpsc::Receiver<input::Touch>, port: u16, dead: mpsc::UnboundedSender<String>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // 通道就绪之前积压的触摸已经过时，不补发
        while rx.try_recv().is_ok() {}
        if let Err(e) = input::pump(rx, port).await {
            let _ = dead.send(e);
        }
    })
}

/// 后台任务的结束情况转成它自己的返回值
fn joined(r: Result<Result<(), String>, tokio::task::JoinError>) -> Result<(), String> {
    r.unwrap_or_else(|e| Err(e.to_string()))
}

/// 读取画面并分发给观看者
async fn video_loop(mirror: Arc<Mirror>, mut stream: grpc::Stream) -> Result<(), String> {
    loop {
        match stream.next().await {
            Ok(Some(frame)) => publish(&mirror, &frame),
            Ok(None) => return Err(tr!("设备结束了画面", "The device ended the video stream")),
            Err(e) => return Err(tr!("画面流中断：{e}", "The video stream broke: {e}")),
        }
    }
}

/// 观看者请求关键帧时向设备要一帧。请求失败（超时或连接出错）时带着原因返回，由 `serve` 重新连接设备
async fn keyframe_loop(mut client: grpc::Client, port: u16, mut idr: mpsc::Receiver<()>) -> Result<(), String> {
    while idr.recv().await.is_some() {
        client.request_keyframe(port).await?;
    }
    Ok(())
}

/// 把设备的一帧画面转成发给浏览器的视频包
fn publish(mirror: &Mirror, frame: &grpc::Frame) {
    let config = frame.flags & 0x08 != 0;
    let key = frame.flags & 0x02 != 0;
    let mut pkt = Vec::with_capacity(9 + frame.data.len());
    pkt.push(u8::from(config) | (u8::from(key) << 1));
    pkt.extend_from_slice(&(frame.pts / 1000).to_be_bytes());
    pkt.extend_from_slice(&frame.data);
    if config {
        if let Some((w, h)) = sps::size(&frame.data) {
            mirror.publish_session(w, h);
        }
    }
    mirror.publish_video(Bytes::from(pkt), config, key);
}

#[cfg(test)]
mod tests {
    use super::*;

    // 真机上的 /proc/net/tcp：表头、控制通道的监听套接字、一条已建立的连接
    const TCP_HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
    const TCP_LISTEN: &str = "   0: 0100007F:1F4C 00000000:0000 0A 00000000:00000000 00:00000000 00000000  2000        0 252401 1 0000000000000000 100 0 0 10 0\n";
    const TCP_CONN: &str = "   1: 0100007F:1F4C 0100007F:C35A 01 00000000:00000000 00:00000000 00000000  2000        0 252402 1 0000000000000000 20 4 30 10 -1\n";
    // 真机上的 /proc/net/unix：表头、一个没在监听的 socket、别的服务的监听 socket、控制通道的监听 socket
    const UNIX_TABLE: &str = "Num RefCount Proto  Flags Type State Inode Path\n0: 00000001 0 0 2 1 1313251 \n0: 00000002 0 10000 1 1 1175171 @ohjpid-control\n0: 00000002 0 10000 1 1 252403 @uitest_socket\n";

    #[test]
    fn port_listener() {
        assert!(tcp_listening(TCP_LISTEN, INPUT_PORT));
        // 已建立的连接、其他端口都不算
        assert!(!tcp_listening(TCP_CONN, INPUT_PORT));
        assert!(!tcp_listening("   2: 0100007F:1352 00000000:0000 0A 00000000:00000000 00:00000000 00000000  2000        0 252404 1", INPUT_PORT));
    }

    #[test]
    fn abstract_socket_listener() {
        assert!(unix_listening("0: 00000002 0 10000 1 1 252403 @uitest_socket", INPUT_SOCKET_NAME));
        // Linux 内核把 Flags 补齐成 8 位，也认
        assert!(unix_listening("00000002: 00000002 00000000 00010000 0001 01 252403 @uitest_socket", INPUT_SOCKET_NAME));
        // 没在监听的 socket、别的 socket、表头都不算
        assert!(!unix_listening("0: 00000002 0 0 1 3 252405 @uitest_socket", INPUT_SOCKET_NAME));
        assert!(!unix_listening("0: 00000002 0 10000 1 1 1175171 @ohjpid-control", INPUT_SOCKET_NAME));
        assert!(!unix_listening(UNIX_TABLE.lines().next().unwrap(), INPUT_SOCKET_NAME));
    }

    #[test]
    fn whichever_listens_is_the_input_channel() {
        // 随包附带的扩展只监听 8012 端口
        let tcp_only = format!("{TCP_HEADER}{TCP_LISTEN}{TCP_CONN}{}", UNIX_TABLE.replace("@uitest_socket", "@other"));
        assert_eq!(input_endpoint(&tcp_only), Some(INPUT_TCP));
        // 2.0 及以上的扩展只监听抽象 socket
        let socket_only = format!("{TCP_HEADER}{TCP_CONN}{UNIX_TABLE}");
        assert_eq!(input_endpoint(&socket_only), Some(INPUT_SOCKET));
        // 两处都有时用 8012 端口
        assert_eq!(input_endpoint(&format!("{TCP_HEADER}{TCP_LISTEN}{TCP_CONN}{UNIX_TABLE}")), Some(INPUT_TCP));
        // 都没开始监听
        assert_eq!(input_endpoint(&format!("{TCP_HEADER}{TCP_CONN}{}", UNIX_TABLE.replace("@uitest_socket", "@other"))), None);
    }

    #[test]
    fn only_our_forwards_are_removed() {
        const LIST: &str = "9CN0223B23035165    tcp:65186 localabstract:scrcpy_grpc_socket    [Forward]\n9CN0223B23035165    tcp:65190 tcp:8012    [Forward]\n9CN0223B23035165    tcp:65191 localabstract:uitest_socket    [Forward]\n9CN0223B23035165    tcp:8012 localabstract:other    [Forward]\n9CN0223B23035165    tcp:65199 tcp:9000    [Forward]\n";
        let ours: Vec<_> = LIST.lines().filter_map(forward_of).filter(|(_, remote)| *remote == CAST_SOCKET || is_input(remote)).collect();
        assert_eq!(ours, vec![("tcp:65186", CAST_SOCKET), ("tcp:65190", INPUT_TCP), ("tcp:65191", INPUT_SOCKET)]);
    }

    #[test]
    fn the_remembered_library_is_tried_first() {
        let names: Vec<&str> = CAST_LIBS.iter().map(|(name, _)| *name).collect();
        assert_eq!(lib_order(None), names);
        // 记录里的库排在最前，其余保持默认顺序
        let known = names[3];
        let mut expected: Vec<&str> = names.iter().copied().filter(|name| *name != known).collect();
        expected.insert(0, known);
        assert_eq!(lib_order(Some(known)), expected);
    }

    #[tokio::test]
    async fn a_library_that_is_no_longer_bundled_is_not_the_remembered_one() {
        let dir = std::env::temp_dir().join(format!("droidbridge-hosscrcpy-{:08x}", crate::util::random_scid()));
        std::fs::create_dir_all(dir.join("hosscrcpy")).unwrap();
        let file = dir.join("hosscrcpy").join("devices.json");
        // 升级后已经不再随包附带的库：不认它，等有画面后改写成新的
        std::fs::write(&file, r#"{"PHONE":"libscreen_casting_0.1.z.so"}"#).unwrap();
        assert_eq!(known_lib(&dir, "PHONE").await, None);
        let lib = CAST_LIBS[2].0;
        remember_lib(&dir, "PHONE", lib).await;
        assert_eq!(known_lib(&dir, "PHONE").await, Some(lib));
        // 记录文件坏了也当作没有记录
        std::fs::write(&file, "{not json").unwrap();
        assert_eq!(known_lib(&dir, "PHONE").await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
