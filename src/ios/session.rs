//! 每台 iPhone 一个共享投屏会话（对齐 Android 的 `Mirror` 语义）。
//!
//! - 第一个观看者到来时拉起边车会话并连上 `/stream.bin`，之后的观看者加入同一个会话；
//! - 画面从 `[len u32][type u8][payload]` 重封装成 DroidBridge 的
//!   `[flags u8][pts u64 BE][payload]`，前端与 Android 用同一套解析形状；
//! - 每个观看者一条有界队列，慢的只丢非关键帧（由对端 `ScreenStreamServer` 负责按订阅者
//!   补发 IDR，这里再补一层保护，避免 Rust 进程被慢客户端拖住）；
//! - 同一时间只有一个人能操作：复用 `mirror::Arbiter`（纯逻辑，无 Android 状态）；
//! - 最后一个观看者离开时停掉后端会话。
//!
//! 输入走同一条 WebSocket 的文本帧（而不是每条事件一次 HTTP）：HTTP 并发会乱序，
//! Pane 当年不得不自己排队，WS 天然有序。

use crate::ios::backend::{IosError, LogEvent, Transport};
use crate::ios::client::{self, Stream};
use crate::mirror::Arbiter;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// 每个观看者的发送队列
const QUEUE: usize = 64;
/// 请关键帧的最小间隔
const PLI_INTERVAL: Duration = Duration::from_secs(1);
/// 单帧上限（防止协议错位时吃内存）
const MAX_FRAME: usize = 32 << 20;

fn text(v: Value) -> Message {
    Message::Text(v.to_string().into())
}

/// 观看者
struct Viewer {
    /// 连接编号（同一观看者重连时 id 不变、编号不同）
    conn: u64,
    id: String,
    name: String,
    tx: mpsc::Sender<Message>,
    /// 队列满：只发关键帧直到追上
    lagging: bool,
    done: Arc<tokio::sync::Notify>,
}

/// 会话共享状态（锁内只做同步操作）
struct St {
    generation: u64,
    running: bool,
    /// 边车给的会话 id
    backend_session: Option<String>,
    port: u16,
    viewers: Vec<Viewer>,
    /// `{"codec":..,"description":..}`：第一条二进制帧之前必须下发
    codec: Option<Value>,
    /// `{"type":"meta",...}`
    meta: Value,
    arb: Arbiter,
    /// 控制者最后一次触点位置（被接管时补一条 release，避免手指“粘”在屏幕上）
    last_touch: Option<(u16, u16)>,
    /// 输入命令通道（按序写向边车）
    ctl: Option<mpsc::UnboundedSender<(String, Vec<u8>)>>,
    /// 拖动时的最新位置：只保留这一个。写任务按需取走，保证「永远最多一条移动在途」，
    /// 否则快速滑动会在队列里堆几十条过时的点，松手之后才追上，iOS 那边就成了没位移的点击。
    move_slot: Arc<Mutex<Option<(u16, u16)>>>,
    /// 是否已经排了一个「取最新位置」的写任务
    move_queued: Arc<std::sync::atomic::AtomicBool>,
    last_pli: Option<Instant>,
}

/// 会话任务
struct Task {
    pump: tokio::task::JoinHandle<()>,
    writer: tokio::task::JoinHandle<()>,
    /// 每秒检查一次：控制者停手 3 秒后释放（与 Android 一致）
    idle: tokio::task::JoinHandle<()>,
    stop: oneshot::Sender<()>,
}

pub struct Session {
    pub udid: String,
    /// 创建/加入/离开/重启的串行化
    life: tokio::sync::Mutex<()>,
    st: Mutex<St>,
    task: Mutex<Option<Task>>,
}

/// 本机所有 iOS 会话（udid → Session）
#[derive(Default)]
pub struct Sessions {
    map: Mutex<HashMap<String, Arc<Session>>>,
}

impl Sessions {
    fn get_or_create(&self, udid: &str) -> Arc<Session> {
        let mut map = self.map.lock().unwrap();
        map.entry(udid.to_string()).or_insert_with(|| Arc::new(Session::new(udid))).clone()
    }

    fn is_current(&self, udid: &str, s: &Arc<Session>) -> bool {
        self.map.lock().unwrap().get(udid).is_some_and(|cur| Arc::ptr_eq(cur, s))
    }

    fn remove(&self, udid: &str, s: &Arc<Session>) {
        let mut map = self.map.lock().unwrap();
        if map.get(udid).is_some_and(|cur| Arc::ptr_eq(cur, s)) {
            map.remove(udid);
        }
    }

    /// 这台设备是否已经有会话（侧栏显示“投屏中”）
    pub fn is_busy(&self, udid: &str) -> bool {
        self.map.lock().unwrap().contains_key(udid)
    }

    /// 概况（`/api/ios/status`）
    pub fn list(&self) -> Vec<Value> {
        self.map
            .lock()
            .unwrap()
            .values()
            .map(|s| {
                let st = s.st.lock().unwrap();
                json!({
                    "serial": s.udid,
                    "port": st.port,
                    "running": st.running,
                    "viewers": st.viewers.iter().map(|v| v.name.clone()).collect::<Vec<_>>(),
                    "controller": st.arb.controller(),
                })
            })
            .collect()
    }

    /// 取一个已有会话
    pub fn get(&self, udid: &str) -> Option<Arc<Session>> {
        self.map.lock().unwrap().get(udid).cloned()
    }

    /// 确保这台设备有在跑的会话（右键“连接”、MCP/AI 工具用）。返回串流端口。
    pub async fn ensure(&self, udid: &str, transport: Transport) -> Result<u16, IosError> {
        let s = self.get_or_create(udid);
        let _life = s.life.lock().await;
        if !self.is_current(udid, &s) {
            return Err(IosError::new("gone", tr!("会话正在切换，请重试", "The session is switching, please retry")));
        }
        // 会话里如果一个人都没有，把画质请求也顺便记下来
        let running = s.st.lock().unwrap().running;
        if !running {
            s.start_session(transport).await?;
        }
        Ok(s.st.lock().unwrap().port)
    }

    /// 主动断开（界面上的“断开投屏”）。返回是否真的停了一个。
    pub async fn stop(&self, udid: &str) -> bool {
        let Some(s) = self.get(udid) else { return false };
        let _life = s.life.lock().await;
        s.stop_locked().await;
        let viewers = {
            let mut st = s.st.lock().unwrap();
            std::mem::take(&mut st.viewers)
        };
        let msg = text(json!({"type":"error","msg":tr!("已断开 iPhone 投屏", "The iPhone session was closed")}));
        for v in &viewers {
            let _ = v.tx.try_send(msg.clone());
            v.done.notify_one();
        }
        self.remove(udid, &s);
        true
    }

    /// 往设备发一条原始指令（先确保会话在跑）。`path` 是 ScreenStreamServer 的接口。
    pub async fn send(&self, udid: &str, path: &str, body: Vec<u8>) -> Result<(), IosError> {
        self.ensure(udid, Transport::Auto).await?;
        let s = self
            .get(udid)
            .ok_or_else(|| IosError::new("not_found", tr!("没有这台 iPhone 的会话", "No session for this iPhone")))?;
        if s.inject(path, body) {
            Ok(())
        } else {
            Err(IosError::new("no_session", tr!("iPhone 串流尚未就绪", "The iPhone stream is not ready")))
        }
    }

    /// 服务端硬件按键（不经仲裁，属系统操作，与 Android 的 `inject_ctl` 同类）。
    pub async fn button(&self, udid: &str, name: &str, state: &str) -> Result<(), IosError> {
        self.ensure(udid, Transport::Auto).await?;
        let s = self
            .get(udid)
            .ok_or_else(|| IosError::new("not_found", tr!("没有这台 iPhone 的会话", "No session for this iPhone")))?;
        let body = json!({"name": name, "state": state}).to_string().into_bytes();
        if s.inject("/button", body) {
            Ok(())
        } else {
            Err(IosError::new("no_session", tr!("iPhone 串流尚未就绪", "The iPhone stream is not ready")))
        }
    }

    /// 服务端截图（PNG）
    pub async fn screenshot(&self, udid: &str) -> Result<Vec<u8>, IosError> {
        let s = self
            .get(udid)
            .ok_or_else(|| IosError::new("not_found", tr!("没有这台 iPhone 的会话", "No session for this iPhone")))?;
        let sid = s
            .st
            .lock()
            .unwrap()
            .backend_session
            .clone()
            .ok_or_else(|| IosError::new("no_session", tr!("iPhone 串流尚未就绪", "The iPhone stream is not ready")))?;
        let ios = crate::ios::get().ok_or_else(|| IosError::internal(crate::ios::unavailable_detail()))?;
        ios.backend.screenshot(&sid).await
    }

    /// 停掉所有会话（进程退出时用）
    pub async fn shutdown(&self) {
        let list: Vec<Arc<Session>> = self.map.lock().unwrap().values().cloned().collect();
        for s in list {
            let _guard = s.life.lock().await;
            s.stop_locked().await;
        }
        self.map.lock().unwrap().clear();
    }
}

/// 加入会话的观看者
#[derive(Debug, Clone)]
pub struct Guest {
    pub id: String,
    pub name: String,
}

/// 客户端发来的控制指令
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum Ctl {
    /// action: 0=按下 1=抬起 2=移动；坐标 0–65535
    Touch { action: u8, x: u16, y: u16 },
    /// 当前按下的 HID usage 集合
    Key {
        #[serde(default)]
        usages: Vec<u16>,
    },
    Button {
        name: String,
        #[serde(default)]
        state: Option<String>,
    },
    Rotate,
    ResetVideo,
    Restart,
}

enum SendResult {
    Sent { changed: bool },
    /// 不是控制者的移动/抬起：静默丢弃
    Dropped,
    Busy,
    NoSession,
}

impl Session {
    fn new(udid: &str) -> Self {
        Self {
            udid: udid.to_string(),
            life: tokio::sync::Mutex::new(()),
            st: Mutex::new(St {
                generation: 0,
                running: false,
                backend_session: None,
                port: 0,
                viewers: Vec::new(),
                codec: None,
                meta: json!({}),
                arb: Arbiter::default(),
                last_touch: None,
                ctl: None,
                move_slot: Arc::new(Mutex::new(None)),
                move_queued: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                last_pli: None,
            }),
            task: Mutex::new(None),
        }
    }

    fn broadcast(&self, m: &Message) {
        let st = self.st.lock().unwrap();
        for v in &st.viewers {
            let _ = v.tx.try_send(m.clone());
        }
    }

    fn status(&self, msg: impl Into<String>) {
        self.broadcast(&text(json!({"type":"status","msg":msg.into()})));
    }

    fn controller_name(st: &St) -> Value {
        match st.arb.controller() {
            None => Value::Null,
            Some(id) => st.viewers.iter().find(|v| v.id == id).map_or(Value::Null, |v| json!(v.name)),
        }
    }

    fn viewers_msg(st: &St, you: &str) -> Value {
        json!({
            "type": "viewers",
            "you": you,
            "list": st.viewers.iter().map(|v| json!({"id": v.id, "name": v.name})).collect::<Vec<_>>(),
            "controller": st.arb.controller(),
            "controller_name": Self::controller_name(st),
        })
    }

    fn broadcast_viewers(&self) {
        let st = self.st.lock().unwrap();
        for v in &st.viewers {
            let _ = v.tx.try_send(text(Self::viewers_msg(&st, &v.id)));
        }
    }

    /// 把设备帧发给所有观看者；跟不上的人只收关键帧，并请设备补一个 IDR。
    fn publish(&self, payload: Vec<u8>, ty: u8, pts: u64) {
        let key = ty != 1;
        let mut buf = Vec::with_capacity(9 + payload.len());
        // bit1 = 关键帧（与 Android 的信封一致）
        buf.push(if key { 0b0000_0010 } else { 0 });
        buf.extend_from_slice(&pts.to_be_bytes());
        buf.extend_from_slice(&payload);
        let msg = Message::Binary(Bytes::from(buf));

        let mut need_key = false;
        {
            let mut st = self.st.lock().unwrap();
            for v in st.viewers.iter_mut() {
                if v.lagging && !key {
                    need_key = true;
                    continue;
                }
                match v.tx.try_send(msg.clone()) {
                    Ok(()) => v.lagging = false,
                    Err(_) => {
                        v.lagging = true;
                        need_key = true;
                    }
                }
            }
        }
        if need_key {
            self.request_key();
        }
    }

    /// 请设备发关键帧（限速 1 秒一次）
    fn request_key(&self) {
        let now = Instant::now();
        let mut st = self.st.lock().unwrap();
        if st.last_pli.is_some_and(|t| now.duration_since(t) < PLI_INTERVAL) {
            return;
        }
        if let Some(tx) = st.ctl.as_ref() {
            let _ = tx.send(("/pli".to_string(), Vec::new()));
            st.last_pli = Some(now);
        }
    }

    /// 需要控制权的指令：仲裁通过才写进边车。
    fn send_control(&self, vid: &str, ctl: &Ctl) -> SendResult {
        let (path, body) = match encode_ctl(ctl) {
            Some(p) => p,
            None => return SendResult::Dropped,
        };
        let delta = match ctl {
            Ctl::Touch { action, .. } => match action {
                0 => 1,
                1 => -1,
                _ => 0,
            },
            _ => 0,
        };
        let now = Instant::now();
        let mut st = self.st.lock().unwrap();
        let Some(tx) = st.ctl.clone() else { return SendResult::NoSession };
        let before = st.arb.controller().map(str::to_string);
        // 只有“按下”能取得控制权；别人的移动/抬起（按下时就被拒了）直接丢
        if before.as_deref() != Some(vid) && matches!(ctl, Ctl::Touch { action, .. } if *action != 0) {
            return SendResult::Dropped;
        }
        if !st.arb.acquire(vid, now) {
            return SendResult::Busy;
        }
        let changed = before.as_deref() != Some(vid);
        if changed {
            // 接管：把前一个人按着的手指抬起来
            if let Some((x, y)) = st.last_touch.take() {
                if let Some(prev) = before.as_deref() {
                    let _ = prev;
                    let _ = tx.send(("/touch".to_string(), touch_body("release", x, y)));
                }
            }
        }
        st.arb.count(delta);
        if let Ctl::Touch { action, x, y, .. } = ctl {
            match action {
                0 | 2 => st.last_touch = Some((*x, *y)),
                _ => st.last_touch = None,
            }
        }
        // 移动：只更新"最新位置"，并且保证队列里最多一条这样的刷新请求
        if matches!(ctl, Ctl::Touch { action: 2, .. }) {
            *st.move_slot.lock().unwrap() = st.last_touch;
            if !st.move_queued.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let _ = tx.send((String::from("/touch"), Vec::new()));
            }
            return SendResult::Sent { changed };
        }
        // 抬起：先把最新位置补发出去，再发 release，保证终点到位
        if matches!(ctl, Ctl::Touch { action: 1, .. }) {
            if let Some((mx, my)) = st.move_slot.lock().unwrap().take() {
                let _ = tx.send((String::from("/touch"), touch_body("contact", mx, my)));
            }
        }
        let _ = tx.send((path, body));
        SendResult::Sent { changed }
    }

    /// 不经过仲裁，直接把一条指令塞进输入通道（系统级操作：按键、旋转、重启）
    fn inject(&self, path: &str, body: Vec<u8>) -> bool {
        let st = self.st.lock().unwrap();
        st.ctl.as_ref().is_some_and(|tx| tx.send((path.to_string(), body)).is_ok())
    }

    /// 把前端文本帧翻译成设备指令；返回是否处理成功（用于 busy 提示）。
    fn handle_text(&self, vid: &str, s: &str) -> Result<(), Value> {
        let ctl: Ctl = match serde_json::from_str(s) {
            Ok(c) => c,
            Err(e) => {
                return Err(json!({"type":"log","msg":tr!("无效的控制指令：{e}", "Invalid control message: {e}", e = e)}))
            }
        };
        // reset_video / restart 不需要控制权
        if matches!(ctl, Ctl::ResetVideo) {
            self.request_key();
            return Ok(());
        }
        if matches!(ctl, Ctl::Restart) {
            let st = self.st.lock().unwrap();
            if let Some(tx) = st.ctl.as_ref() {
                let _ = tx.send(("/restart".to_string(), Vec::new()));
            }
            return Ok(());
        }
        match self.send_control(vid, &ctl) {
            SendResult::Sent { changed } => {
                if changed {
                    self.broadcast_viewers();
                }
                Ok(())
            }
            SendResult::Busy => {
                let by = {
                    let st = self.st.lock().unwrap();
                    Self::controller_name(&st)
                };
                Err(json!({"type":"busy","by":by}))
            }
            SendResult::Dropped => Ok(()),
            SendResult::NoSession => Err(json!({"type":"log","msg":tr!("串流尚未就绪，请稍候", "The stream is not ready yet")})),
        }
    }

    /// 加入会话；必要时拉起后端会话（自己拿 life 锁）。
    async fn join(
        self: &Arc<Self>,
        sessions: &Arc<Sessions>,
        guest: &Guest,
        conn: u64,
        transport: Transport,
        tx: mpsc::Sender<Message>,
        done: Arc<tokio::sync::Notify>,
    ) -> Result<(), IosError> {
        let _life = self.life.lock().await;
        if !sessions.is_current(&self.udid, self) {
            return Err(IosError::new("gone", "会话已被替换"));
        }
        let was_running = {
            let mut st = self.st.lock().unwrap();
            // 同一观看者重连：替换旧连接
            if let Some(pos) = st.viewers.iter().position(|v| v.id == guest.id) {
                let old = st.viewers.remove(pos);
                old.done.notify_one();
            }
            st.viewers.push(Viewer {
                conn,
                id: guest.id.clone(),
                name: guest.name.clone(),
                tx,
                lagging: false,
                done,
            });
            st.running
        };
        if !was_running {
            self.start_session(transport).await?;
        }
        // 补发 codec / meta / 观看者列表
        let (codec, meta) = {
            let st = self.st.lock().unwrap();
            (st.codec.clone(), st.meta.clone())
        };
        {
            let st = self.st.lock().unwrap();
            if let Some(v) = st.viewers.iter().find(|v| v.id == guest.id) {
                if let Some(c) = codec {
                    let _ = v.tx.try_send(text(c));
                }
                if meta.get("device_name").is_some() {
                    let _ = v.tx.try_send(text(meta));
                }
                let _ = v.tx.try_send(text(Self::viewers_msg(&st, &guest.id)));
            }
        }
        self.broadcast_viewers();
        Ok(())
    }

    /// 拉起后端会话 + 取 codec + 起收发任务。调用者需持有 life 锁。
    async fn start_session(self: &Arc<Self>, transport: Transport) -> Result<(), IosError> {
        let ios = crate::ios::get().ok_or_else(|| IosError::internal(crate::ios::unavailable_detail()))?;
        {
            let mut st = self.st.lock().unwrap();
            st.generation += 1;
            st.running = true;
            st.codec = None;
            st.meta = json!({});
            st.arb = Arbiter::default();
            st.last_touch = None;
            st.last_pli = None;
            *st.move_slot.lock().unwrap() = None;
            st.move_queued.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        let generation = self.st.lock().unwrap().generation;
        self.status(tr!("正在连接 iPhone…", "Connecting to the iPhone…"));

        let started = ios.backend.start(&self.udid, transport).await.map_err(|e| {
            // 启动失败：把 running 收回去，否则下一次 join 会以为已在运行
            let mut st = self.st.lock().unwrap();
            st.running = false;
            st.generation += 1;
            e
        })?;

        // 等 /codec 就绪（DDI 挂载、设备端串流启动都可能要几秒）
        let mut codec = None;
        for _ in 0..100 {
            match client::request(started.port, "GET", "/codec", &[], Duration::from_secs(8)).await {
                Ok(r) if r.status == 200 => {
                    if let Ok(v) = serde_json::from_slice::<Value>(&r.body) {
                        let disp = v.get("display");
                        let rot = disp
                            .and_then(|d| d.get("rotation"))
                            .or_else(|| v.get("rotation"))
                            .and_then(Value::as_i64)
                            .map(|n| n.rem_euclid(360))
                            .unwrap_or(0);
                        let dw = disp.and_then(|d| d.get("width")).and_then(Value::as_u64).unwrap_or(0);
                        let dh = disp.and_then(|d| d.get("height")).and_then(Value::as_u64).unwrap_or(0);
                        codec = Some(json!({
                            "type": "codec",
                            "codec": v.get("codec").cloned().unwrap_or(Value::Null),
                            "description": v.get("description").cloned().unwrap_or(Value::Null),
                            "rotation": rot,
                            "display_w": dw,
                            "display_h": dh,
                        }));
                        break;
                    }
                }
                Ok(_) => {}
                Err(e) => tracing::debug!("ios: /codec not ready: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let Some(codec) = codec else {
            self.stop_locked().await;
            return Err(IosError::new(
                "codec",
                tr!("iPhone 没有给出视频参数，请重插数据线后重试", "The iPhone did not provide video parameters; reconnect the cable and retry"),
            ));
        };

        // 设备名（侧栏/标题栏用；查不到也不影响投屏）
        let mut meta = json!({"type":"meta","serial":self.udid,"transport":started.transport});
        if let Ok(list) = ios.backend.list().await {
            if let Some(d) = list.iter().find(|d| d.udid == self.udid) {
                meta["device_name"] = json!(d.display_name());
                meta["model"] = json!(d.model);
                meta["ios_version"] = json!(d.ios_version);
            }
        }

        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel::<(String, Vec<u8>)>();
        // 注意：必须在一个锁里取完两个字段。分开写会在同一语句里二次 lock 同一个
        // 不可重入的 std::sync::Mutex —— 前面那个 guard 要到语句结束才释放，就会永久卡死。
        let (move_slot, move_queued) = {
            let st = self.st.lock().unwrap();
            (st.move_slot.clone(), st.move_queued.clone())
        };
        let (stop_tx, stop_rx) = oneshot::channel();
        {
            let mut st = self.st.lock().unwrap();
            st.port = started.port;
            st.backend_session = Some(started.session.clone());
            st.codec = Some(codec.clone());
            st.meta = meta.clone();
            st.ctl = Some(ctl_tx);
        }
        // 先把 codec/meta 广播给已经在等的人
        self.broadcast(&text(codec));
        self.broadcast(&text(meta));

        let pump = tokio::spawn(pump_task(self.clone(), started.port, stop_rx));
        let writer = tokio::spawn(ctl_writer(started.port, ctl_rx, move_slot, move_queued));
        let idle = tokio::spawn(idle_ticker(self.clone()));
        *self.task.lock().unwrap() = Some(Task { pump, writer, idle, stop: stop_tx });
        self.st.lock().unwrap().generation = generation;
        Ok(())
    }

    /// 停止后端会话。调用者需持有 life 锁。
    async fn stop_locked(&self) {
        let task = self.task.lock().unwrap().take();
        let backend_session = {
            let st = self.st.lock().unwrap();
            st.backend_session.clone()
        };
        if let Some(t) = task {
            let _ = t.stop.send(());
            t.pump.abort();
            t.writer.abort();
            t.idle.abort();
        }
        {
            let mut st = self.st.lock().unwrap();
            st.running = false;
            st.ctl = None;
            st.codec = None;
            st.generation += 1;
            st.arb = Arbiter::default();
            *st.move_slot.lock().unwrap() = None;
            st.move_queued.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some(sid) = backend_session {
            if let Some(ios) = crate::ios::get() {
                if let Err(e) = ios.backend.stop(&sid).await {
                    tracing::debug!("ios: stop session {sid}: {e}");
                }
            }
        }
    }

    /// 观看者离开；最后一人离开时停掉一切。自己拿 life 锁。
    async fn leave(self: &Arc<Self>, sessions: &Arc<Sessions>, vid: &str, conn: u64) {
        let _life = self.life.lock().await;
        let (removed, last) = {
            let mut st = self.st.lock().unwrap();
            let removed = match st.viewers.iter().position(|v| v.conn == conn) {
                Some(pos) => {
                    let v = st.viewers.remove(pos);
                    v.done.notify_one();
                    true
                }
                None => false,
            };
            if removed && st.arb.controller() == Some(vid) && !st.viewers.iter().any(|v| v.id == vid) {
                // 控制者走了：把手指抬起来，别让屏幕一直按着
                if let Some((x, y)) = st.last_touch.take() {
                    if let Some(tx) = st.ctl.as_ref() {
                        let _ = tx.send(("/touch".to_string(), touch_body("release", x, y)));
                    }
                }
                st.arb.release();
            }
            (removed, st.viewers.is_empty())
        };
        if !removed {
            return;
        }
        if last {
            self.stop_locked().await;
            let mut st = self.st.lock().unwrap();
            st.viewers.clear();
            drop(st);
            sessions.remove(&self.udid, self);
        } else {
            self.broadcast_viewers();
        }
    }

    /// 帧泵意外结束时：通知所有观看者并收尾
    fn on_pump_end(self: &Arc<Self>, generation: u64) {
        let viewers = {
            let mut st = self.st.lock().unwrap();
            if st.generation != generation || !st.running {
                return;
            }
            st.running = false;
            st.ctl = None;
            st.generation += 1;
            std::mem::take(&mut st.viewers)
        };
        let err = text(json!({"type":"error","msg":tr!("iPhone 的画面流已中断", "The iPhone video stream stopped"),"code":"ended"}));
        for v in &viewers {
            let _ = v.tx.try_send(err.clone());
            v.done.notify_one();
        }
    }
}

/// `/touch` 的请求体
fn touch_body(kind: &str, x: u16, y: u16) -> Vec<u8> {
    json!({"type": kind, "x": x, "y": y}).to_string().into_bytes()
}

/// 把控制指令编码成 `(HTTP 路径, JSON 体)`；`None` 表示这条不该发。
fn encode_ctl(ctl: &Ctl) -> Option<(String, Vec<u8>)> {
    Some(match ctl {
        Ctl::Touch { action, x, y } => {
            let kind = match action {
                0 | 2 => "contact",
                1 => "release",
                _ => return None,
            };
            ("/touch".to_string(), touch_body(kind, *x, *y))
        }
        Ctl::Key { usages } => (
            "/key".to_string(),
            json!({"usages": usages}).to_string().into_bytes(),
        ),
        Ctl::Button { name, state } => (
            "/button".to_string(),
            json!({"name": name, "state": state.clone().unwrap_or_else(|| "press".into())})
                .to_string()
                .into_bytes(),
        ),
        Ctl::Rotate => ("/rotate".to_string(), Vec::new()),
        Ctl::ResetVideo => ("/pli".to_string(), Vec::new()),
        Ctl::Restart => ("/restart".to_string(), Vec::new()),
    })
}

/// 顺序写输入：一条一条 await，保证拖动的点按顺序到达。
///
/// 空 body 的 `/touch` 是「取最新位置」的哨兵：拖动时前端会产生大量中间点，
/// 这里只把**当前最新的那个**发出去，队列永远不会积压过时的位置。
async fn ctl_writer(
    port: u16,
    mut rx: mpsc::UnboundedReceiver<(String, Vec<u8>)>,
    slot: Arc<Mutex<Option<(u16, u16)>>>,
    queued: Arc<std::sync::atomic::AtomicBool>,
) {
    while let Some((path, body)) = rx.recv().await {
        let body = if path == "/touch" && body.is_empty() {
            // 先放开标志：允许前端在本次发送期间再排一条刷新
            queued.store(false, std::sync::atomic::Ordering::SeqCst);
            match slot.lock().unwrap().take() {
                Some((x, y)) => touch_body("contact", x, y),
                None => continue,
            }
        } else {
            body
        };
        if let Err(e) = client::post_json(port, &path, &body).await {
            tracing::debug!("ios ctl {path}: {e}");
        }
    }
}

/// 从累积缓冲里取出一个完整帧：`[len u32 BE][type u8][payload]`（`len` 含 type 字节）。
/// 不足一帧返回 `Ok(None)`；长度非法返回 `Err`（协议错位，调用方应断开重连）。
pub fn take_frame(acc: &mut Vec<u8>) -> Result<Option<(u8, Vec<u8>)>, String> {
    if acc.len() < 5 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([acc[0], acc[1], acc[2], acc[3]]) as usize;
    if len < 1 || len > MAX_FRAME {
        return Err(format!("bogus frame length {len}"));
    }
    if acc.len() < 4 + len {
        return Ok(None);
    }
    let ty = acc[4];
    let payload = acc[5..4 + len].to_vec();
    acc.drain(..4 + len);
    Ok(Some((ty, payload)))
}

/// 每秒检查一次：控制者停手 3 秒后释放，让界面上的“XX 正在操作”及时消失。
async fn idle_ticker(session: Arc<Session>) {
    let mut iv = tokio::time::interval(Duration::from_secs(1));
    loop {
        iv.tick().await;
        let changed = {
            let mut st = session.st.lock().unwrap();
            st.arb.release_idle(Instant::now()).is_some()
        };
        if changed {
            session.broadcast_viewers();
        }
    }
}

/// 连上 `/stream.bin` 并不断把帧重封装后分发。
async fn pump_task(session: Arc<Session>, port: u16, mut stop: oneshot::Receiver<()>) {
    let generation = session.st.lock().unwrap().generation;
    let mut stream = match open_stream(port, &mut stop).await {
        Some(s) => s,
        None => return,
    };
    let mut acc: Vec<u8> = Vec::with_capacity(128 * 1024);
    let mut pts: u64 = 0;
    loop {
        let chunk = tokio::select! {
            _ = &mut stop => break,
            c = stream.next_chunk() => c,
        };
        match chunk {
            Ok(Some(bytes)) => {
                acc.extend_from_slice(&bytes);
                loop {
                    match take_frame(&mut acc) {
                        Ok(Some((4, payload))) => {
                            if let Ok(v) = serde_json::from_slice::<Value>(&payload) {
                                if let Some(rot) = v.get("rotation").and_then(Value::as_i64) {
                                    let deg = rot.rem_euclid(360);
                                    {
                                        let mut st = session.st.lock().unwrap();
                                        if let Some(c) = st.codec.as_mut().and_then(Value::as_object_mut) {
                                            c.insert("rotation".to_string(), json!(deg));
                                        }
                                    }
                                    session.broadcast(&text(json!({"type": "rotation", "rotation": deg})));
                                }
                            }
                        }
                        Ok(Some((ty, payload))) => {
                            pts += 16_666;
                            session.publish(payload, ty, pts);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            tracing::warn!("ios: {e}, dropping stream");
                            session.on_pump_end(generation);
                            return;
                        }
                    }
                }
                // 缓冲别无限涨（正常不会到这一步）
                if acc.len() > MAX_FRAME {
                    acc.clear();
                }
            }
            Ok(None) => break,
            Err(e) => {
                tracing::debug!("ios: stream ended: {e}");
                break;
            }
        }
    }
    session.on_pump_end(generation);
}

/// 连 `/stream.bin`，对端还在启动（503）时重试。
async fn open_stream(port: u16, stop: &mut oneshot::Receiver<()>) -> Option<Stream> {
    for _ in 0..60 {
        match client::Stream::open(port).await {
            Ok((200, Some(s))) => return Some(s),
            Ok((code, _)) => tracing::debug!("ios: stream not ready (HTTP {code})"),
            Err(e) => tracing::debug!("ios: stream connect failed: {e}"),
        }
        tokio::select! {
            _ = &mut *stop => return None,
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
    }
    None
}

/// 设备日志（syslog）的 WebSocket：把一个观看者接到边车广播上。
///
/// 与 Android 的 `/ws/logcat` 对应：打开就开始收，关掉就退订；多个人同时开同一台设备
/// 时只会有一个 syslog 订阅（`log_start`/`log_stop` 内部按引用计数）。
pub async fn run_logs(serial: String, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let Some(ios) = crate::ios::get() else {
        let m = json!({"type":"end","msg":crate::ios::unavailable_detail()});
        let _ = sink.send(Message::Text(m.to_string().into())).await;
        return;
    };
    if let Err(e) = ios.backend.log_start(&serial).await {
        let m = json!({"type":"end","msg":e.msg});
        let _ = sink.send(Message::Text(m.to_string().into())).await;
        return;
    }
    let mut rx = ios.backend.logs();
    loop {
        tokio::select! {
            ev = rx.recv() => match ev {
                Ok(LogEvent::Lines { udid, lines, dropped }) if udid == serial => {
                    let m = json!({"type":"lines","l":lines,"d":dropped});
                    if sink.send(Message::Text(m.to_string().into())).await.is_err() { break; }
                }
                Ok(LogEvent::End { udid, msg }) if udid == serial => {
                    let m = json!({"type":"end","msg":msg});
                    let _ = sink.send(Message::Text(m.to_string().into())).await;
                    break;
                }
                Ok(LogEvent::App { udid, app }) if udid == serial => {
                    let mut m = app;
                    if let Some(o) = m.as_object_mut() {
                        o.insert("type".into(), json!("app"));
                    }
                    if sink.send(Message::Text(m.to_string().into())).await.is_err() { break; }
                }
                Ok(LogEvent::Apps { udid, apps }) if udid == serial => {
                    let m = json!({"type":"apps","l":apps});
                    if sink.send(Message::Text(m.to_string().into())).await.is_err() { break; }
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::debug!("ios logs: dropped {n} batches for a slow viewer");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            m = stream.next() => match m {
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(_)) => break,
                _ => {}
            },
        }
    }
    let _ = ios.backend.log_stop(&serial).await;
}
pub async fn run(sessions: Arc<Sessions>, udid: String, guest: Guest, transport: Transport, socket: WebSocket) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(QUEUE);

    // 写任务：每轮把排队的消息一次写完，只 flush 一次
    let writer = tokio::spawn(async move {
        'outer: while let Some(m) = out_rx.recv().await {
            if ws_tx.feed(m).await.is_err() {
                break;
            }
            while let Ok(m) = out_rx.try_recv() {
                if ws_tx.feed(m).await.is_err() {
                    break 'outer;
                }
            }
            if ws_tx.flush().await.is_err() {
                break;
            }
        }
        let _ = ws_tx.close().await;
    });

    static CONN: AtomicU64 = AtomicU64::new(1);
    let conn = CONN.fetch_add(1, Ordering::Relaxed);
    let done = Arc::new(tokio::sync::Notify::new());
    let session = sessions.get_or_create(&udid);

    if let Err(e) = session.join(&sessions, &guest, conn, transport, out_tx.clone(), done.clone()).await {
        let msg = if e.code == "gone" {
            tr!("会话正在切换，请重试", "The session is switching, please retry")
        } else {
            e.msg
        };
        // 带上机器码：前端据此判断是"等一会儿自动重连"还是"需要用户动手（解锁/信任）"
        let _ = out_tx.try_send(text(json!({"type":"error","msg":msg,"code":e.code})));
        drop(out_tx);
        let _ = writer.await;
        return;
    }

    let vid = guest.id.clone();
    loop {
        tokio::select! {
            r = ws_rx.next() => match r {
                Some(Ok(Message::Text(t))) => {
                    if let Err(msg) = session.handle_text(&vid, t.as_str()) {
                        let _ = out_tx.try_send(text(msg));
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(_)) => break,
                _ => {}
            },
            _ = done.notified() => break,
        }
    }
    session.leave(&sessions, &vid, conn).await;
    drop(out_tx);
    let _ = writer.await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_touch_and_key() {
        let (path, body) = encode_ctl(&Ctl::Touch { action: 0, x: 1, y: 2 }).unwrap();
        assert_eq!(path, "/touch");
        assert!(String::from_utf8(body).unwrap().contains("contact"));

        let (path, body) = encode_ctl(&Ctl::Touch { action: 1, x: 1, y: 2 }).unwrap();
        assert_eq!(path, "/touch");
        assert!(String::from_utf8(body).unwrap().contains("release"));

        let (path, body) = encode_ctl(&Ctl::Key { usages: vec![4, 5] }).unwrap();
        assert_eq!(path, "/key");
        assert!(String::from_utf8(body).unwrap().contains("[4,5]"));

        let (path, _) = encode_ctl(&Ctl::Button { name: "home".into(), state: None }).unwrap();
        assert_eq!(path, "/button");
        assert_eq!(encode_ctl(&Ctl::Touch { action: 9, x: 0, y: 0 }).map(|p| p.0), None);
    }

    #[test]
    fn parses_client_messages() {
        let c: Ctl = serde_json::from_str(r#"{"t":"touch","action":2,"x":100,"y":200}"#).unwrap();
        assert!(matches!(c, Ctl::Touch { action: 2, x: 100, y: 200 }));
        let c: Ctl = serde_json::from_str(r#"{"t":"key","usages":[4]}"#).unwrap();
        assert!(matches!(c, Ctl::Key { usages } if usages == vec![4]));
        let c: Ctl = serde_json::from_str(r#"{"t":"button","name":"lock"}"#).unwrap();
        assert!(matches!(c, Ctl::Button { .. }));
        let c: Ctl = serde_json::from_str(r#"{"t":"reset_video"}"#).unwrap();
        assert!(matches!(c, Ctl::ResetVideo));
        assert!(serde_json::from_str::<Ctl>(r#"{"t":"nope"}"#).is_err());
    }

    #[test]
    fn idle_release_matches_android_semantics() {
        let mut a = Arbiter::default();
        let t0 = Instant::now();
        assert!(a.acquire("a", t0));
        assert!(!a.acquire("b", t0 + Duration::from_secs(1)));
        assert_eq!(a.release_idle(t0 + Duration::from_secs(4)), Some("a".to_string()));
        assert!(a.acquire("b", t0 + Duration::from_secs(5)));
    }

    #[test]
    fn frames_are_split_correctly() {
        let mut acc: Vec<u8> = Vec::new();
        // 半帧：不够
        assert!(take_frame(&mut acc).unwrap().is_none());
        acc.extend_from_slice(&1u32.to_be_bytes());
        acc.push(0);
        // len=1 表示「只有 type，没有 payload」
        assert_eq!(take_frame(&mut acc).unwrap(), Some((0, Vec::new())));
        assert!(take_frame(&mut acc).unwrap().is_none());

        // 两个帧粘在同一个缓冲里
        let mut acc: Vec<u8> = Vec::new();
        acc.extend_from_slice(&4u32.to_be_bytes());
        acc.push(1);
        acc.extend_from_slice(b"abc");
        acc.extend_from_slice(&2u32.to_be_bytes());
        acc.push(2);
        acc.push(9);
        assert_eq!(take_frame(&mut acc).unwrap(), Some((1, b"abc".to_vec())));
        assert_eq!(take_frame(&mut acc).unwrap(), Some((2, vec![9])));
        assert!(take_frame(&mut acc).unwrap().is_none());
        assert!(acc.is_empty());
    }

    #[test]
    fn rejects_bogus_lengths() {
        let mut acc = 0u32.to_be_bytes().to_vec();
        acc.push(0);
        assert!(take_frame(&mut acc).is_err(), "len=0 必须是错误而不是等数据");

        let mut acc = ((MAX_FRAME + 1) as u32).to_be_bytes().to_vec();
        acc.push(0);
        assert!(take_frame(&mut acc).is_err(), "超大长度必须拒绝");
    }
}