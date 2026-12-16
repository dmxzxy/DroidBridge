//! 安卓画面来源：推送并启动 scrcpy-server，把视频和声音转发给观看者，控制指令写成 scrcpy 的二进制协议。

use crate::mirror::{agent_events, idle_ticker, text, Cmd, Source, SourceCtx};
use crate::{adb, control, AppState};
use axum::body::Bytes;
use serde_json::json;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};

// 共用层（`mirror`）里原来放在这个模块的名字，其他模块仍按 `scrcpy::…` 引用
pub use crate::mirror::{mirrors_json, run_session, sanitize_vid, sanitize_who, Guest, Mirror, Mirrors, StreamOpts};

pub const DEVICE_JAR: &str = "/data/local/tmp/scrcpy-server.jar";

/// 安卓画面来源（scrcpy-server）
pub(crate) struct AndroidSource;

impl Source for AndroidSource {
    fn kind(&self) -> &'static str {
        "android"
    }

    fn validate(&self, ctl: &control::Ctl) -> Result<(), String> {
        match ctl {
            control::Ctl::Touch { .. } | control::Ctl::Scroll { .. } | control::Ctl::Key { .. } => Ok(()),
            _ => control::encode(ctl).map(|_| ()),
        }
    }

    /// 安卓：从系统服务读电源、锁屏和前台窗口的安全标记
    fn display_state<'a>(&'a self, state: &'a Arc<AppState>, serial: &'a str) -> Pin<Box<dyn Future<Output = adb::DisplayState> + Send + 'a>> {
        Box::pin(async move { adb::display_state(&state.cfg.adb, serial).await })
    }

    fn run<'a>(&'a self, ctx: SourceCtx) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(run(ctx))
    }
}

/// 启动 scrcpy-server，运行到会话结束
async fn run(ctx: SourceCtx) -> Result<(), String> {
    let SourceCtx { mirror, state, opts, ctl, stop, ready } = ctx;
    let serial = mirror.serial.clone();
    let parts = match setup(&mirror, &state, &serial, &opts).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("[{serial}] session start failed: {e}");
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    };
    tracing::info!("[{serial}] session start {opts:?}");
    let _ = ready.send(Ok(()));
    run_loop(&mirror, &state, &serial, parts, ctl, stop).await
}

/// 把共用层的指令编码成 scrcpy 控制消息
fn encode(cmd: Cmd) -> Vec<Vec<u8>> {
    match cmd {
        Cmd::Ctl(ctl) => control::encode(&ctl).unwrap_or_default(),
        Cmd::ResetVideo => control::encode(&control::Ctl::Cmd { name: "reset_video".to_string() }).unwrap_or_default(),
    }
}

/// 会话结束时移除 adb forward
struct Forward {
    adb: PathBuf,
    serial: String,
    port: u16,
}

impl Drop for Forward {
    fn drop(&mut self) {
        let adb = self.adb.clone();
        let serial = self.serial.clone();
        let spec = format!("tcp:{}", self.port);
        tokio::spawn(async move {
            let _ = adb::run(&adb, &["-s", &serial, "forward", "--remove", &spec]).await;
        });
    }
}

/// 同时启动的设备数上限：不同设备并行启动，同一台设备由 `Mirror.life` 串行化
fn start_slots() -> &'static tokio::sync::Semaphore {
    static SLOTS: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        let slots = std::env::var("DROIDBRIDGE_START_SLOTS").ok().and_then(|n| n.parse::<usize>().ok())
            .unwrap_or_else(|| cores.clamp(4, 12)).clamp(1, 64);
        tokio::sync::Semaphore::new(slots)
    })
}

/// 启动阶段拿到的通道
struct Parts {
    child: tokio::process::Child,
    video: TcpStream,
    audio: Option<TcpStream>,
    control: TcpStream,
    /// 进程存活期间一直持有，结束时移除 adb forward
    _forward: Forward,
}

/// 推送 scrcpy-server、建立 adb forward 并启动它，然后连接视频 / 声音 / 控制通道
async fn setup(mirror: &Arc<Mirror>, state: &Arc<AppState>, serial: &str, opts: &StreamOpts) -> Result<Parts, String> {
    let adb = &state.cfg.adb;
    let jar = state.cfg.server_jar.to_string_lossy().into_owned();
    // 限制同时启动的设备数；同一台设备的重入由 Mirror.life 挡住
    let slot = start_slots().acquire().await;
    // 和启动并行：设备屏幕上是否自带导航按键
    let nav = tokio::spawn(adb::nav_buttons(adb.clone(), serial.to_string()));

    mirror.broadcast_status(&tr!("推送 scrcpy-server…", "Pushing scrcpy-server…"));
    // 慢速链路（USB 2.0）推送可能需要较长时间
    adb::run_timeout(adb, &["-s", serial, "push", &jar, DEVICE_JAR], Duration::from_secs(120))
        .await
        .map_err(|e| tr!("推送 scrcpy-server 失败：{e}", "Failed to push scrcpy-server: {e}"))?;

    let scid = crate::util::random_scid();
    let local = format!("localabstract:scrcpy_{scid:08x}");
    let port: u16 = adb::run(adb, &["-s", serial, "forward", "tcp:0", &local])
        .await
        .map_err(|e| tr!("adb forward 失败：{e}", "adb forward failed: {e}"))?
        .trim()
        .parse()
        .map_err(|_| tr!("adb forward 未返回端口（adb 版本过旧？）", "adb forward returned no port (adb too old?)"))?;
    let forward = Forward { adb: adb.clone(), serial: serial.to_string(), port };

    mirror.broadcast_status(&tr!("启动 scrcpy-server…", "Starting scrcpy-server…"));
    let mut args: Vec<String> = [
        "-s",
        serial,
        "shell",
        &format!("CLASSPATH={DEVICE_JAR}"),
        "app_process",
        "/",
        "com.genymobile.scrcpy.Server",
        crate::scrcpy_version(),
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.push(format!("scid={scid:08x}"));
    args.push("log_level=info".into());
    args.push("tunnel_forward=true".into());
    if opts.audio {
        args.push("audio=true".into());
        args.push(format!("audio_codec={}", if opts.audio_codec == "raw" { "raw" } else { "opus" }));
        if opts.audio_dup {
            args.push("audio_dup=true".into());
        }
    } else {
        args.push("audio=false".into());
    }
    args.push("control=true".into());
    args.push("cleanup=true".into());
    args.push("video_codec=h264".into());
    args.push("clipboard_autosync=true".into());
    if opts.max_size > 0 {
        args.push(format!("max_size={}", opts.max_size));
    }
    if opts.bit_rate > 0 {
        args.push(format!("video_bit_rate={}", opts.bit_rate));
    }
    if opts.max_fps > 0 {
        args.push(format!("max_fps={}", opts.max_fps));
    }
    if opts.stay_awake {
        args.push("stay_awake=true".into());
    }

    let mut child = adb::command(adb)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| tr!("启动 adb shell 失败：{e}", "Failed to start adb shell: {e}"))?;

    // 设备端日志：写入本地日志，错误行同时推给所有观看者
    for pipe in [
        child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
        child.stderr.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
    ]
    .into_iter()
    .flatten()
    {
        let mirror = mirror.clone();
        let serial = serial.to_string();
        tokio::spawn(async move {
            let mut lines = BufReader::new(pipe).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!("[{serial}] device: {line}");
                if line.contains("ERROR") || line.contains("Exception") || line.contains("WARN") {
                    mirror.broadcast(&text(json!({"type":"log","msg":line})));
                }
            }
        });
    }

    // 连接视频通道：设备端 socket 就绪前，adb 会接受连接后立刻断开，需要重试直到读到 dummy byte
    let mut video = None;
    for _ in 0..100 {
        if let Ok(Some(st)) = child.try_wait() {
            return Err(tr!("scrcpy-server 启动失败并退出（{st}），请检查设备是否已授权 USB 调试", "scrcpy-server exited ({st}); make sure USB debugging is authorized on the device"));
        }
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)).await {
            let mut b = [0u8; 1];
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(2), s.read_exact(&mut b)).await {
                video = Some(s);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut video = video.ok_or_else(|| tr!("连接 scrcpy-server 超时", "Timed out connecting to scrcpy-server"))?;
    // 通道顺序：视频、声音、控制
    let audio = if opts.audio {
        Some(
            TcpStream::connect(("127.0.0.1", port))
                .await
                .map_err(|e| tr!("连接声音通道失败：{e}", "Failed to open audio channel: {e}"))?,
        )
    } else {
        None
    };
    let control = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| tr!("连接控制通道失败：{e}", "Failed to open control channel: {e}"))?;
    let _ = video.set_nodelay(true);
    let _ = control.set_nodelay(true);
    drop(slot);

    // 设备名（64 字节，\0 结尾）+ 视频编码 ID
    let mut name = [0u8; 64];
    video.read_exact(&mut name).await.map_err(|e| tr!("读取设备信息失败：{e}", "Failed to read device info: {e}"))?;
    let end = name.iter().position(|&b| b == 0).unwrap_or(64);
    let device_name = String::from_utf8_lossy(&name[..end]).into_owned();

    let mut cid = [0u8; 4];
    video.read_exact(&mut cid).await.map_err(|e| tr!("读取编码信息失败：{e}", "Failed to read codec info: {e}"))?;
    let codec_id = u32::from_be_bytes(cid);
    match codec_id {
        0 => return Err(tr!("设备禁用了视频流", "The device disabled the video stream")),
        1 => return Err(tr!("设备端视频配置错误（可尝试降低分辨率）", "Video configuration error on the device (try a lower resolution)")),
        _ => {}
    }
    let codec = String::from_utf8_lossy(&cid).trim_matches('\0').to_string();
    let nav_buttons = tokio::time::timeout(Duration::from_secs(2), nav).await.ok().and_then(Result::ok).flatten();
    mirror.publish_meta(json!({"type":"meta","device_name":device_name,"codec":codec,"serial":serial,"nav_buttons":nav_buttons,"kind":"android"}));

    Ok(Parts { child, video, audio, control, _forward: forward })
}

/// 会话主循环一轮的结果
enum LoopEnd {
    /// 被要求停止（重启、最后一个观看者离开）
    Stop,
    /// 有控制指令要写入（None 表示控制通道已关闭）
    Ctl(Option<Cmd>),
    /// 视频读任务结束
    Video(Result<Result<(), String>, tokio::task::JoinError>),
    /// scrcpy-server 退出
    Exit(std::io::Result<std::process::ExitStatus>),
}

/// 会话主循环：转发控制指令，等待停止信号 / 视频流断开 / scrcpy-server 退出
async fn run_loop(
    mirror: &Arc<Mirror>,
    state: &Arc<AppState>,
    serial: &str,
    parts: Parts,
    mut ctl_rx: mpsc::Receiver<Cmd>,
    mut stop_rx: oneshot::Receiver<()>,
) -> Result<(), String> {
    let Parts { mut child, video, audio, control, _forward } = parts;
    let (ctl_r, mut ctl_w) = control.into_split();
    let mut video_task = tokio::spawn(read_video(mirror.clone(), video));
    let msg_task = tokio::spawn(read_device_msgs(mirror.clone(), ctl_r));
    let audio_task = audio.map(|a| {
        let _ = a.set_nodelay(true);
        tokio::spawn(read_audio(mirror.clone(), a))
    });
    let agent_task = tokio::spawn(agent_events(mirror.clone(), state.clone()));
    let tick_task = tokio::spawn(idle_ticker(mirror.clone()));

    let result = loop {
        // 先算出这一轮发生了什么事（select 结束后才能再用 ctl_rx）
        let end = tokio::select! {
            _ = &mut stop_rx => LoopEnd::Stop,
            m = ctl_rx.recv() => LoopEnd::Ctl(m),
            r = &mut video_task => LoopEnd::Video(r),
            exit = child.wait() => LoopEnd::Exit(exit),
        };
        match end {
            LoopEnd::Stop => {
                // 停止前先把已经排队的控制指令写完（例如重启前的 touch cancel）
                let mut broken = false;
                while let Ok(cmd) = ctl_rx.try_recv() {
                    for buf in encode(cmd) {
                        if ctl_w.write_all(&buf).await.is_err() {
                            broken = true;
                            break;
                        }
                    }
                    if broken {
                        break;
                    }
                }
                break Ok(());
            }
            LoopEnd::Ctl(Some(cmd)) => {
                let mut err = None;
                for buf in encode(cmd) {
                    if let Err(e) = ctl_w.write_all(&buf).await {
                        err = Some(tr!("写入控制通道失败：{e}", "Failed to write control channel: {e}"));
                        break;
                    }
                }
                if let Some(e) = err {
                    break Err(e);
                }
            }
            LoopEnd::Ctl(None) => break Err(tr!("控制通道已关闭", "The control channel was closed")),
            LoopEnd::Video(r) => {
                break Err(match r {
                    Ok(Err(e)) => e,
                    _ => tr!("视频流已结束", "Video stream ended"),
                });
            }
            LoopEnd::Exit(exit) => {
                let st = exit.map(|s| s.to_string()).unwrap_or_default();
                break Err(tr!("scrcpy-server 已退出（{st}）", "scrcpy-server exited ({st})"));
            }
        }
    };

    video_task.abort();
    msg_task.abort();
    agent_task.abort();
    tick_task.abort();
    if let Some(t) = audio_task {
        t.abort();
    }
    let _ = child.kill().await;
    tracing::info!("[{serial}] session loop end");
    result
}

/// 声音流：编码 ID，然后是带 12 字节头的数据包。转发给浏览器时 flags 置 bit2（0x04）
async fn read_audio(mirror: Arc<Mirror>, s: TcpStream) {
    // 一次读入多个包，避免每个包头 / 包体各触发一次系统调用
    let mut s = BufReader::with_capacity(16 * 1024, s);
    let mut cid = [0u8; 4];
    if s.read_exact(&mut cid).await.is_err() {
        return;
    }
    match u32::from_be_bytes(cid) {
        0 => {
            let msg = tr!("这台设备不支持声音转发（需要 Android 11 及以上；Android 11 需在开始投屏时解锁屏幕）", "This device cannot forward audio (requires Android 11+; on Android 11 the screen must be unlocked when mirroring starts)");
            mirror.publish_audio_state(json!({"type":"audio","state":"unsupported","msg":msg}));
            return;
        }
        1 => {
            let msg = tr!("设备端声音配置错误", "Audio configuration error on the device");
            mirror.publish_audio_state(json!({"type":"audio","state":"error","msg":msg}));
            return;
        }
        _ => {}
    }
    let codec = String::from_utf8_lossy(&cid).trim_matches(char::from(0)).to_string();
    mirror.publish_audio_state(json!({"type":"audio","state":"on","codec":codec}));
    let mut hdr = [0u8; 12];
    loop {
        if s.read_exact(&mut hdr).await.is_err() {
            return;
        }
        let pts_flags = u64::from_be_bytes(hdr[0..8].try_into().unwrap());
        let len = u32::from_be_bytes(hdr[8..12].try_into().unwrap()) as usize;
        if len == 0 || len > 4 * 1024 * 1024 {
            return;
        }
        let config = pts_flags & (1 << 62) != 0;
        let pts = pts_flags & ((1 << 61) - 1);
        let mut buf = vec![0u8; 9 + len];
        buf[0] = 0x04 | u8::from(config);
        buf[1..9].copy_from_slice(&pts.to_be_bytes());
        if s.read_exact(&mut buf[9..]).await.is_err() {
            return;
        }
        mirror.publish_audio(Bytes::from(buf));
    }
}

/// 视频流：session 包更新画面尺寸，其余转发给观看者
async fn read_video(mirror: Arc<Mirror>, s: TcpStream) -> Result<(), String> {
    // 一次读入多个包，避免每个包头 / 包体各触发一次系统调用
    let mut s = BufReader::with_capacity(64 * 1024, s);
    let mut hdr = [0u8; 12];
    loop {
        s.read_exact(&mut hdr).await.map_err(|_| tr!("视频流已断开", "Video stream disconnected"))?;
        if hdr[0] & 0x80 != 0 {
            // session 包：视频尺寸变化（旋转等）
            let w = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
            let h = u32::from_be_bytes(hdr[8..12].try_into().unwrap());
            mirror.publish_session(w, h);
            continue;
        }
        let pts_flags = u64::from_be_bytes(hdr[0..8].try_into().unwrap());
        let len = u32::from_be_bytes(hdr[8..12].try_into().unwrap()) as usize;
        if len == 0 || len > 64 * 1024 * 1024 {
            return Err(tr!("无效的视频包长度：{len}", "Invalid video packet length: {len}"));
        }
        let config = pts_flags & (1 << 62) != 0;
        let key = pts_flags & (1 << 61) != 0;
        let pts = pts_flags & ((1 << 61) - 1);
        let mut buf = vec![0u8; 9 + len];
        buf[0] = u8::from(config) | (u8::from(key) << 1);
        buf[1..9].copy_from_slice(&pts.to_be_bytes());
        s.read_exact(&mut buf[9..]).await.map_err(|_| tr!("视频流已断开", "Video stream disconnected"))?;
        mirror.publish_video(Bytes::from(buf), config, key);
    }
}

/// 解析设备端发来的消息（剪贴板等）
async fn read_device_msgs(mirror: Arc<Mirror>, r: OwnedReadHalf) {
    let mut r = BufReader::new(r);
    loop {
        let Ok(t) = r.read_u8().await else { return };
        match t {
            0 => {
                // clipboard: len u32 + utf8
                let Ok(len) = r.read_u32().await else { return };
                let mut buf = vec![0u8; len as usize];
                if r.read_exact(&mut buf).await.is_err() {
                    return;
                }
                let s = String::from_utf8_lossy(&buf).into_owned();
                mirror.on_device_clipboard(s);
            }
            1 => {
                // ack clipboard: sequence u64
                match r.read_u64().await {
                    Ok(seq) => mirror.on_device_ack(seq),
                    Err(_) => return,
                }
            }
            2 => {
                // uhid output: id u16, size u16, data
                let Ok(_id) = r.read_u16().await else { return };
                let Ok(size) = r.read_u16().await else { return };
                let mut buf = vec![0u8; size as usize];
                if r.read_exact(&mut buf).await.is_err() {
                    return;
                }
            }
            other => {
                tracing::warn!("unknown device message type {other}; stop parsing");
                // 继续读空，避免设备端写阻塞
                let mut sink = [0u8; 4096];
                while let Ok(n) = r.read(&mut sink).await {
                    if n == 0 {
                        return;
                    }
                }
                return;
            }
        }
    }
}
