//! 鸿蒙投屏的端到端测试（不需要真机）：
//! - `hdc` 用 examples/fake_hdc.rs（把每次调用的参数写进 `$FAKE_HDC_LOG`，端口转发接到下面的假服务）；
//! - 设备端的画面服务是本文件里的假 gRPC 服务（h2），控制通道是一个记下每个触摸请求的 TCP 服务。
//!
//! 环境变量是进程级的，所以所有场景都放在同一个 `#[tokio::test]` 里顺序执行。

use bytes::Bytes;
use droidbridge::Config;
use futures_util::{SinkExt, StreamExt};
use http::{Response, StatusCode};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 假 hdc 报告的设备
const KEY: &str = "HOSFAKE1";
const TIMEOUT: Duration = Duration::from_secs(15);
const HEAD: &[u8] = b"_uitestkit_rpc_message_head_";
const TAIL: &[u8] = b"_uitestkit_rpc_message_tail_";
/// 能在假设备上加载的采集库：排在第三个，用来验证前两个加载失败后会换下一个
const LOADABLE: &str = "libscreen_casting_6.4-20260113.z.so";
/// 华为 Mate 60 上采集库送出的参数集（SPS + PPS），画面 1216×2688
const CONFIG: [u8; 31] = [
    0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x34, 0xac, 0xb7, 0x02, 0x60, 0x0a, 0x89, 0x35, 0x01, 0x0d, 0x05, 0x07, 0x84, 0x02, 0x17, 0x00, 0x00,
    0x00, 0x01, 0x68, 0xee, 0x33, 0xc8, 0xf0,
];
const KEYFRAME: [u8; 6] = [0x00, 0x00, 0x00, 0x01, 0x65, 0x11];
const DELTA: [u8; 5] = [0x00, 0x00, 0x01, 0x41, 0x22];

// ---------------------------------------------------------------- WebSocket 小工具

async fn connect(port: u16, vid: &str, who: &str) -> Ws {
    let url = format!("ws://127.0.0.1:{port}/ws/stream?serial={KEY}&vid={vid}&who={who}");
    let (ws, _) = tokio_tungstenite::connect_async(url.as_str()).await.unwrap_or_else(|e| panic!("连接 {url} 失败：{e}"));
    ws
}

async fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::text(v.to_string())).await.expect("发送控制指令失败");
}

fn json_of(m: &Message) -> Option<Value> {
    match m {
        Message::Text(t) => serde_json::from_str(t.as_str()).ok(),
        _ => None,
    }
}

fn is_type(m: &Message, ty: &str) -> bool {
    json_of(m).is_some_and(|v| v["type"] == ty)
}

/// 提示文字跟随系统语言（CI 上是英文）：中文、英文都认
fn either(s: &str, zh: &str, en: &str) -> bool {
    s.contains(zh) || s.contains(en)
}

/// 二进制视频包的 flags（bit0 配置包、bit1 关键帧）
fn flags(m: &Message) -> Option<u8> {
    match m {
        Message::Binary(b) => b.first().copied(),
        _ => None,
    }
}

fn config_packet(m: &Message) -> Option<&[u8]> {
    match m {
        Message::Binary(b) if flags(m).is_some_and(|f| f & 1 != 0) => Some(&b[9..]),
        _ => None,
    }
}

fn has_key(msgs: &[Message]) -> bool {
    msgs.iter().any(|m| flags(m).is_some_and(|f| f & 3 == 2))
}

fn viewers_len(m: &Message) -> Option<usize> {
    json_of(m).filter(|v| v["type"] == "viewers").and_then(|v| v["list"].as_array().map(Vec::len))
}

/// 一直读到 `done` 对“已收到的所有消息”成立为止（不会漏掉先到的消息）
async fn recv_all_until(ws: &mut Ws, what: &str, done: impl FnMut(&[Message]) -> bool) -> Vec<Message> {
    recv_all_within(ws, what, TIMEOUT, done).await
}

/// 同 recv_all_until，可以指定等待上限（设备端启动可能要换几个采集库，比较慢）。
/// 画面帧会一直到来，所以按总时间计：到了 `within` 还不满足就超时
async fn recv_all_within(ws: &mut Ws, what: &str, within: Duration, mut done: impl FnMut(&[Message]) -> bool) -> Vec<Message> {
    let deadline = Instant::now() + within;
    let mut got: Vec<Message> = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            panic!("等待 {what} 超时，已收到 {} 条消息", got.len());
        }
        match tokio::time::timeout(left, ws.next()).await {
            Ok(Some(Ok(m))) => {
                got.push(m);
                if done(&got) {
                    return got;
                }
            }
            Ok(Some(Err(e))) => panic!("等待 {what} 时 WebSocket 出错：{e}"),
            Ok(None) => panic!("等待 {what} 时 WebSocket 已关闭，已收到 {} 条消息", got.len()),
            Err(_) => panic!("等待 {what} 超时，已收到 {} 条消息", got.len()),
        }
    }
}

/// 读出接下来 `ms` 之内收到的消息；时间到了就返回，不算超时
async fn drain_for(ws: &mut Ws, ms: u64) -> Vec<Message> {
    let mut got: Vec<Message> = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return got;
        }
        match tokio::time::timeout(left, ws.next()).await {
            Ok(Some(Ok(m))) => got.push(m),
            Ok(Some(Err(_))) | Ok(None) | Err(_) => return got,
        }
    }
}

/// 等到这台设备的会话全部结束
async fn wait_no_session(port: u16, what: &str) {
    let deadline = Instant::now() + TIMEOUT;
    while !http_json(port, "/api/mirrors").await["list"].as_array().is_some_and(Vec::is_empty) {
        assert!(Instant::now() < deadline, "{what}：会话没有结束");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 消息里的 notice 提示文字
fn notices(msgs: &[Message]) -> Vec<String> {
    msgs.iter().filter_map(|m| json_of(m).filter(|v| v["type"] == "notice").and_then(|v| v["msg"].as_str().map(str::to_string))).collect()
}

/// 极简 HTTP GET，返回响应里的 JSON
async fn http_json(port: u16, path: &str) -> Value {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.expect("连接服务器失败");
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    // 响应可能是对象（`/api/mirrors`）或数组（`/api/devices`）
    let start = text.find(['[', '{']).unwrap_or_else(|| panic!("{path} 没有返回 JSON：{text}"));
    let (open, close) = if text.as_bytes()[start] == b'[' { ('[', ']') } else { ('{', '}') };
    let end = text.rfind(close).unwrap_or(start);
    assert!(text.as_bytes()[start] == open as u8 && text.contains(close), "{path} 返回的不是 JSON：{text}");
    serde_json::from_str(&text[start..=end]).unwrap_or_else(|e| panic!("{path} 返回的不是 JSON：{e}：{text}"))
}

/// 极简 HTTP GET，返回状态码和响应正文（预览接口返回的是文件内容，不是 JSON）
async fn http_get(port: u16, path: &str) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.expect("连接服务器");
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf).into_owned();
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).expect("响应里没有状态码");
    let body = buf[head.find("\r\n\r\n").expect("响应没有结束头部") + 4..].to_vec();
    (status, body)
}

/// 调用文件管理接口（`/api/files/<name>`），返回响应里的 JSON
async fn files_call(port: u16, name: &str, body: Value) -> Value {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.expect("连接服务器");
    let body = body.to_string();
    let req = format!("POST /api/files/{name} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let start = text.find('{').unwrap_or_else(|| panic!("/api/files/{name} 没有返回 JSON：{text}"));
    let end = text.rfind('}').unwrap_or(start);
    serde_json::from_str(&text[start..=end]).unwrap_or_else(|e| panic!("/api/files/{name} 返回的不是 JSON：{e}：{text}"))
}

/// 轮询到 `f` 成立
async fn wait_for(what: &str, f: impl FnMut() -> bool) {
    wait_for_within(what, TIMEOUT, f).await;
}

/// 同 wait_for，可以指定最长等待时间
async fn wait_for_within(what: &str, within: Duration, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !f() {
        assert!(Instant::now() < deadline, "等待 {what} 超时");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("droidbridge-harmony-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fake_hdc() -> PathBuf {
    let name = if cfg!(windows) { "fake_hdc.exe" } else { "fake_hdc" };
    std::env::current_exe()
        .unwrap()
        .ancestors()
        .skip(1)
        .map(|d| d.join("examples").join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("没有找到假 hdc（先运行 cargo build --example fake_hdc）"))
}

fn hdc_log(path: &PathBuf) -> Vec<String> {
    std::fs::read_to_string(path).unwrap().lines().map(str::to_string).collect()
}

// ---------------------------------------------------------------- 假设备端服务

/// 画面服务收到的情况
struct Cast {
    /// 每一路画面开始的时间（`onStart` 的次数）
    starts: Mutex<Vec<Instant>>,
    idr: AtomicUsize,
    /// 有关键帧请求时递增
    idr_tx: watch::Sender<u64>,
    /// 测试要求结束当前画面时递增
    drop_tx: watch::Sender<u64>,
    /// 打开后关键帧请求的应答一直不结束（设备卡住的情况）
    hang_idr: AtomicBool,
}

/// 控制通道收到的触摸：动作、x、y
type Touches = Arc<Mutex<Vec<(String, i32, i32)>>>;

fn varint(mut n: usize, out: &mut Vec<u8>) {
    while n >= 128 {
        out.push((n as u8 & 127) | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

fn field(tag: u8, bytes: &[u8], out: &mut Vec<u8>) {
    varint(tag as usize, out);
    varint(bytes.len(), out);
    out.extend_from_slice(bytes);
}

/// 一条 `ReplyMessage`（gRPC 消息）：键值表里放 flags / pts / data
fn reply(flags: u8, pts: u64, data: &[u8]) -> Bytes {
    let number = |tag: u8, n: usize| {
        let mut v = vec![tag];
        varint(n, &mut v);
        v
    };
    let mut data_field = Vec::new();
    field(0x2a, data, &mut data_field);
    let mut msg = Vec::new();
    for (key, value) in [("flags", number(0x08, flags as usize)), ("pts", number(0x08, pts as usize)), ("data", data_field)] {
        let mut entry = Vec::new();
        field(0x0a, key.as_bytes(), &mut entry);
        field(0x12, &value, &mut entry);
        field(0x1a, &entry, &mut msg);
    }
    let mut wire = vec![0];
    wire.extend_from_slice(&(msg.len() as u32).to_be_bytes());
    wire.extend_from_slice(&msg);
    Bytes::from(wire)
}

async fn cast_server(listener: TcpListener, cast: Arc<Cast>) {
    while let Ok((io, _)) = listener.accept().await {
        let cast = cast.clone();
        tokio::spawn(async move {
            // DroidBridge 建立转发后会先探测端口，那种连接没有 HTTP/2 前言：握手失败是正常的
            let Ok(mut conn) = h2::server::handshake(io).await else { return };
            while let Some(Ok((req, respond))) = conn.accept().await {
                let cast = cast.clone();
                tokio::spawn(async move { serve_rpc(req, respond, cast).await });
            }
        });
    }
}

/// 出不了画面的采集库：接受订阅，但一直不应答，直到对方放弃
async fn silent_server(listener: TcpListener) {
    while let Ok((io, _)) = listener.accept().await {
        tokio::spawn(async move {
            let Ok(mut conn) = h2::server::handshake(io).await else { return };
            // 应答端要留着：一放掉，连接就会被重置，对方马上报错，而不是等到超时
            let mut held = Vec::new();
            while let Some(Ok((_req, respond))) = conn.accept().await {
                held.push(respond);
            }
        });
    }
}

async fn serve_rpc(req: http::Request<h2::RecvStream>, mut respond: h2::server::SendResponse<Bytes>, cast: Arc<Cast>) {
    let path = req.uri().path().to_string();
    let mut body = req.into_body();
    while let Some(Ok(_)) = body.data().await {}
    match path.as_str() {
        "/ScrcpyService/onStart" => {
            cast.starts.lock().unwrap().push(Instant::now());
            // 可以让第一帧晚一点到（FAKE_HDC_VIDEO_DELAY_MS，毫秒），用来检查收到画面之前程序做了什么
            if let Ok(ms) = std::env::var("FAKE_HDC_VIDEO_DELAY_MS") {
                tokio::time::sleep(Duration::from_millis(ms.parse().unwrap_or(0))).await;
            }
            let mut idr = cast.idr_tx.subscribe();
            let mut drop = cast.drop_tx.subscribe();
            let Ok(mut send) = respond.send_response(Response::new(()), false) else { return };
            // 先给参数集和一帧关键帧，之后持续给普通帧；收到关键帧请求就再给一帧关键帧
            if send.send_data(reply(8, 0, &CONFIG), false).is_err() || send.send_data(reply(2, 1_000_000, &KEYFRAME), false).is_err() {
                return;
            }
            let mut pts = 2u64;
            loop {
                tokio::select! {
                    _ = idr.changed() => {
                        if send.send_data(reply(2, pts * 1_000_000, &KEYFRAME), false).is_err() {
                            return;
                        }
                    }
                    _ = drop.changed() => {
                        let _ = send.send_trailers(http::HeaderMap::new());
                        return;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        if send.send_data(reply(0, pts * 1_000_000, &DELTA), false).is_err() {
                            return;
                        }
                    }
                }
                pts += 1;
            }
        }
        "/ScrcpyService/onRequestIDRFrame" => {
            cast.idr.fetch_add(1, Ordering::SeqCst);
            if cast.hang_idr.load(Ordering::SeqCst) {
                // 设备卡住的情况：应答只给出响应头，正文一直不结束，也不给关键帧，直到测试结束
                let _ = respond.send_response(Response::new(()), false);
                std::future::pending::<()>().await;
            }
            let _ = cast.idr_tx.send(cast.idr.load(Ordering::SeqCst) as u64);
            let _ = respond.send_response(Response::new(()), true);
        }
        _ => {
            let resp = Response::builder().status(StatusCode::NOT_FOUND).body(()).unwrap();
            let _ = respond.send_response(resp, true);
        }
    }
}

/// 假 hdc 转来 `add <端口> video|silent|input` / `rm <端口>`：在本机起或停一条通到假服务的转发。处理完回 1 个字节
async fn forwards(listener: TcpListener, video: u16, silent: u16, input: u16) {
    let mut tasks: std::collections::HashMap<u16, tokio::task::JoinHandle<()>> = Default::default();
    while let Ok((io, _)) = listener.accept().await {
        let (rd, mut wr) = io.into_split();
        let mut line = String::new();
        if BufReader::new(rd).read_line(&mut line).await.is_err() {
            continue;
        }
        let mut words = line.split_whitespace();
        match (words.next(), words.next(), words.next()) {
            (Some("add"), Some(port), Some(kind)) => {
                let port: u16 = port.parse().unwrap();
                let target = match kind {
                    "video" => video,
                    "silent" => silent,
                    _ => input,
                };
                let service = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
                tasks.insert(port, tokio::spawn(async move { relay(service, target).await }));
            }
            (Some("rm"), Some(port), _) => {
                let port: u16 = port.parse().unwrap();
                if let Some(t) = tasks.remove(&port) {
                    t.abort();
                }
            }
            _ => {}
        }
        let _ = wr.write_all(b"1").await;
    }
}

/// 把 `listener` 上收到的连接接到本机的 `target` 端口
async fn relay(listener: TcpListener, target: u16) {
    while let Ok((client, _)) = listener.accept().await {
        tokio::spawn(async move {
            if let Ok(mut up) = TcpStream::connect(("127.0.0.1", target)).await {
                let mut client = client;
                let _ = tokio::io::copy_bidirectional(&mut client, &mut up).await;
            }
        });
    }
}

/// 控制通道：记下每个触摸请求，并按设备的做法回一个应答
async fn input_server(listener: TcpListener, touches: Touches) {
    while let Ok((io, _)) = listener.accept().await {
        let touches = touches.clone();
        tokio::spawn(async move {
            let (rd, mut wr) = io.into_split();
            let mut rd = BufReader::new(rd);
            loop {
                let mut mark = [0u8; HEAD.len()];
                if rd.read_exact(&mut mark).await.is_err() || mark != HEAD {
                    return;
                }
                let mut len = [0u8; 8];
                if rd.read_exact(&mut len).await.is_err() {
                    return;
                }
                let mut body = vec![0u8; u64::from_be_bytes(len) as usize];
                if rd.read_exact(&mut body).await.is_err() {
                    return;
                }
                let mut tail = [0u8; TAIL.len()];
                if rd.read_exact(&mut tail).await.is_err() || tail != TAIL {
                    return;
                }
                let Ok(v) = serde_json::from_slice::<Value>(&body) else { return };
                touches.lock().unwrap().push((v["params"]["api"].as_str().unwrap_or("").to_string(), v["params"]["args"]["x"].as_i64().unwrap_or(-1) as i32, v["params"]["args"]["y"].as_i64().unwrap_or(-1) as i32));
                if wr.write_all(b"{\"result\":null}").await.is_err() {
                    return;
                }
            }
        });
    }
}

// ---------------------------------------------------------------- 测试

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn harmony_mirror_end_to_end() {
    let dir = temp_dir();
    let hdc = fake_hdc();
    let log = dir.join("hdc.log");
    std::fs::write(&log, b"").unwrap();

    let cast = Arc::new(Cast { starts: Mutex::new(Vec::new()), idr: AtomicUsize::new(0), idr_tx: watch::channel(0).0, drop_tx: watch::channel(0).0, hang_idr: AtomicBool::new(false) });
    let touches: Touches = Arc::default();
    let video = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let input = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let video_port = video.local_addr().unwrap().port();
    let silent_port = silent.local_addr().unwrap().port();
    let input_port = input.local_addr().unwrap().port();
    let control = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let control_port = control.local_addr().unwrap().port().to_string();
    tokio::spawn(cast_server(video, cast.clone()));
    tokio::spawn(silent_server(silent));
    tokio::spawn(input_server(input, touches.clone()));
    tokio::spawn(forwards(control, video_port, silent_port, input_port));
    // 进程级环境变量：假 hdc 用它们写日志、读假服务的端口
    unsafe {
        std::env::set_var("FAKE_HDC_LOG", &log);
        std::env::set_var("FAKE_HDC_STATE", dir.join("state"));
        std::env::set_var("FAKE_HDC_KEY", KEY);
        std::env::set_var("FAKE_HDC_LOADABLE", LOADABLE);
    }
    unsafe {
        std::env::set_var("FAKE_HDC_CONTROL", &control_port);
    }
    droidbridge::hdc::init(Some(hdc.clone()), &dir);

    // 安卓那边没有设备：假 hdc 对 adb 的命令一律不输出
    let started = droidbridge::start(Config {
        bind: "127.0.0.1".into(),
        port: 0,
        https_port: 0,
        token: None,
        name: "TestNode".into(),
        adb: hdc.clone(),
        data_dir: dir.clone(),
        server_jar: dir.join("scrcpy-server"),
        discovery: false,
        media_dir: None,
        open: false,
        allow_hosts: vec![],
        no_plugins: true,
    })
    .await
    .expect("启动 DroidBridge 失败");
    let port = started.port;

    // ---------------------------------------------------------------- 设备列表
    // hdc 发现的设备带着类型和型号出现在列表里
    let deadline = Instant::now() + TIMEOUT;
    let list = loop {
        let list = http_json(port, "/api/devices").await;
        if list.as_array().is_some_and(|l| l.iter().any(|d| d["serial"] == KEY)) {
            break list;
        }
        assert!(Instant::now() < deadline, "设备列表里没有鸿蒙设备：{list}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let dev = &list.as_array().unwrap()[0];
    assert_eq!(dev["kind"], "harmony");
    assert_eq!(dev["model"], "HUAWEI Mate Fake");
    assert_eq!(dev["state"], "device");

    // ---------------------------------------------------------------- 投屏
    // 第一个观看者：设备上启动采集服务和控制通道，收到 meta / 画面尺寸 / 参数集 / 关键帧
    let mut a = connect(port, "vidA", "Alice").await;
    let got = recv_all_within(&mut a, "meta + session + 参数集 + 关键帧", Duration::from_secs(40), |msgs| {
        msgs.iter().any(|m| is_type(m, "meta")) && msgs.iter().any(|m| is_type(m, "session")) && msgs.iter().any(|m| config_packet(m) == Some(&CONFIG[..])) && has_key(msgs) && msgs.iter().any(|m| viewers_len(m) == Some(1))
    })
    .await;
    let meta = got.iter().find_map(|m| json_of(m).filter(|v| v["type"] == "meta")).expect("没有收到 meta");
    assert_eq!(meta["kind"], "harmony");
    assert_eq!(meta["device_name"], "HUAWEI Mate Fake");
    assert_eq!(meta["codec"], "h264");
    let session = got.iter().find_map(|m| json_of(m).filter(|v| v["type"] == "session")).expect("没有收到画面尺寸");
    assert_eq!((session["width"].as_u64(), session["height"].as_u64()), (Some(1216), Some(2688)));
    let lines = hdc_log(&log);
    let starts: Vec<_> = lines.iter().filter(|l| l.contains("--extension-name")).collect();
    assert_eq!(starts.len(), 3, "前两个采集库加载不了，第三个才成功：{starts:?}");
    assert!(starts[0].contains("libscreen_casting_6.6-20260418") && starts[2].contains(LOADABLE), "{starts:?}");
    // 控制通道在后台启动，不挡着画面：等它就绪再测试操作；之前的触摸会被丢弃。
    // 控制扩展在设备上的监听位置有两种可能（本机的 8012 端口、抽象 socket）：DroidBridge 到 /proc/net/tcp 和 /proc/net/unix 里查，
    // 哪一种开始监听就把本机端口转发到哪一个。随包附带的扩展用的是 8012 端口
    wait_for("控制通道就绪", || hdc_log(&log).iter().any(|l| l.contains("fport") && l.ends_with("tcp:8012"))).await;
    assert!(hdc_log(&log).iter().any(|l| l.ends_with("cat /proc/net/tcp /proc/net/tcp6 /proc/net/unix")), "应该到两张表里查控制通道有没有开始监听");
    assert!(!hdc_log(&log).iter().any(|l| l.contains("fport") && l.ends_with("localabstract:uitest_socket")), "扩展在 8012 端口上监听时，不应该转发抽象 socket：{:?}", hdc_log(&log).iter().filter(|l| l.contains("fport")).collect::<Vec<_>>());
    assert!(lines.iter().any(|l| l.ends_with("power-shell wakeup; power-shell timeout -o 86400000")), "没有让设备保持亮屏：{lines:?}");
    assert_eq!(cast.starts.lock().unwrap().len(), 1, "只应该有一路画面");

    // ---------------------------------------------------------------- 操作
    // 触摸：按下、移动、抬起按顺序到达控制通道；第二个触点被忽略。
    // 控制通道刚建好转发时还没开始转发，早到的触摸会被丢弃：没收到就重发一遍
    let touch = |action: u8, id: i64, x: i32, y: i32| json!({"t":"touch","action":action,"id":id,"x":x,"y":y,"w":1216,"h":2688});
    let deadline = Instant::now() + TIMEOUT;
    loop {
        for m in [touch(0, -2, 100, 200), touch(2, -2, 120, 230), touch(0, -3, 300, 400), touch(1, -2, 120, 230)] {
            send(&mut a, m).await;
        }
        let until = Instant::now() + Duration::from_millis(400);
        while touches.lock().unwrap().len() < 3 && Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if touches.lock().unwrap().len() >= 3 {
            break;
        }
        assert!(Instant::now() < deadline, "控制通道一直没有收到触摸");
        touches.lock().unwrap().clear();
    }
    assert_eq!(*touches.lock().unwrap(), vec![("touchDown".into(), 100, 200), ("touchMove".into(), 120, 230), ("touchUp".into(), 120, 230)]);

    // 返回键和文字走 uinput
    send(&mut a, json!({"t":"key","action":0,"code":4,"repeat":0,"meta":0})).await;
    send(&mut a, json!({"t":"key","action":1,"code":4,"repeat":0,"meta":0})).await;
    send(&mut a, json!({"t":"text","text":"it's"})).await;
    wait_for("按键写入 hdc 日志", || hdc_log(&log).iter().any(|l| l.ends_with("uinput -K -d 2 -i 60 -u 2"))).await;
    wait_for("文字写入 hdc 日志", || hdc_log(&log).iter().any(|l| l.ends_with("uinput -K -t 'it'\\''s'"))).await;

    // 鸿蒙不支持的操作：告诉观看者，不发给设备
    send(&mut a, json!({"t":"cmd","name":"notif"})).await;
    let got = recv_all_until(&mut a, "不支持的提示", |msgs| msgs.iter().any(|m| is_type(m, "log"))).await;
    let note = got.iter().find_map(|m| json_of(m).filter(|v| v["type"] == "log")).unwrap();
    assert!(either(note["msg"].as_str().unwrap(), "不支持", "not support"), "{note}");
    assert!(!hdc_log(&log).iter().any(|l| l.contains("uitest uiInput")), "不应该用 uitest uiInput：{lines:?}");

    // 请求关键帧：转成设备的 onRequestIDRFrame
    send(&mut a, json!({"t":"cmd","name":"reset_video"})).await;
    recv_all_until(&mut a, "请求后的关键帧", |msgs| msgs.iter().filter(|m| flags(m).is_some_and(|f| f & 3 == 2)).count() >= 1).await;
    assert_eq!(cast.idr.load(Ordering::SeqCst), 1, "设备应该收到一次关键帧请求");

    // 第二个观看者加入同一个会话：补发已缓存的内容，再请求一次关键帧，不新开画面
    let mut b = connect(port, "vidB", "Bob").await;
    recv_all_until(&mut b, "b 的 meta + 参数集 + 关键帧", |msgs| {
        msgs.iter().any(|m| is_type(m, "meta")) && msgs.iter().any(|m| config_packet(m).is_some()) && has_key(msgs) && msgs.iter().any(|m| viewers_len(m) == Some(2))
    })
    .await;
    assert_eq!(cast.starts.lock().unwrap().len(), 1, "第二个观看者不应该新开一路画面");

    // ---------------------------------------------------------------- 画面中断
    // 设备结束了这一路画面：重新启动设备端的服务再连上，观看者不掉线
    let drops = *cast.drop_tx.borrow() + 1;
    let _ = cast.drop_tx.send_replace(drops);
    recv_all_until(&mut a, "重连后的参数集和关键帧", |msgs| msgs.iter().any(|m| config_packet(m).is_some()) && has_key(msgs)).await;
    {
        let deadline = Instant::now() + TIMEOUT;
        while cast.starts.lock().unwrap().len() < 2 {
            assert!(Instant::now() < deadline, "设备端重新启动后应该开始新的一路画面");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    assert!(cast.idr.load(Ordering::SeqCst) >= 1);
    // 重连时直接用上次成功的采集库
    wait_for("重连时重新启动采集服务", || hdc_log(&log).iter().filter(|l| l.contains("--extension-name")).count() == 4).await;
    assert!(hdc_log(&log).iter().filter(|l| l.contains("--extension-name")).nth(3).is_some_and(|l| l.contains(LOADABLE)));

    // ---------------------------------------------------------------- 关键帧请求没有应答
    // 设备收到关键帧请求后应答一直不结束：等待期间画面照常到达；请求超时后重新连接设备，观看者不掉线
    cast.hang_idr.store(true, Ordering::SeqCst);
    let idrs = cast.idr.load(Ordering::SeqCst);
    let starts = cast.starts.lock().unwrap().len();
    // 会话对 reset_video 限速（每秒一次）：上一个观看者加入时刚请求过关键帧，等限速过去
    tokio::time::sleep(Duration::from_millis(1100)).await;
    send(&mut a, json!({"t":"cmd","name":"reset_video"})).await;
    wait_for("设备收到关键帧请求", || cast.idr.load(Ordering::SeqCst) == idrs + 1).await;
    let since = Instant::now();
    recv_all_until(&mut a, "等待应答期间的画面", |msgs| msgs.iter().filter(|m| flags(m).is_some()).count() >= 10).await;
    assert!(since.elapsed() < Duration::from_secs(4), "关键帧请求没有应答时画面不应该停下来：{:?}", since.elapsed());
    let got = recv_all_within(&mut a, "重新连接后的参数集和关键帧", Duration::from_secs(20), |msgs| msgs.iter().any(|m| config_packet(m).is_some()) && has_key(msgs)).await;
    assert!(!got.iter().any(|m| is_type(m, "error")), "重新连接不应该给观看者报错：{got:?}");
    assert_eq!(cast.starts.lock().unwrap().len(), starts + 1, "关键帧请求超时后应该重新连接设备");
    // 重新连接之后关键帧请求恢复正常
    cast.hang_idr.store(false, Ordering::SeqCst);
    send(&mut a, json!({"t":"cmd","name":"reset_video"})).await;
    recv_all_until(&mut a, "重新连接后请求的关键帧", |msgs| msgs.iter().any(|m| flags(m).is_some_and(|f| f & 3 == 2))).await;
    assert_eq!(cast.idr.load(Ordering::SeqCst), idrs + 2, "重新连接后设备应该再收到一次关键帧请求");

    // ---------------------------------------------------------------- 清理
    // 最后一个观看者离开：结束设备上的进程、撤销转发、删除文件、恢复息屏时间
    drop(b);
    drop(a);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if http_json(port, "/api/mirrors").await["list"].as_array().is_some_and(Vec::is_empty) {
            break;
        }
        assert!(Instant::now() < deadline, "会话没有结束");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // ---------------------------------------------------------------- 文件和日志
    // 鸿蒙设备只能浏览“文档”目录：列出内容、下载、拖到画面上传输；不能新建文件夹
    const DOCS: &str = "/storage/media/100/local/files/Docs";
    let list = files_call(port, "list", json!({"serial": KEY, "path": ""})).await;
    assert_eq!(list["path"], DOCS);
    assert!(list["parent"].is_null(), "文档目录上面没有可访问的目录：{list}");
    assert_eq!(list["items"][0]["name"], "hello.txt");
    assert_eq!(list["space"]["free"], 900 * 1024);
    assert!(either(files_call(port, "list", json!({"serial": KEY, "path": "/sdcard/DCIM"})).await["error"].as_str().unwrap(), "文档目录", "Documents"));
    assert!(either(files_call(port, "mkdir", json!({"serial": KEY, "path": "", "to": "新建"})).await["error"].as_str().unwrap(), "新建文件夹", "creating folders"));

    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let body = b"notes from the computer";
    let req = format!("POST /api/push?serial={KEY}&name=note.txt HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    s.write_all(req.as_bytes()).await.unwrap();
    s.write_all(body).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    assert!(text.contains("Documents/note.txt"), "拖到画面上的文件应该传到文档目录：{text}");
    assert!(hdc_log(&log).iter().any(|l| l.contains("file send") && l.ends_with(&format!("{DOCS}/note.txt"))), " hdc 日志里没有传到文档目录：{}", hdc_log(&log).iter().filter(|l| l.contains("file send")).last().unwrap_or(&String::new()));

    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!("GET /api/files/download?serial={KEY}&path={DOCS}/hello.txt HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    assert!(text.ends_with("hello from device\n"), "下载到的内容不对：{text}");

    // 预览只取文件的开头，不把整个文件取回来：设备上用 head 截取后传回，内容里的 0x00、换行、回车都保持原样
    let recvs = || hdc_log(&log).iter().filter(|l| l.contains("file recv")).count();
    let preview = |name: &str| format!("/api/files/preview?serial={KEY}&path={DOCS}/{name}");
    let recvs_before = recvs();
    let (status, body) = http_get(port, &preview("large.txt")).await;
    assert_eq!(status, 200, "预览 large.txt 失败：{}", String::from_utf8_lossy(&body));
    assert_eq!(body.len(), 512 << 10, "文本预览最多取 512 KB");
    assert!(body.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8), "内容里的 0x00、换行、回车应该保持原样");
    assert!(hdc_log(&log).iter().any(|l| l.ends_with(&format!("head -c 524288 '{DOCS}/large.txt' | base64"))), "应该只取文件的开头：{}", hdc_log(&log).iter().filter(|l| l.contains("large.txt")).last().unwrap_or(&String::new()));
    assert_eq!(recvs(), recvs_before, "预览不应该把整个文件取回来");
    let (status, body) = http_get(port, &preview("hello.txt")).await;
    assert_eq!((status, body), (200, b"hello from device\n".to_vec()));

    // 图片要完整才能解码：先看大小，超过 40 MB 的直接拒绝，不超过的才整个取回
    let (status, body) = http_get(port, &preview("wallpaper.jpg")).await;
    assert_eq!(status, 400, "超过上限的图片不应该预览");
    assert!(String::from_utf8_lossy(&body).contains("52428800"), "应该说明文件太大：{}", String::from_utf8_lossy(&body));
    assert_eq!(recvs(), recvs_before, "超过上限的图片不应该被取回");
    let (status, body) = http_get(port, &preview("photo.jpg")).await;
    assert_eq!(status, 200);
    assert_eq!(body.len(), 1024);
    assert_eq!(recvs(), recvs_before + 1, "不超过上限的图片整个取回");

    // 设备上没有 head：先查大小，超过上限的直接拒绝，不超过的才整个取回
    unsafe {
        std::env::set_var("FAKE_HDC_NO_HEAD", "1");
    }
    let (status, body) = http_get(port, &preview("hello.txt")).await;
    assert_eq!((status, body), (200, b"hello from device\n".to_vec()));
    assert!(hdc_log(&log).iter().any(|l| l.ends_with(&format!("stat -c %s '{DOCS}/hello.txt'"))), "head 不可用时应该先查文件大小");
    let (status, _) = http_get(port, &preview("large.txt")).await;
    assert_eq!(status, 400, "head 不可用时超过上限的文件不应该预览");
    unsafe {
        std::env::remove_var("FAKE_HDC_NO_HEAD");
    }
    assert_eq!(recvs(), recvs_before + 2, "不超过上限的文件才整个取回");

    // 日志：设备一连接就开始记录，日志接口能读到 hilog 的内容
    let (mut log_ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws/logcat?serial={KEY}&v=2").as_str()).await.expect("连接日志接口");
    // 和日志面板一样：先说明要看哪一段，服务端才会推送
    log_ws.send(Message::text(json!({"t": "view", "g": 1}).to_string())).await.unwrap();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let m = tokio::time::timeout(left, log_ws.next()).await.expect("等待日志超时").expect("日志连接出错").expect("日志连接已关闭");
        if m.to_text().is_ok_and(|t| t.contains("MountCarrierToShared")) {
            break;
        }
    }
    drop(log_ws);

    wait_for("设备上的清理", || {
        let lines = hdc_log(&log);
        lines.iter().any(|l| l.contains("kill -9 4100")) && lines.iter().any(|l| l.contains("kill -9 4200"))
    })
    .await;
    let lines = hdc_log(&log);
    assert!(lines.iter().filter(|l| l.contains("fport rm")).count() >= 2, "应该撤销两条端口转发：{lines:?}");
    assert!(lines.iter().any(|l| l.contains("fport rm") && l.ends_with("tcp:8012")), "应该撤销到控制通道的转发：{lines:?}");
    assert!(lines.iter().any(|l| l.ends_with("rm -f /data/local/tmp/agent.so")), "{lines:?}");
    assert!(lines.iter().any(|l| l.ends_with(&format!("rm -f /data/local/tmp/{LOADABLE}"))), "{lines:?}");
    assert!(lines.iter().any(|l| l.ends_with("power-shell timeout -r")), "应该恢复设备的息屏时间：{lines:?}");

    // ---------------------------------------------------------------- 控制通道还没就绪时的触摸
    // 画面先出来，控制通道要过一会儿才开始监听：这期间点了画面，触摸发不出去，观看者收到提示；连续点击不会刷屏
    const PENDING_NOTICE: [&str; 2] = ["控制通道正在启动，请稍候再试", "The input channel is starting; try again in a moment"];
    let since = hdc_log(&log).len();
    unsafe {
        std::env::set_var("FAKE_HDC_INPUT_DELAY_MS", "60000");
    }
    let mut c = connect(port, "vidC", "Carol").await;
    recv_all_until(&mut c, "c 的 meta + 关键帧", |msgs| msgs.iter().any(|m| is_type(m, "meta")) && has_key(msgs)).await;
    send(&mut c, touch(0, -4, 10, 10)).await;
    send(&mut c, touch(1, -4, 10, 10)).await;
    let got = recv_all_until(&mut c, "控制通道还在启动的提示", |msgs| !notices(msgs).is_empty()).await;
    let notes = notices(&got);
    assert_eq!(notes.len(), 1, "应该提示一次：{notes:?}");
    assert!(PENDING_NOTICE.contains(&notes[0].as_str()), "提示的文字不对：{notes:?}");
    // 紧接着再点几下：限速期间不再提示
    for _ in 0..3 {
        send(&mut c, touch(0, -4, 10, 10)).await;
        send(&mut c, touch(1, -4, 10, 10)).await;
    }
    let more = notices(&drain_for(&mut c, 800).await);
    assert!(more.is_empty(), "连续点击不应该反复提示：{more:?}");
    // 过了限速时间再点，会再提示一次
    tokio::time::sleep(Duration::from_millis(2300)).await;
    send(&mut c, touch(0, -4, 10, 10)).await;
    let got = recv_all_until(&mut c, "过了限速时间后的提示", |msgs| msgs.iter().any(|m| is_type(m, "notice"))).await;
    assert!(PENDING_NOTICE.contains(&notices(&got)[0].as_str()), "{:?}", notices(&got));
    send(&mut c, touch(1, -4, 10, 10)).await;
    // 控制通道开始监听后，转发建立，触摸就能发到设备
    unsafe {
        std::env::set_var("FAKE_HDC_INPUT_DELAY_MS", "0");
    }
    wait_for("控制通道就绪", || hdc_log(&log)[since..].iter().any(|l| l.contains("fport") && l.ends_with("tcp:8012"))).await;
    let before = touches.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(600)).await;
    send(&mut c, touch(0, -4, 10, 10)).await;
    send(&mut c, touch(1, -4, 10, 10)).await;
    wait_for("控制通道就绪后收到触摸", || touches.lock().unwrap().len() >= before + 2).await;
    drop(c);
    wait_no_session(port, "提示用例结束后").await;
    unsafe {
        std::env::remove_var("FAKE_HDC_INPUT_DELAY_MS");
    }

    // ---------------------------------------------------------------- 控制通道用抽象 socket 的扩展
    // 2.0 及以上版本的扩展在抽象 socket 上监听，而不是 8012 端口：哪一种开始监听，就把本机端口转发到哪一个
    let since = hdc_log(&log).len();
    unsafe {
        std::env::set_var("FAKE_HDC_INPUT_CHANNEL", "socket");
    }
    let mut d = connect(port, "vidD", "Dan").await;
    recv_all_until(&mut d, "d 的 meta + 关键帧", |msgs| msgs.iter().any(|m| is_type(m, "meta")) && has_key(msgs)).await;
    wait_for("控制通道就绪（抽象 socket）", || hdc_log(&log)[since..].iter().any(|l| l.contains("fport") && l.ends_with("localabstract:uitest_socket"))).await;
    assert!(!hdc_log(&log)[since..].iter().any(|l| l.contains("fport") && l.ends_with("tcp:8012")), "扩展在抽象 socket 上监听时，不应该再转发 8012 端口：{:?}", hdc_log(&log)[since..].iter().filter(|l| l.contains("fport")).collect::<Vec<_>>());
    // 触摸经这条转发到达设备
    let before = touches.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(600)).await;
    send(&mut d, touch(0, -5, 50, 60)).await;
    send(&mut d, touch(1, -5, 50, 60)).await;
    wait_for("控制通道收到触摸", || touches.lock().unwrap().len() >= before + 2).await;
    drop(d);
    wait_no_session(port, "抽象 socket 用例结束后").await;
    wait_for("撤销抽象 socket 的转发", || hdc_log(&log)[since..].iter().any(|l| l.contains("fport rm") && l.ends_with("localabstract:uitest_socket"))).await;
    unsafe {
        std::env::remove_var("FAKE_HDC_INPUT_CHANNEL");
    }

    // ---------------------------------------------------------------- 记录里的采集库出不了画面
    // 能加载的采集库不一定能出画面（有的版本在这台设备的系统上编码器起不来）。记录里存着这样一个库时，
    // 这一次会话要先试它，等不到画面就换下一个库；而且只有真正收到画面之后，才把能出画面的库写进记录
    const SILENT: &str = "libscreen_casting_6.5-20260313.z.so";
    let record = dir.join("hosscrcpy").join("devices.json");
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, json!({ KEY: SILENT }).to_string()).unwrap();
    let recorded = || std::fs::read_to_string(&record).unwrap_or_default();
    unsafe {
        std::env::set_var("FAKE_HDC_LOADABLE", format!("{SILENT},{LOADABLE}"));
        std::env::set_var("FAKE_HDC_NO_VIDEO", SILENT);
        // 换到能出画面的库之后，让第一帧晚 4 秒到，好检查这期间记录还没有被改写
        std::env::set_var("FAKE_HDC_VIDEO_DELAY_MS", "4000");
    }
    let since = hdc_log(&log).len();
    let mut e = connect(port, "vidE", "Erin").await;
    wait_for("先用记录里的采集库", || hdc_log(&log)[since..].iter().any(|l| l.contains("--extension-name") && l.contains(SILENT))).await;
    // 记录里的库加载了，但 20 秒内等不到画面；这期间不该把它当成可用的库，也不该写记录
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(recorded(), json!({ KEY: SILENT }).to_string(), "记录不应该在收到画面之前被改写");
    wait_for_within("换到能出画面的采集库", Duration::from_secs(30), || hdc_log(&log)[since..].iter().any(|l| l.contains("--extension-name") && l.contains(LOADABLE))).await;
    // 第一帧要再等 4 秒才到：收到之前记录仍然不变
    for _ in 0..8 {
        assert_eq!(recorded(), json!({ KEY: SILENT }).to_string(), "收到画面之前不应该把采集库记为可用");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let got = recv_all_within(&mut e, "换库之后的画面", Duration::from_secs(20), |msgs| msgs.iter().any(|m| is_type(m, "meta")) && has_key(msgs)).await;
    assert!(!got.iter().any(|m| is_type(m, "error")), "换到能出画面的库之后不该报错：{got:?}");
    let starts: Vec<String> = hdc_log(&log)[since..].iter().filter(|l| l.contains("--extension-name")).cloned().collect();
    assert!(starts[0].contains(SILENT) && starts[starts.len() - 1].contains(LOADABLE), "应该先用记录里的库，再换到能出画面的库：{starts:?}");
    assert_eq!(starts.iter().filter(|l| l.contains(SILENT)).count(), 1, "出不了画面的库不应该再试第二次：{starts:?}");
    assert_eq!(recorded(), json!({ KEY: LOADABLE }).to_string(), "记录应该改成能出画面的库");
    drop(e);
    wait_no_session(port, "换库用例结束后").await;
    unsafe {
        std::env::set_var("FAKE_HDC_LOADABLE", LOADABLE);
        std::env::remove_var("FAKE_HDC_NO_VIDEO");
        std::env::remove_var("FAKE_HDC_VIDEO_DELAY_MS");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
