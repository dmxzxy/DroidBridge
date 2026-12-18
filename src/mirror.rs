//! 多人共享投屏会话：同一台设备同一时间只有一个画面来源，所有观看者共享同一路画面。
//! 这一层与设备类型无关；安卓（scrcpy）和鸿蒙等设备各自实现 [`Source`]。
//!
//! - 第一个观看者到来时启动画面来源，之后的观看者加入同一个会话、不重启；
//! - 每个观看者有自己的有界发送队列，慢的观看者丢帧（只丢非关键帧），不影响别人；
//! - 同一时间只有一个人能操作（谁先动谁控制，停手 3 秒自动释放）；
//! - 最后一个观看者离开时停掉一切（结束画面来源、从 mirrors 中移除）。
//!
//! 发往浏览器的二进制消息格式：[flags u8][pts u64 BE][payload...]
//!   flags bit0 = 配置包（SPS/PPS），bit1 = 关键帧，bit2 = 声音
//! 文本消息为 JSON：{"type":"status"|"meta"|"session"|"viewers"|"busy"|"clipboard"|
//!                       "audio"|"error"|"agent"|"log", ...}

use crate::{adb, control, AppState};
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

/// AI 操作时的特殊控制者 id
const AI: &str = "ai";
/// 每个观看者的发送队列容量
const QUEUE: usize = 16;
// Saturated input must not accumulate stale moves behind a stalled device.
const CONTROL_QUEUE: usize = 128;
const RELEASE_RESERVE: usize = 16;
/// 闲置多久自动释放控制权
const IDLE_RELEASE: Duration = Duration::from_secs(3);
/// 安全上限：控制者长时间没动静时，即使还按着也允许别人接管
const SAFETY_RELEASE: Duration = Duration::from_secs(15);
/// reset_video 按会话限速
const RESET_INTERVAL: Duration = Duration::from_secs(1);
/// 丢帧后请求关键帧的起始间隔
const RESET_BACKOFF_MIN: Duration = Duration::from_secs(1);
/// 丢帧后请求关键帧的最大间隔
const RESET_BACKOFF_MAX: Duration = Duration::from_secs(16);
/// 恢复正常后稳定多久才把退避时间重置
const RESET_STABLE: Duration = Duration::from_secs(10);
/// busy 提示按观看者限速
const BUSY_INTERVAL: Duration = Duration::from_secs(1);
/// 画面全黑时查询设备显示状态的间隔
const DISPLAY_POLL: Duration = Duration::from_secs(2);
/// 观看者 id 最长长度（字符）
const VID_MAX: usize = 32;
/// 观看者名称最长长度（字符）
const WHO_MAX: usize = 40;

#[derive(Debug, Clone)]
pub struct StreamOpts {
    pub max_size: u32,
    pub bit_rate: u32,
    pub max_fps: u32,
    pub stay_awake: bool,
    /// 声音转发（Android 11+）
    pub audio: bool,
    /// opus 或 raw（浏览器不支持 Opus 解码时用 raw PCM）
    pub audio_codec: String,
    /// 同时在手机上播放（Android 13+）
    pub audio_dup: bool,
    /// 浏览器是否支持 HEVC WebCodecs 解码（false 时 iOS DisplayService 自动转码为 H.264）
    pub hevc: bool,
}

/// 加入共享会话的观看者（来自 `/ws/stream` 的查询参数）
#[derive(Debug, Clone)]
pub struct Guest {
    /// 观看者 id（前端生成，重连保持不变）
    pub id: String,
    /// 显示名称
    pub name: String,
    /// 按我的画质设置重启共享会话
    pub force: bool,
    /// 连接者身份（哪台电脑 / 哪个浏览器，用于“谁连着这台电脑”）
    pub ident: Option<crate::access::Ident>,
}

/// 共用层发给画面来源的指令
#[derive(Debug, Clone)]
pub(crate) enum Cmd {
    /// 浏览器或插件的控制指令，由画面来源转换成设备能执行的格式
    Ctl(control::Ctl),
    /// 请求一帧关键帧
    ResetVideo,
}

/// 画面来源一次会话用到的参数
pub(crate) struct SourceCtx {
    pub mirror: Arc<Mirror>,
    pub state: Arc<AppState>,
    pub opts: StreamOpts,
    /// 共用层发来的指令
    pub ctl: mpsc::Receiver<Cmd>,
    /// 停止会话
    pub stop: oneshot::Receiver<()>,
    /// 启动完成后告知共用层：成功，或失败原因
    pub ready: oneshot::Sender<Result<(), String>>,
}

/// 一类设备的画面来源：启动设备端的服务，把画面交给 [`Mirror`] 分发，执行发来的指令。
/// 返回时会话结束，返回 `Err` 表示异常断开。
pub(crate) trait Source: Send + Sync {
    /// 设备类型（`android`、`harmony`），写进发给浏览器的 meta
    fn kind(&self) -> &'static str;
    /// 这条指令能否发给这类设备；不能时返回给界面的原因
    fn validate(&self, ctl: &control::Ctl) -> Result<(), String>;
    /// 画面连续全黑时查询设备的显示状态（亮屏 / 锁屏 / 安全窗口）；默认不查询
    fn display_state<'a>(&'a self, _state: &'a Arc<AppState>, _serial: &'a str) -> Pin<Box<dyn Future<Output = adb::DisplayState> + Send + 'a>> {
        Box::pin(async { adb::DisplayState::Unknown })
    }
    /// 运行到会话结束
    fn run<'a>(&'a self, ctx: SourceCtx) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;
}

type Out = mpsc::Sender<Message>;

pub(crate) fn text(v: Value) -> Message {
    Message::Text(v.to_string().into())
}

/// 清洗观看者 id：只允许 `[A-Za-z0-9_-]`、最长 32；缺失或非法时随机生成
pub fn sanitize_vid(raw: Option<&str>) -> String {
    match raw {
        Some(v) if !v.is_empty() && v.len() <= VID_MAX && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') => v.to_string(),
        _ => random_vid(),
    }
}

/// 清洗观看者显示名称：去掉控制字符、截断到 40 个字符；为空时用 `?`
pub fn sanitize_who(raw: Option<&str>) -> String {
    let cleaned: String = raw.unwrap_or("").chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return "?".to_string();
    }
    cleaned.chars().take(WHO_MAX).collect()
}

/// 随机观看者 id（12 位小写字母与数字）
fn random_vid() -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let base = CHARS.len() as u64;
    let mut r = (u64::from(crate::util::random_scid()) << 32) | u64::from(crate::util::random_scid());
    let mut s = String::with_capacity(12);
    for _ in 0..12 {
        s.push(CHARS[(r % base) as usize] as char);
        r /= base;
    }
    s
}


/// 控制消息对“按下的触点 / 按键”数量的影响：按下 +1，抬起或取消 -1
fn down_delta(ctl: &control::Ctl) -> i32 {
    match ctl {
        control::Ctl::Touch { action, .. } => match action {
            0 => 1,
            1 | 3 => -1,
            _ => 0,
        },
        control::Ctl::Key { action, .. } | control::Ctl::Back { action } => match action {
            0 => 1,
            1 => -1,
            _ => 0,
        },
        _ => 0,
    }
}

// ---------------------------------------------------------------- 控制权仲裁

/// 控制权仲裁（纯逻辑，不碰 socket，方便单测）：谁先动谁控制，停手 3 秒自动释放。
#[derive(Debug, Default)]
pub struct Arbiter {
    controller: Option<String>,
    /// 最近一次真正的控制者（剪贴板兜底用，AI 不算）
    last: Option<String>,
    /// 控制者当前按下的触点 / 按键数量
    down: i32,
    last_input: Option<Instant>,
}

impl Arbiter {
    pub fn controller(&self) -> Option<&str> {
        self.controller.as_deref()
    }

    pub fn down(&self) -> i32 {
        self.down
    }

    /// 最近一次的控制者（可能已经离开会话）
    pub fn last(&self) -> Option<&str> {
        self.last.as_deref()
    }

    /// 控制权现在是否可以被别人拿走
    pub fn available(&self, now: Instant) -> bool {
        let Some(t) = self.last_input else { return true };
        let idle = now.saturating_duration_since(t);
        idle >= SAFETY_RELEASE || (idle >= IDLE_RELEASE && self.down <= 0)
    }

    /// 尝试取得控制权；返回 false 表示被别人占着（调用者应提示 busy）
    pub fn acquire(&mut self, vid: &str, now: Instant) -> bool {
        if self.controller.as_deref() == Some(vid) {
            // 自己继续操作：不清空 down 计数
            self.last_input = Some(now);
            return true;
        }
        if self.controller.is_some() && !self.available(now) {
            return false;
        }
        self.controller = Some(vid.to_string());
        self.last = Some(vid.to_string());
        self.down = 0;
        self.last_input = Some(now);
        true
    }

    /// 按 down 规则计数（只有已取得控制权的消息才计数）
    pub fn count(&mut self, delta: i32) {
        self.down = (self.down + delta).max(0);
    }

    /// 闲置释放（每秒检查一次）：控制者停手 ≥3 秒且没有按下的触点时释放
    pub fn release_idle(&mut self, now: Instant) -> Option<String> {
        let c = self.controller.clone()?;
        if self.down > 0 {
            return None;
        }
        if !self.last_input.is_none_or(|t| now.saturating_duration_since(t) >= IDLE_RELEASE) {
            return None;
        }
        self.controller = None;
        self.down = 0;
        Some(c)
    }

    /// 强制释放控制权
    pub fn release(&mut self) -> Option<String> {
        self.down = 0;
        self.controller.take()
    }

    /// 只有控制者是 vid 时才释放（观看者离开、AI 暂停）
    pub fn release_if(&mut self, vid: &str) -> Option<String> {
        if self.controller.as_deref() == Some(vid) { self.release() } else { None }
    }

    /// AI 正在操作：controller = "ai"
    pub fn set_ai(&mut self, now: Instant) {
        self.controller = Some(AI.to_string());
        self.down = 0;
        self.last_input = Some(now);
    }
}

// ---------------------------------------------------------------- 丢帧恢复

/// 观看者队列满后的丢帧状态：丢掉后续非关键帧，直到关键帧或配置包才恢复
#[derive(Debug, Clone, Copy)]
pub struct LagState {
    lagging: bool,
    /// 下一次允许为该观看者请求关键帧的时刻
    next_reset_at: Instant,
    /// 当前请求关键帧的间隔（每次请求后翻倍，恢复正常并稳定后回到 1 秒）
    backoff: Duration,
    /// 恢复正常后的开始时刻；稳定 RESET_STABLE 后把退避重置
    stable_since: Option<Instant>,
}

impl Default for LagState {
    fn default() -> Self {
        Self { lagging: false, next_reset_at: Instant::now(), backoff: RESET_BACKOFF_MIN, stable_since: None }
    }
}

impl LagState {
    pub fn lagging(&self) -> bool {
        self.lagging
    }

    /// 这个视频包是否应该尝试发送（丢帧期间只发关键帧 / 配置包）
    pub fn wants(&self, config: bool, key: bool) -> bool {
        !self.lagging || config || key
    }

    /// 发送成功：关键帧或配置包后恢复正常
    pub fn sent(&mut self, config: bool, key: bool, now: Instant) {
        if config || key {
            if self.lagging {
                self.stable_since = Some(now);
            }
            self.lagging = false;
        } else if let Some(t) = self.stable_since {
            // 稳定一段时间没有再丢帧：退避时间回到最小值
            if now.saturating_duration_since(t) >= RESET_STABLE {
                self.backoff = RESET_BACKOFF_MIN;
                self.next_reset_at = now;
                self.stable_since = None;
            }
        }
    }

    /// 掉帧后是否该为这个观看者请求关键帧：退避时间已过，且它的队列已经腾出空间
    pub fn wants_reset(&mut self, now: Instant, capacity: usize) -> bool {
        if !self.lagging || now < self.next_reset_at || capacity < QUEUE / 2 {
            return false;
        }
        self.next_reset_at = now + self.backoff;
        self.backoff = (self.backoff * 2).min(RESET_BACKOFF_MAX);
        true
    }

    /// 发送失败（队列满 / 已关闭）：进入丢帧状态
    pub fn failed(&mut self) {
        self.lagging = true;
        self.stable_since = None;
    }
}

// ---------------------------------------------------------------- 会话

/// 一个观看者的发送队列与状态
struct Viewer {
    /// 连接编号（同一观看者重连时 id 不变，但连接编号不同）
    conn: u64,
    id: String,
    name: String,
    /// 连接者身份
    ident: Option<crate::access::Ident>,
    /// 是否要声音
    audio: bool,
    /// 是否支持 HEVC 解码
    hevc: bool,
    tx: Out,
    /// 队列满时的丢帧恢复状态
    lag: LagState,
    /// busy 提示限速
    busy_sent: Option<Instant>,
    /// 会话结束（error、最后一个观看者离开）时通知该观看者的读取循环退出
    done: Arc<tokio::sync::Notify>,
}

/// 手机剪贴板缓存：会话启动时预读一次，平时由 clipboard_autosync 推送更新，
/// 避免每次中文输入法上屏前都要等一次 GetClipboard 往返（空剪贴板还会白等超时）
#[derive(Debug, Clone, Default)]
enum ClipCache {
    /// 尚未从设备读过
    #[default]
    Unknown,
    /// 已知设备剪贴板内容
    Known(String),
    /// 首次读取超时/读不到（剪贴板为空或系统限制）；之后若设备主动推来剪贴板会自动转为 Known
    Unavailable,
}

/// 会话共享状态（锁内只做同步操作）
struct MirrorState {
    /// 会话代数：过期会话的清理会被忽略
    generation: u64,
    /// 当前画质与声音参数（重启时换成新观看者的）
    opts: StreamOpts,
    running: bool,
    /// 控制通道（会话运行中）：共用层把指令交给画面来源
    ctl: Option<mpsc::Sender<Cmd>>,
    /// 当前会话的画面来源（会话运行中）
    source: Option<Arc<dyn Source>>,
    /// 观看者（按加入顺序）
    viewers: Vec<Viewer>,
    /// 缓存的最近一次 meta 文本
    meta: Option<Value>,
    /// 缓存的最近一次画面尺寸
    session: Option<(u32, u32)>,
    /// 缓存的最近一个视频配置包（SPS/PPS）
    config: Option<Bytes>,
    /// 缓存的声音状态（on / unsupported / error），补发给后来要声音的观看者
    audio_state: Option<Value>,
    /// 控制者当前按下的触点：id → 最后位置（离开 / 被接管时逐个取消）
    pointers: HashMap<i64, (i32, i32)>,
    /// reset_video 限速
    last_reset: Option<Instant>,
    /// 上次查询设备显示状态的时刻（画面全黑时才查）
    display_at: Option<Instant>,
    /// 上次查询到的设备显示状态
    display_last: Option<adb::DisplayState>,
    /// 控制权
    arb: Arbiter,
    /// 等待输入的文字：安卓上粘贴会覆盖手机剪贴板，所以先保存、输完再恢复
    typing: VecDeque<(Typer, String)>,
    /// 有任务正在处理 typing（事务进行中，直到恢复完成为止）
    typing_busy: bool,
    /// 本次事务保存下来的手机剪贴板；内层 None 表示读不到（照常输入并提示）；恢复后清空
    clip_saved: Option<Option<String>>,
    /// 读取超时后，到这个时刻为止设备发来的剪贴板都当作迟到的那条回复丢弃
    clip_mute_until: Instant,
    /// 等待设备回复剪贴板内容的等待者
    clip_waiter: Option<oneshot::Sender<String>>,
    /// 等待设备确认剪贴板已写入的序号和等待者
    ack_waiter: Option<(u64, oneshot::Sender<()>)>,
    /// 剪贴板写入序号（设备按它确认）
    clip_seq: u64,
    /// 读不到手机剪贴板的提示只发一次
    clip_notice_sent: bool,
    /// 手机剪贴板缓存（由会话启动预读 + clipboard_autosync 维护，打字粘贴时零前置延迟）
    clip_cache: ClipCache,
    /// 输入文字期间写进设备剪贴板的内容（文字本身和恢复的原内容）及写入时刻：设备把它们回传时不转发给观看者
    clip_written: Vec<(String, Instant)>,
}

impl MirrorState {
    /// 取消控制者所有按下的触点（返回要发给画面来源的取消指令），并清空记录
    fn cancel_pointers(&mut self) -> Vec<Cmd> {
        let Some((w, h)) = self.session else {
            self.pointers.clear();
            return Vec::new();
        };
        let (w, h) = (w.min(u32::from(u16::MAX)) as u16, h.min(u32::from(u16::MAX)) as u16);
        self.pointers
            .drain()
            .map(|(id, (x, y))| Cmd::Ctl(control::Ctl::Touch { action: 3, id, x, y, w, h, p: 1.0, buttons: 0 }))
            .collect()
    }

    /// 控制者 id（`ai` 表示 AI）
    fn controller_id(&self) -> Value {
        match self.arb.controller() {
            None => Value::Null,
            Some(id) => json!(id),
        }
    }

    /// 控制者显示名称
    fn controller_name(&self) -> Value {
        match self.arb.controller() {
            None => Value::Null,
            Some(AI) => json!("AI"),
            Some(id) => self.viewers.iter().find(|v| v.id == id).map_or(Value::Null, |v| json!(v.name)),
        }
    }

    /// `viewers` 文本消息：每个观看者看到的 `you` 是自己的 id
    fn viewers_msg(&self, you: &str) -> Value {
        let list: Vec<Value> = self.viewers.iter().map(|v| json!({"id": v.id, "name": v.name, "audio": v.audio})).collect();
        json!({
            "type": "viewers",
            "you": you,
            "list": list,
            "controller": self.controller_id(),
            "controller_name": self.controller_name(),
        })
    }
}

/// 一次正在运行的画面来源会话任务
struct SessionTask {
    handle: tokio::task::JoinHandle<()>,
    stop: Option<oneshot::Sender<()>>,
}

/// 每台设备收到过的控制指令数。手机上别的自动操作（例如鸿蒙设备安装 APK）开始时记下这个数，
/// 之后数字变了就说明有人在操作手机，自动操作要让开
static INPUTS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

fn note_input(serial: &str) {
    *INPUTS.lock().unwrap().get_or_insert_with(HashMap::new).entry(serial.to_string()).or_insert(0) += 1;
}

/// 这台设备到现在收到过多少条控制指令
pub(crate) fn inputs(serial: &str) -> u64 {
    INPUTS.lock().unwrap().as_ref().and_then(|inputs| inputs.get(serial)).copied().unwrap_or(0)
}

/// 一个设备的共享投屏会话：一个画面来源 + 多个观看者
pub struct Mirror {
    pub serial: String,
    /// 生命周期串行化：同一 serial 的创建 / 加入 / 离开 / 重启不会交叠
    life: tokio::sync::Mutex<()>,
    st: Mutex<MirrorState>,
    /// 当前运行中的会话任务
    task: Mutex<Option<SessionTask>>,
}

/// 本机所有共享会话（serial → Mirror）
#[derive(Default)]
pub struct Mirrors {
    pub(crate) ios: crate::ios::Hub,
    map: Mutex<HashMap<String, Arc<Mirror>>>,
}

impl Mirrors {
    /// 取该设备的会话；没有则创建一个（此时还没有启动画面来源）
    pub fn get_or_create(&self, serial: &str, opts: &StreamOpts) -> Arc<Mirror> {
        let mut map = self.map.lock().unwrap();
        map.entry(serial.to_string()).or_insert_with(|| Arc::new(Mirror::new(serial, opts.clone()))).clone()
    }

    pub fn get(&self, serial: &str) -> Option<Arc<Mirror>> {
        self.map.lock().unwrap().get(serial).cloned()
    }

    /// 这个实例是否仍是该设备的当前会话（可能已被清理，随后会有新会话）
    fn is_current(&self, serial: &str, m: &Arc<Mirror>) -> bool {
        self.map.lock().unwrap().get(serial).is_some_and(|cur| Arc::ptr_eq(cur, m))
    }

    /// 移除会话（只有仍是同一个实例时才移除）
    fn remove(&self, serial: &str, m: &Arc<Mirror>) {
        let mut map = self.map.lock().unwrap();
        let same = map.get(serial).is_some_and(|cur| Arc::ptr_eq(cur, m));
        if same {
            map.remove(serial);
        }
    }

    /// 所有会话（供 `/api/mirrors`）
    pub fn list(&self) -> Vec<Arc<Mirror>> {
        self.map.lock().unwrap().values().cloned().collect()
    }
}

/// `GET /api/mirrors` 的内容：本机所有共享会话的概况
pub fn mirrors_json(state: &AppState) -> Value {
    let list: Vec<Value> = state.mirrors.list().iter().map(|m| m.summary()).collect();
    json!({"list": list})
}

/// 加入会话的结果
enum JoinError {
    /// 会话正在关闭（已从 mirrors 移除）：用新会话重试
    Gone,
    /// 启动失败等：已经给所有观看者发过 error 并关闭了它们的 WebSocket
    Failed(String),
}

/// 需要控制权的消息的处理结果
enum SendResult {
    Sent { changed: bool },
    /// 不是控制者的触摸移动 / 抬起：静默丢弃（它的按下已经被拒绝过）
    Dropped,
    Busy,
    NoSession,
}

/// 输入文字的发起者：观看者（要走控制权仲裁）或插件（直接写入控制通道）
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Typer {
    Viewer(String),
    Plugin,
}

/// 设备端剪贴板：只发给当前控制者，没有则发给最近一次的控制者
fn send_clipboard(st: &mut MirrorState, s: String) {
    let target = st.arb.controller().filter(|c| *c != AI).or_else(|| st.arb.last()).map(str::to_string);
    let Some(id) = target else { return };
    if let Some(v) = st.viewers.iter().find(|v| v.id == id) {
        let _ = v.tx.try_send(text(json!({"type":"clipboard","text":s})));
    }
}

impl Mirror {
    fn new(serial: &str, opts: StreamOpts) -> Self {
        Self {
            serial: serial.to_string(),
            life: tokio::sync::Mutex::new(()),
            st: Mutex::new(MirrorState {
                generation: 0,
                opts,
                running: false,
                ctl: None,
                source: None,
                viewers: Vec::new(),
                meta: None,
                session: None,
                config: None,
                audio_state: None,
                pointers: HashMap::new(),
                last_reset: None,
                display_at: None,
                display_last: None,
                arb: Arbiter::default(),
                typing: VecDeque::new(),
                typing_busy: false,
                clip_saved: None,
                clip_mute_until: Instant::now(),
                clip_waiter: None,
                ack_waiter: None,
                clip_seq: 0,
                clip_notice_sent: false,
                clip_cache: ClipCache::Unknown,
                clip_written: Vec::new(),
            }),
            task: Mutex::new(None),
        }
    }

    /// 概况（`/api/mirrors`）
    /// 每个观看者：连接者身份、显示名称、是否正在操作（“谁连着这台电脑”）
    pub fn views(&self) -> Vec<Value> {
        let st = self.st.lock().unwrap();
        st.viewers
            .iter()
            .map(|v| {
                let (key, name, addr) = v.ident.as_ref().map(|i| (i.key.as_str(), i.name.as_str(), i.addr.as_str())).unwrap_or(("", "", ""));
                json!({"ident": key, "ident_name": name, "addr": addr, "who": v.name, "controlling": st.arb.controller() == Some(v.id.as_str())})
            })
            .collect()
    }

    pub fn summary(&self) -> Value {
        let st = self.st.lock().unwrap();
        let viewers: Vec<Value> = st.viewers.iter().map(|v| json!(v.name)).collect();
        json!({"serial": self.serial, "viewers": viewers, "controller": st.controller_name()})
    }

    /// 当前投屏视频帧尺寸 `(width, height)`；会话尚未出画时为 `None`
    pub fn session_size(&self) -> Option<(u32, u32)> {
        self.st.lock().unwrap().session
    }

    // Queue both halves atomically with respect to viewer input. Never retry a
    // partially executed gesture through adb. The agent event handles ownership.
    pub(crate) fn agent_tap(&self, x: i32, y: i32, screen: (u32, u32)) -> bool {
        let st = self.st.lock().unwrap();
        let (Some(tx), Some((w, h))) = (&st.ctl, st.session) else { return false };
        if !st.running || !st.pointers.is_empty() || st.source.as_ref().map(|s| s.kind()) != Some("android")
            || tx.capacity() <= RELEASE_RESERVE + 2 || w == 0 || h == 0 || (w > h) != (screen.0 > screen.1) {
            return false;
        }
        let Ok(permits) = tx.try_reserve_many(2) else { return false };
        for (action, permit) in (0..=1).zip(permits) {
            let touch = control::Ctl::Touch {
                action, id: -1, x, y, w: screen.0 as u16, h: screen.1 as u16,
                p: if action == 0 { 1.0 } else { 0.0 }, buttons: 0,
            };
            permit.send(Cmd::Ctl(touch.scale(w, h)));
        }
        note_input(&self.serial);
        true
    }

    /// 插件侧直接向已运行的画面来源注入指令（自动按当前视频尺寸缩放坐标，不抢占人工仲裁锁）
    pub fn inject_ctl(self: &Arc<Self>, ctl: &control::Ctl) -> bool {
        let (tx, session, source) = {
            let st = self.st.lock().unwrap();
            if !st.running {
                return false;
            }
            let Some(tx) = st.ctl.clone() else { return false };
            (tx, st.session, st.source.clone())
        };
        let scaled = match session {
            Some((tw, th)) if tw > 0 && th > 0 => ctl.scale(tw, th),
            _ => match ctl {
                control::Ctl::Touch { w, h, .. } | control::Ctl::Scroll { w, h, .. } if *w == 0 || *h == 0 => return false,
                _ => ctl.clone(),
            },
        };
        let Some(source) = source else { return false };
        if source.validate(&scaled).is_err() {
            return false;
        }
        drop(source);
        // 粘贴会覆盖手机剪贴板：和观看者一样走保存 / 恢复事务；
        // Ctl::Text（ASCII 按键）直接走 scrcpy 原生注入，不碰剪贴板，也支持密码框和锁屏
        if let control::Ctl::Clipboard { text, paste: true, .. } = &scaled {
            if self.via_clipboard(&scaled) {
                return self.queue_paste(Typer::Plugin, text.clone(), crate::i18n::is_en());
            }
        }
        if let control::Ctl::Clipboard { text, paste: false, .. } = &scaled {
            self.st.lock().unwrap().clip_cache = ClipCache::Known(text.clone());
        }
        if tx.capacity() <= RELEASE_RESERVE && matches!(scaled, control::Ctl::Touch { action: 0 | 2, .. } | control::Ctl::Key { action: 0, .. }) {
            return false;
        }
        tx.try_send(Cmd::Ctl(scaled)).is_ok()
    }

    /// 这条指令在这台设备上是否要经过剪贴板（安卓）；鸿蒙直接输入
    fn via_clipboard(&self, ctl: &control::Ctl) -> bool {
        let st = self.st.lock().unwrap();
        match st.source.as_ref() {
            Some(source) => source.validate(ctl).is_ok() && source.kind() == "android",
            // 会话没有运行时按安卓的规则
            None => true,
        }
    }

    /// 广播一条消息（队列满时丢弃）
    pub(crate) fn broadcast(&self, m: &Message) {
        let st = self.st.lock().unwrap();
        for v in &st.viewers {
            let _ = v.tx.try_send(m.clone());
        }
    }

    /// 广播状态文字（启动、重启等）
    pub(crate) fn broadcast_status(&self, msg: &str) {
        self.broadcast(&text(json!({"type":"status","msg":msg})));
    }

    /// 广播观看者列表与控制者
    fn broadcast_viewers(&self) {
        let st = self.st.lock().unwrap();
        for v in &st.viewers {
            let _ = v.tx.try_send(text(st.viewers_msg(&v.id)));
        }
    }

    /// 设备名与编码信息：缓存并广播
    pub(crate) fn publish_meta(&self, meta: Value) {
        let m = text(meta.clone());
        self.st.lock().unwrap().meta = Some(meta);
        self.broadcast(&m);
    }

    /// 会话使用的画面参数（界面显示“当前生效”用）
    fn opts_json(opts: &StreamOpts) -> Value {
        json!({"max_size": opts.max_size, "bit_rate": opts.bit_rate, "max_fps": opts.max_fps})
    }

    /// 画面尺寸（旋转等）：缓存并广播
    pub(crate) fn publish_session(&self, w: u32, h: u32) {
        let m = {
            let mut st = self.st.lock().unwrap();
            let m = text(json!({"type":"session","width":w,"height":h,"opts":Self::opts_json(&st.opts)}));
            st.session = Some((w, h));
            m
        };
        self.broadcast(&m);
    }

    /// 视频包分发给所有观看者；队列满的观看者只收关键帧 / 配置包
    pub(crate) fn publish_video(&self, pkt: Bytes, config: bool, key: bool) {
        let now = Instant::now();
        let mut st = self.st.lock().unwrap();
        if config {
            st.config = Some(pkt.clone());
        }
        let mut lagging = false;
        for v in st.viewers.iter_mut() {
            if !v.lag.wants(config, key) {
                // 丢帧中：队列腾出空间后按各自的退避时间请求关键帧，不影响其他观看者
                let capacity = v.tx.capacity();
                if v.lag.wants_reset(now, capacity) {
                    lagging = true;
                }
                continue;
            }
            match v.tx.try_send(Message::Binary(pkt.clone())) {
                Ok(()) => v.lag.sent(config, key, now),
                Err(_) => v.lag.failed(),
            }
        }
        // 有人跟不上：请设备尽快给出关键帧（限速，避免反复请求）
        if lagging && st.last_reset.is_none_or(|t| now.duration_since(t) >= RESET_INTERVAL) {
            let ctl = st.ctl.clone();
            if let Some(ctl) = ctl {
                let _ = ctl.try_send(Cmd::ResetVideo);
                st.last_reset = Some(now);
            }
        }
    }

    /// 声音包只发给要声音的观看者；队列满时直接丢弃
    pub(crate) fn publish_audio(&self, pkt: Bytes) {
        let st = self.st.lock().unwrap();
        for v in st.viewers.iter().filter(|v| v.audio) {
            let _ = v.tx.try_send(Message::Binary(pkt.clone()));
        }
    }

    /// 声音状态（不支持 / 出错 / 已开启）发给要声音的观看者
    pub(crate) fn publish_audio_state(&self, v: Value) {
        let m = text(v.clone());
        let mut st = self.st.lock().unwrap();
        st.audio_state = Some(v);
        for w in st.viewers.iter().filter(|w| w.audio) {
            let _ = w.tx.try_send(m.clone());
        }
    }

    /// 设备发来的剪贴板内容：
    /// - 有人正在等（输入文字前读取）就交给它；
    /// - 输入文字期间设备会把我们写进去的内容回传，不同步到电脑；
    /// - 读取超时后设备迟到的回复没有序号可区分，事务期间和结束后 2 秒内的这类回复一律丢弃，免得覆盖电脑剪贴板。
    pub(crate) fn on_device_clipboard(&self, s: String) {
        let mut st = self.st.lock().unwrap();
        if let Some(tx) = st.clip_waiter.take() {
            let _ = tx.send(s);
            return;
        }
        let now = Instant::now();
        st.clip_written.retain(|(_, t)| now.duration_since(*t) < Duration::from_secs(3));
        if let Some(i) = st.clip_written.iter().position(|(w, _)| *w == s) {
            st.clip_written.remove(i);
            return;
        }
        if st.typing_busy || now < st.clip_mute_until {
            return;
        }
        st.clip_cache = ClipCache::Known(s.clone());
        send_clipboard(&mut st, s);
    }

    /// 设备确认剪贴板已写入（粘贴已完成）
    pub(crate) fn on_device_ack(&self, seq: u64) {
        let mut st = self.st.lock().unwrap();
        if st.ack_waiter.as_ref().is_some_and(|(s, _)| *s == seq) {
            if let Some((_, tx)) = st.ack_waiter.take() {
                let _ = tx.send(());
            }
        }
    }

    /// 读取设备当前的剪贴板（经会话的控制通道）；设备不回复时为 None，并把之后的迟到回复丢弃一段时间
    async fn read_clipboard(&self) -> Option<String> {
        let (tx, rx) = oneshot::channel();
        let ctl = {
            let mut st = self.st.lock().unwrap();
            if st.clip_waiter.is_some() {
                return None;
            }
            st.clip_waiter = Some(tx);
            st.ctl.clone()
        };
        if ctl?.try_send(Cmd::Ctl(control::Ctl::GetClipboard)).is_err() {
            self.st.lock().unwrap().clip_waiter = None;
            return None;
        }
        // 手机剪贴板为空或系统限制读取时 scrcpy-server 不会回复：超时要短，免得每次打中文/粘贴都卡住
        match tokio::time::timeout(Duration::from_millis(300), rx).await {
            Ok(Ok(s)) => Some(s),
            r => {
                let mut st = self.st.lock().unwrap();
                if r.is_err() {
                    // 超时：清掉等待者；设备迟到的回复在一段时间内丢弃
                    st.clip_waiter = None;
                    st.clip_mute_until = Instant::now() + Duration::from_secs(2);
                }
                None
            }
        }
    }

    /// 把文字写进设备剪贴板（paste 时同时粘贴到当前输入框），等设备确认。
    /// 返回是否已送入控制通道，以及设备是否确认（没有确认时粘贴可能没有完成）
    async fn set_clipboard(&self, who: &Typer, text: String, paste: bool) -> (SendResult, bool) {
        let (tx, rx) = oneshot::channel();
        let (seq, ctl) = {
            let mut st = self.st.lock().unwrap();
            st.clip_seq += 1;
            let seq = st.clip_seq;
            st.ack_waiter = Some((seq, tx));
            let now = Instant::now();
            st.clip_written.retain(|(_, at)| now.duration_since(*at) < Duration::from_secs(3));
            st.clip_written.push((text.clone(), now));
            (seq, st.ctl.clone())
        };
        let msg = control::Ctl::Clipboard { text, paste, seq };
        // 插件直接写控制通道（和 inject_ctl 一致，不参与人工仲裁）
        let r = match who {
            Typer::Viewer(vid) => self.send_control(vid, &msg, Instant::now()),
            Typer::Plugin => ctl.map(|c| c.try_send(Cmd::Ctl(msg.clone())).is_ok()).map_or(SendResult::NoSession, |ok| if ok { SendResult::Sent { changed: false } } else { SendResult::NoSession }),
        };
        let sent = matches!(r, SendResult::Sent { .. });
        let confirmed = sent && matches!(tokio::time::timeout(Duration::from_millis(1500), rx).await, Ok(Ok(())));
        if !confirmed {
            let mut st = self.st.lock().unwrap();
            if st.ack_waiter.as_ref().is_some_and(|(s, _)| *s == seq) {
                st.ack_waiter = None;
            }
        }
        (r, confirmed)
    }

    /// 把一次需要粘贴的输入排进事务队列；没有事务在进行时启动一个。返回是否已接受
    fn queue_paste(self: &Arc<Self>, who: Typer, text: String, en: bool) -> bool {
        let start = {
            let mut st = self.st.lock().unwrap();
            if st.ctl.is_none() || st.typing.len() >= 32 {
                return false;
            }
            st.typing.push_back((who, text));
            !std::mem::replace(&mut st.typing_busy, true)
        };
        if start {
            tokio::spawn(self.clone().run_typing(en));
        }
        true
    }

    /// 会话启动后在后台预读一次手机剪贴板，后续靠 clipboard_autosync 维护缓存
    async fn prefetch_clipboard(self: Arc<Self>, generation: u64) {
        let got = self.read_clipboard().await;
        let mut st = self.st.lock().unwrap();
        if st.generation != generation || !st.running {
            return;
        }
        if matches!(st.clip_cache, ClipCache::Unknown) {
            st.clip_cache = match got {
                Some(s) => ClipCache::Known(s),
                None => ClipCache::Unavailable,
            };
        }
    }

    /// “输入文字”事务（同一会话同一时间只有一个）：直接用缓存的手机剪贴板内容（仅首次未知时读一次），
    /// 立刻粘贴队列里的文字，停顿 300 ms 没有新文字后恢复原内容。期间新的输入只排队；
    /// 别人的输入拿不到控制权时不粘贴并提示；恢复由发起事务的观看者身份完成；恢复失败时提示一次。
    async fn run_typing(self: Arc<Self>, en: bool) {
        crate::i18n::REQUEST_EN.scope(en, async move {
            let owner = self.st.lock().unwrap().typing.front().map(|(w, _)| w.clone()).unwrap_or(Typer::Plugin);
            let cached = { self.st.lock().unwrap().clip_cache.clone() };
            let saved = match cached {
                ClipCache::Known(s) => Some(s),
                ClipCache::Unavailable => None,
                ClipCache::Unknown => {
                    let got = self.read_clipboard().await;
                    let mut st = self.st.lock().unwrap();
                    if matches!(st.clip_cache, ClipCache::Unknown) && st.clip_waiter.is_none() {
                        st.clip_cache = match &got {
                            Some(s) => ClipCache::Known(s.clone()),
                            None => ClipCache::Unavailable,
                        };
                    }
                    got
                }
            };
            {
                let mut st = self.st.lock().unwrap();
                st.clip_saved = Some(saved.clone());
            }
            let mut restore_failed = false;
            loop {
                let next = { self.st.lock().unwrap().typing.pop_front() };
                let Some((who, text)) = next else { break };
                let (r, confirmed) = self.set_clipboard(&who, text, true).await;
                match (&r, &who) {
                    (SendResult::Sent { changed: true }, Typer::Viewer(_)) => self.broadcast_viewers(),
                    (SendResult::Busy, Typer::Viewer(vid)) => {
                        // 别人正在操作：这段文字不粘贴，提示后再试
                        self.notify_busy(vid);
                        continue;
                    }
                    _ => {}
                }
                if matches!(r, SendResult::NoSession) {
                    break;
                }
                let _ = confirmed;
                // 输入法连续提交的文字共用同一份保存：停顿 300 ms 没有新的才恢复
                let deadline = Instant::now() + Duration::from_millis(300);
                while self.st.lock().unwrap().typing.is_empty() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            let (saved, ctl) = {
                let mut st = self.st.lock().unwrap();
                (st.clip_saved.take(), st.ctl.clone())
            };
            // 保存的内容已经被会话结束时的清理拿去恢复：这里不用再做什么
            let Some(saved) = saved else {
                let mut st = self.st.lock().unwrap();
                st.typing_busy = false;
                return;
            };
            let restore = match saved {
                Some(orig) if ctl.is_some() => {
                    let (_, confirmed) = self.set_clipboard(&owner, orig, false).await;
                    confirmed
                }
                Some(_) => false,
                None => {
                    // 读不到时退回为直接输入；提示只发一次，免得反复打扰
                    let sent = std::mem::replace(&mut self.st.lock().unwrap().clip_notice_sent, true);
                    if !sent {
                        let msg = tr!("无法读取手机剪贴板，输入的文字会替换手机上的剪贴板内容", "The device clipboard could not be read, so typed text will replace its contents");
                        self.broadcast(&text(json!({"type":"notice","msg":msg})));
                    }
                    true
                }
            };
            if !restore {
                restore_failed = true;
            }
            {
                let mut st = self.st.lock().unwrap();
                st.typing_busy = false;
            }
            if restore_failed {
                let msg = tr!("没能恢复手机剪贴板，手机上现在留下的可能是刚输入的文字", "The device clipboard could not be restored; it may still contain the text just typed");
                tracing::warn!("clipboard restore failed for {}", self.serial);
                match &owner {
                    Typer::Viewer(vid) => self.send_notice(vid, &msg),
                    Typer::Plugin => self.broadcast(&text(json!({"type":"notice","msg":msg}))),
                }
            }
        })
        .await
    }

    /// 会话结束或重启时：事务还没恢复的剪贴板尽力写回去（不等确认），做不到就记录并提示观看者
    fn session_over_clipboard(&self) {
        let (saved, ctl, viewers) = {
            let mut st = self.st.lock().unwrap();
            st.typing.clear();
            st.clip_waiter = None;
            st.ack_waiter = None;
            (st.clip_saved.take(), st.ctl.clone(), st.viewers.iter().map(|v| v.tx.clone()).collect::<Vec<_>>())
        };
        let Some(saved) = saved.flatten() else { return };
        let sent = ctl.map(|c| c.try_send(Cmd::Ctl(control::Ctl::Clipboard { text: saved, paste: false, seq: 0 })).is_ok()).unwrap_or(false);
        if !sent {
            tracing::warn!("session over before the device clipboard could be restored ({})", self.serial);
            let msg = tr!("连接已断开，没能恢复手机剪贴板，手机上留下的可能是刚输入的文字", "The connection closed before the device clipboard could be restored; it may still contain the text just typed");
            for tx in viewers {
                let _ = tx.try_send(text(json!({"type":"notice","msg":msg})));
            }
        }
    }

    /// 给某个观看者发一条提示
    fn send_notice(&self, vid: &str, msg: &str) {
        let st = self.st.lock().unwrap();
        if let Some(v) = st.viewers.iter().find(|v| v.id == vid) {
            let _ = v.tx.try_send(text(json!({"type":"notice","msg":msg})));
        }
    }

    /// 给某个观看者发 log 文本
    fn send_log(&self, vid: &str, msg: &str) {
        let st = self.st.lock().unwrap();
        if let Some(v) = st.viewers.iter().find(|v| v.id == vid) {
            let _ = v.tx.try_send(text(json!({"type":"log","msg":msg})));
        }
    }

    /// 转发 reset_video（按会话限速 1 秒一次）
    fn request_reset(&self) -> bool {
        let now = Instant::now();
        let mut st = self.st.lock().unwrap();
        if st.last_reset.is_some_and(|t| now.duration_since(t) < RESET_INTERVAL) {
            return false;
        }
        let Some(ctl) = st.ctl.clone() else { return false };
        let _ = ctl.try_send(Cmd::ResetVideo);
        st.last_reset = Some(now);
        true
    }

    /// 需要控制权的消息：仲裁通过后交给画面来源
    fn send_control(&self, vid: &str, ctl: &control::Ctl, now: Instant) -> SendResult {
        let delta = down_delta(ctl);
        let mut st = self.st.lock().unwrap();
        let Some(tx) = st.ctl.clone() else { return SendResult::NoSession };
        if tx.capacity() <= RELEASE_RESERVE && !matches!(ctl, control::Ctl::Touch { action: 1 | 3, .. } | control::Ctl::Key { action: 1, .. } | control::Ctl::Back { action: 1 }) {
            return SendResult::Busy;
        }
        let before = st.arb.controller().map(str::to_string);
        // 只有“按下”才能取得控制权；别人的移动 / 抬起（按下时被拒绝了）直接丢弃
        if before.as_deref() != Some(vid) && matches!(ctl, control::Ctl::Touch { action, .. } if *action != 0) {
            return SendResult::Dropped;
        }
        if !st.arb.acquire(vid, now) {
            return SendResult::Busy;
        }
        let changed = before.as_deref() != Some(vid);
        if changed {
            // 接管：前一个控制者还按着的触点先取消
            for c in st.cancel_pointers() {
                let _ = tx.try_send(c);
            }
        }
        st.arb.count(delta);
        if let control::Ctl::Touch { action, id, x, y, .. } = ctl {
            match action {
                0 | 2 => {
                    st.pointers.insert(*id, (*x, *y));
                }
                _ => {
                    st.pointers.remove(id);
                }
            }
        }
        if tx.try_send(Cmd::Ctl(ctl.clone())).is_err() { return SendResult::NoSession; }
        note_input(&self.serial);
        SendResult::Sent { changed }
    }

    /// 提示“XXX 正在操作”（同一观看者 1 秒内最多一次）
    fn notify_busy(&self, vid: &str) {
        let now = Instant::now();
        let mut st = self.st.lock().unwrap();
        let by = st.controller_name();
        let Some(v) = st.viewers.iter_mut().find(|v| v.id == vid) else { return };
        if v.busy_sent.is_some_and(|t| now.duration_since(t) < BUSY_INTERVAL) {
            return;
        }
        v.busy_sent = Some(now);
        let _ = v.tx.try_send(text(json!({"type":"busy","by": by})));
    }

    /// 画面连续全黑时，观看者问一句设备的显示状态（每个会话 2 秒内最多查一次设备，期间直接返回上次结果）
    async fn display_state(&self, state: &Arc<AppState>) -> adb::DisplayState {
        let source = {
            let mut st = self.st.lock().unwrap();
            let now = Instant::now();
            if let Some(t) = st.display_at {
                if now.duration_since(t) < DISPLAY_POLL {
                    return st.display_last.unwrap_or(adb::DisplayState::Unknown);
                }
            }
            st.display_at = Some(now);
            st.source.clone()
        };
        let Some(source) = source else { return adb::DisplayState::Unknown };
        let r = source.display_state(state, &self.serial).await;
        self.st.lock().unwrap().display_last = Some(r);
        r
    }

    /// 观看者发来的文本消息（控制指令）；成功送入控制通道时返回解析后的指令供插件监听
    fn handle_text(self: &Arc<Self>, vid: &str, s: &str) -> Option<control::Ctl> {
        let ctl: control::Ctl = match serde_json::from_str(s) {
            Ok(c) => c,
            Err(e) => {
                self.send_log(vid, &tr!("无效控制指令：{e}", "Invalid control message: {e}"));
                return None;
            }
 };
        // reset_video 不需要控制权（任何观看者都可以发，按会话限速）
        let needs_control = !matches!(&ctl, control::Ctl::Cmd { name } if name == "reset_video");
        if !needs_control {
            self.request_reset();
            return None;
        }
        // 这类设备不支持的指令：在争夺控制权之前就告知
        let unsupported = {
            let st = self.st.lock().unwrap();
            match st.source.as_ref() {
                Some(source) => source.validate(&ctl).err(),
                // 会话没有运行时按安卓的规则检查
                None => control::encode(&ctl).err(),
            }
        };
        if let Some(e) = unsupported {
            self.send_log(vid, &e);
            return None;
        }
        // 粘贴（中文/emoji 输入、Ctrl+V）会覆盖手机剪贴板：排进事务，在后台保存 / 恢复剪贴板；
        // Ctl::Text（ASCII 按键）直接走 scrcpy 原生注入，不碰剪贴板、不卡顿，也支持密码框和锁屏
        if let control::Ctl::Clipboard { text, paste: true, .. } = &ctl {
            if self.via_clipboard(&ctl) {
                if !self.queue_paste(Typer::Viewer(vid.to_string()), text.clone(), crate::i18n::is_en()) {
                    self.send_log(vid, &tr!("输入队列繁忙", "Input queue is busy"));
                    return None;
                }
                return Some(ctl);
            }
        }
        if let control::Ctl::Clipboard { text, paste: false, .. } = &ctl {
            self.st.lock().unwrap().clip_cache = ClipCache::Known(text.clone());
        }
        match self.send_control(vid, &ctl, Instant::now()) {
            SendResult::Sent { changed } => {
                if changed {
                    self.broadcast_viewers();
                }
                Some(ctl)
            }
            SendResult::Busy => {
                self.notify_busy(vid);
                None
            }
            SendResult::Dropped => None,
            SendResult::NoSession => {
                self.send_log(vid, &tr!("共享会话尚未就绪，请稍候", "The shared session is not ready yet"));
                None
            }
        }
    }

    /// 闲置超过 3 秒的控制者：释放并广播
    fn release_idle(&self) -> bool {
        let now = Instant::now();
        let mut st = self.st.lock().unwrap();
        st.arb.release_idle(now).is_some()
    }

    /// AI 事件：转发给所有观看者，并接管 / 释放控制权
    fn on_agent(&self, ev: Value) {
        let action = ev.get("action").and_then(Value::as_str).unwrap_or("").to_string();
        let changed = {
            let mut st = self.st.lock().unwrap();
            let before = st.arb.controller().map(str::to_string);
            match action.as_str() {
                "paused" => {
                    st.arb.release_if(AI);
                }
                "resumed" | "blocked" => {}
                _ => {
                    if st.arb.controller() != Some(AI) {
                        let cancels = st.cancel_pointers();
                        if let Some(ctl) = st.ctl.clone() {
                            for p in cancels {
                                let _ = ctl.try_send(p);
                            }
                        }
                    }
                    st.arb.set_ai(Instant::now());
                }
            }
            before != st.arb.controller().map(str::to_string)
        };
        self.broadcast(&text(ev));
        if changed {
            self.broadcast_viewers();
        }
    }

    /// 会话重启前：控制者还按着的话给设备补一条 touch cancel，并释放控制权
    fn cancel_touch(&self) {
        let mut st = self.st.lock().unwrap();
        let cancels = st.cancel_pointers();
        if let Some(ctl) = st.ctl.clone() {
            for p in cancels {
                let _ = ctl.try_send(p);
            }
        }
        st.arb = Arbiter::default();
    }

    /// 给新加入的观看者补发缓存的 meta / session / 配置包，并请求一次关键帧
    fn replay(&self, vid: &str) {
        let now = Instant::now();
        let mut st = self.st.lock().unwrap();
        let Some(i) = st.viewers.iter().position(|v| v.id == vid) else { return };
        let mut msgs: Vec<Message> = Vec::new();
        if let Some(m) = &st.meta {
            msgs.push(text(m.clone()));
        }
        if let Some((w, h)) = st.session {
            msgs.push(text(json!({"type":"session","width":w,"height":h,"opts":Self::opts_json(&st.opts)})));
        }
        if let Some(c) = &st.config {
            msgs.push(Message::Binary(c.clone()));
        }
        if st.viewers[i].audio {
            if let Some(a) = &st.audio_state {
                msgs.push(text(a.clone()));
            }
        }
        for m in msgs {
            let _ = st.viewers[i].tx.try_send(m);
        }
        let ctl = st.ctl.clone();
        if let Some(ctl) = ctl {
            let _ = ctl.try_send(Cmd::ResetVideo);
            st.last_reset = Some(now);
        }
    }

    /// 观看者加入会话（必要时启动 / 重启画面来源）。自己拿 life 锁。
    async fn join(self: &Arc<Self>, state: &Arc<AppState>, guest: &Guest, conn: u64, opts: &StreamOpts, tx: Out, done: Arc<tokio::sync::Notify>) -> Result<(), JoinError> {
        let _life = self.life.lock().await;
        if !state.mirrors.is_current(&self.serial, self) {
            return Err(JoinError::Gone);
        }
        let (was_running, restart) = {
            let mut st = self.st.lock().unwrap();
            // 同一观看者重连：旧连接可能还没来得及离开，直接替换（控制权保留给它）
            if let Some(pos) = st.viewers.iter().position(|v| v.id == guest.id) {
                let old = st.viewers.remove(pos);
                old.done.notify_one();
            }
            st.viewers.push(Viewer {
                conn,
                id: guest.id.clone(),
                name: guest.name.clone(),
                ident: guest.ident.clone(),
                audio: opts.audio,
                hevc: opts.hevc,
                tx,
                lag: LagState::default(),
                busy_sent: None,
                done,
            });
            let was_running = st.running;
            let mut restart = false;
            if !was_running {
                // 第一个观看者：按它的设置启动
                st.opts = opts.clone();
                st.meta = None;
                st.session = None;
                st.config = None;
            st.audio_state = None;
            st.pointers.clear();
                st.last_reset = None;
                st.display_at = None;
                st.arb = Arbiter::default();
            } else if guest.force {
                // 要求按我的画质设置重启
                st.opts = opts.clone();
                restart = true;
            } else if opts.audio && !st.opts.audio {
                // 后来的人要声音：开启声音（用它指定的编码）
                st.opts.audio = true;
                st.opts.audio_codec = opts.audio_codec.clone();
                st.opts.audio_dup = opts.audio_dup;
                restart = true;
            } else if !opts.hevc
                && st.opts.hevc
                && st.meta
                    .as_ref()
                    .and_then(|m| m.get("codec"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|c| c.starts_with("hev1.") || c.starts_with("hvc1."))
            {
                // 当前是 HEVC 流，但新加入的浏览器不支持 HEVC：切到服务端转码 H.264
                restart = true;
            }
            // 重启时的 audio / hevc 取所有观看者的共同能力
            st.opts.audio = st.viewers.iter().any(|v| v.audio);
            st.opts.hevc = st.viewers.iter().all(|v| v.hevc);
            (was_running, restart)
        };

        if was_running {
            if restart {
                self.broadcast_status(&tr!("正在按新的画质设置重启共享会话…", "Restarting the shared session with the new settings…"));
                self.cancel_touch();
                self.stop_session().await;
                let opts = { self.st.lock().unwrap().opts.clone() };
                if let Err(e) = self.start_session(state, &opts).await {
                    return Err(JoinError::Failed(e));
                }
            } else {
                // 已在运行：补发缓存并请求关键帧
                self.replay(&guest.id);
            }
        } else {
            let opts = { self.st.lock().unwrap().opts.clone() };
            if let Err(e) = self.start_session(state, &opts).await {
                return Err(JoinError::Failed(e));
            }
        }
        self.broadcast_viewers();
        Ok(())
    }

    /// 观看者离开会话；最后一人离开时停掉一切。自己拿 life 锁。
    async fn leave(self: &Arc<Self>, state: &Arc<AppState>, vid: &str, conn: u64) {
        let _life = self.life.lock().await;
        let (removed, last) = {
            let mut st = self.st.lock().unwrap();
            // 按连接编号移除：已被同一观看者的新连接替换时什么都不做
            let removed = match st.viewers.iter().position(|v| v.conn == conn) {
                Some(pos) => {
                    let v = st.viewers.remove(pos);
                    v.done.notify_one();
                    true
                }
                None => false,
            };
            if removed && st.arb.controller() == Some(vid) && !st.viewers.iter().any(|v| v.id == vid) {
                // 控制者离开：还按着的触点先取消，避免手机上留下“按住”状态
                let cancels = st.cancel_pointers();
                st.arb.release();
                if let Some(ctl) = st.ctl.clone() {
                    for p in cancels {
                        let _ = ctl.try_send(p);
                    }
                }
            }
            (removed, st.viewers.is_empty())
        };
        if !removed {
            return;
        }
        if last {
            // 最后一人离开：停止会话并移除，之后有人来会创建新会话
            self.stop_session().await;
            let mut st = self.st.lock().unwrap();
            st.viewers.clear();
            drop(st);
            state.mirrors.remove(&self.serial, self);
        } else {
            self.broadcast_viewers();
        }
    }

    /// 停止当前会话（结束画面来源）。调用者需持有 life 锁。
    async fn stop_session(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(mut t) = task {
            if let Some(stop) = t.stop.take() {
                let _ = stop.send(());
            }
            let _ = t.handle.await;
        }
        self.session_over_clipboard();
        let mut st = self.st.lock().unwrap();
        st.running = false;
        st.ctl = None;
        st.source = None;
        st.generation += 1;
    }

    /// 中止会话任务（启动卡住时用）。不动共享状态，由调用者随后清理。
    async fn abort_session(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(t) = task {
            t.handle.abort();
            let _ = t.handle.await;
        }
    }

    /// 按设备类型启动画面来源，等它就绪。调用者需持有 life 锁。
    async fn start_session(self: &Arc<Self>, state: &Arc<AppState>, opts: &StreamOpts) -> Result<(), String> {
        let source = state.source_for(&self.serial).await;
        let (not_started, timed_out) = if source.kind() == "android" {
            (tr!("scrcpy-server 未能启动", "scrcpy-server did not start"), tr!("连接 scrcpy-server 超时", "Timed out connecting to scrcpy-server"))
        } else {
            (tr!("设备端画面服务未能启动", "The device-side screen service did not start"), tr!("连接设备端画面服务超时", "Timed out connecting to the device-side screen service"))
        };
        let (ctl_tx, ctl_rx) = mpsc::channel(CONTROL_QUEUE);
        let (stop_tx, stop_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let generation = {
            let mut st = self.st.lock().unwrap();
            st.generation += 1;
            st.running = true;
            st.ctl = Some(ctl_tx);
            st.source = Some(source.clone());
            st.clip_notice_sent = false;
            st.clip_cache = ClipCache::Unknown;
            st.typing.clear();
            st.clip_saved = None;
            st.clip_waiter = None;
            st.ack_waiter = None;
            st.meta = None;
            st.session = None;
            st.config = None;
            st.audio_state = None;
            st.pointers.clear();
            st.last_reset = None;
            st.display_at = None;
            st.arb = Arbiter::default();
            st.generation
        };
        let is_android = source.kind() == "android";
        let handle = tokio::spawn(session_task(self.clone(), state.clone(), source, opts.clone(), generation, ctl_rx, stop_rx, ready_tx));
        *self.task.lock().unwrap() = Some(SessionTask { handle, stop: Some(stop_tx) });
        let ready = match tokio::time::timeout(Duration::from_secs(120), ready_rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(e))) => Err(e),
            Ok(Err(_)) => Err(not_started),
            Err(_) => Err(timed_out),
        };
        match ready {
            Ok(()) => {
                if is_android {
                    tokio::spawn(self.clone().prefetch_clipboard(generation));
                }
                Ok(())
            }
            Err(e) => {
                self.abort_session().await;
                self.fail_locked(state, generation, e.clone()).await;
                Err(e)
            }
        }
    }

    /// 会话失败：给所有观看者发 error 并关闭它们的 WebSocket，然后从 mirrors 移除。
    /// 调用者需持有 life 锁。
    async fn fail_locked(self: &Arc<Self>, state: &Arc<AppState>, generation: u64, msg: String) {
        let viewers = {
            let mut st = self.st.lock().unwrap();
            // 已经被停止 / 已有更新的会话：什么都不做
            if !st.running || st.generation != generation {
                return;
            }
            st.running = false;
            st.generation += 1;
            st.ctl = None;
            st.source = None;
            drop(st);
            self.session_over_clipboard();
            let mut st = self.st.lock().unwrap();
            st.meta = None;
            st.session = None;
            st.config = None;
            st.audio_state = None;
            st.pointers.clear();
            st.last_reset = None;
            st.display_at = None;
            st.arb = Arbiter::default();
            std::mem::take(&mut st.viewers)
        };
        let err = text(json!({"type":"error","msg":msg}));
        for v in &viewers {
            let _ = v.tx.try_send(err.clone());
            v.done.notify_one();
        }
        // 发送端全部关闭：写任务收尾后关闭 WebSocket，前端会自动重连
        drop(viewers);
        state.mirrors.remove(&self.serial, self);
        let _ = self.task.lock().unwrap().take();
    }
}

// ---------------------------------------------------------------- 会话任务

/// 运行画面来源直到会话结束；异常结束时通知所有观看者并清理会话
async fn session_task(
    mirror: Arc<Mirror>,
    state: Arc<AppState>,
    source: Arc<dyn Source>,
    opts: StreamOpts,
    generation: u64,
    ctl_rx: mpsc::Receiver<Cmd>,
    stop_rx: oneshot::Receiver<()>,
    ready: oneshot::Sender<Result<(), String>>,
) {
    let serial = mirror.serial.clone();
    let ctx = SourceCtx { mirror: mirror.clone(), state: state.clone(), opts, ctl: ctl_rx, stop: stop_rx, ready };
    if let Err(e) = source.run(ctx).await {
        tracing::warn!("[{serial}] session end: {e}");
        tokio::spawn(async move {
            let _life = mirror.life.lock().await;
            mirror.fail_locked(&state, generation, e).await;
        });
    } else {
        tracing::info!("[{serial}] session end (stopped)");
    }
}

/// AI 事件：serial 匹配的转发给所有观看者，并让它接管控制权
pub(crate) async fn agent_events(mirror: Arc<Mirror>, state: Arc<AppState>) {
    let mut rx = state.agent.events.subscribe();
    loop {
        match rx.recv().await {
            Ok((serial, v)) => {
                if serial == mirror.serial {
                    mirror.on_agent(v);
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// 每秒检查一次：控制者停手 3 秒后释放控制权，并及时让界面上的“XX 正在操作”消失
pub(crate) async fn idle_ticker(mirror: Arc<Mirror>) {
    let mut iv = tokio::time::interval(Duration::from_secs(1));
    loop {
        iv.tick().await;
        if mirror.release_idle() {
            mirror.broadcast_viewers();
        }
    }
}

// ---------------------------------------------------------------- 观看者

/// 处理一个观看者的 WebSocket：加入共享会话、转发控制指令、离开时清理
// A stalled peer must not hold its socket and queued video after disconnect.
async fn finish_writer(mut writer: tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(Duration::from_secs(2), &mut writer).await.is_err() {
        writer.abort();
        let _ = writer.await;
    }
}

pub async fn run_session(state: Arc<AppState>, serial: String, opts: StreamOpts, guest: Guest, socket: WebSocket) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(QUEUE);
    // 每轮把已排队的消息一次性写出，只 flush 一次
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
    let done = Arc::new(tokio::sync::Notify::new());
    static CONN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let conn = CONN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    // 加入会话；会话恰好在关闭时（已从 mirrors 移除）换一个新会话重试
    let mut joined = None;
    for _ in 0..4 {
        let mirror = state.mirrors.get_or_create(&serial, &opts);
        match mirror.join(&state, &guest, conn, &opts, out_tx.clone(), done.clone()).await {
            Ok(()) => {
                joined = Some(mirror);
                break;
            }
            Err(JoinError::Gone) => continue,
            Err(JoinError::Failed(e)) => {
                // 所有观看者（含自己）已经收到 error，WebSocket 会被关闭
                tracing::warn!("[{serial}] join failed: {e}");
                drop(out_tx);
                finish_writer(writer).await;
                return;
            }
        }
    }
    let Some(mirror) = joined else {
        let _ = out_tx.try_send(text(json!({"type":"error","msg":tr!("无法加入共享会话，请稍后重试", "Cannot join the shared session, please try again")})));
        drop(out_tx);
        finish_writer(writer).await;
        return;
    };

    let vid = guest.id;
    loop {
        tokio::select! {
            r = ws_rx.next() => match r {
                Some(Ok(Message::Text(t))) => {
                    // 画面全黑时查询设备显示状态（不是控制指令，不走仲裁）
                    if t.as_str().contains("\"secure\"") {
                        let r = mirror.display_state(&state).await;
                        let _ = out_tx.try_send(text(json!({"type":"secure","state": r.as_str()})));
                        continue;
                    }
                    if let Some(ctl) = mirror.handle_text(&vid, t.as_str()) {
                        state.plugins.on_user_ctl(&state, &serial, &ctl, mirror.session_size());
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(_)) => break,
                _ => {}
            },
            _ = done.notified() => break,
        }
    }
    mirror.leave(&state, &vid, conn).await;
    drop(out_tx);
    finish_writer(writer).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 服务端的提示跟随系统语言（CI 上是英文）：中英文都认
    fn either(m: &str, zh: &str, en: &str) -> bool {
        m.contains(zh) || m.contains(en)
    }

    fn opts() -> StreamOpts {
        StreamOpts { max_size: 0, bit_rate: 0, max_fps: 0, stay_awake: false, audio: false, audio_codec: "opus".into(), audio_dup: false, hevc: true }
    }

    fn viewer(id: &str, name: &str, audio: bool) -> (Viewer, mpsc::Receiver<Message>) {
        let (tx, rx) = mpsc::channel(4);
        let v = Viewer {
            conn: 0,
            id: id.into(),
            name: name.into(),
            ident: None,
            audio,
            hevc: true,
            tx,
            lag: LagState::default(),
            busy_sent: None,
            done: Arc::new(tokio::sync::Notify::new()),
        };
        (v, rx)
    }

    #[test]
    fn vid_sanitizing() {
        assert_eq!(sanitize_vid(Some("aB3_-")), "aB3_-");
        let full = "x".repeat(32);
        assert_eq!(sanitize_vid(Some(&full)), full);
        // 缺失或非法：随机生成 12 位 [a-z0-9]
        let a = sanitize_vid(None);
        assert_eq!(a.chars().count(), 12);
        assert!(a.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()));
        assert_ne!(a, sanitize_vid(None));
        for bad in ["", "a b", "a/../b", "中文", "a.b"] {
            let v = sanitize_vid(Some(bad));
            assert_eq!(v.chars().count(), 12, "{bad}");
        }
        let long = "y".repeat(33);
        assert_eq!(sanitize_vid(Some(&long)).chars().count(), 12);
    }

    #[test]
    fn who_sanitizing() {
        assert_eq!(sanitize_who(Some("小王")), "小王");
        assert_eq!(sanitize_who(Some(" 小\u{7}王\n")), "小王");
        assert_eq!(sanitize_who(Some("   ")), "?");
        assert_eq!(sanitize_who(None), "?");
        assert_eq!(sanitize_who(Some("OPD2407 上的浏览器")), "OPD2407 上的浏览器");
        let long = "名".repeat(60);
        assert_eq!(sanitize_who(Some(&long)).chars().count(), WHO_MAX);
    }

    #[test]
    fn lag_drop_recovery() {
        let now = Instant::now();
        let mut l = LagState::default();
        assert!(!l.lagging());
        assert!(l.wants(false, false));
        // 队列满：只放行关键帧与配置包
        l.failed();
        assert!(l.lagging());
        assert!(!l.wants(false, false));
        assert!(l.wants(false, true));
        assert!(l.wants(true, false));
        // 非关键帧即使发送成功也不恢复
        l.sent(false, false, now);
        assert!(l.lagging());
        // 关键帧发送成功后恢复
        l.sent(false, true, now);
        assert!(!l.lagging());
        assert!(l.wants(false, false));
        // 配置包同样能恢复
        l.failed();
        l.sent(true, false, now);
        assert!(!l.lagging());
    }

    #[test]
    fn reset_backoff() {
        let mut l = LagState::default();
        let t0 = Instant::now();
        // 没掉帧不请求
        assert!(!l.wants_reset(t0, QUEUE));
        l.failed();
        // 队列腾出空间之前请求关键帧也没用
        assert!(!l.wants_reset(t0, QUEUE / 2 - 1));
        assert!(l.wants_reset(t0, QUEUE / 2));
        // 各观看者独立退避：1 秒 → 2 秒 → 4 秒 → 8 秒 → 16 秒封顶
        assert!(!l.wants_reset(t0 + Duration::from_millis(900), QUEUE));
        let t1 = t0 + Duration::from_millis(1000);
        assert!(l.wants_reset(t1, QUEUE), "1 秒后再次请求");
        let t2 = t1 + Duration::from_millis(1999);
        assert!(!l.wants_reset(t2, QUEUE));
        let t2 = t1 + Duration::from_secs(2);
        assert!(l.wants_reset(t2, QUEUE), "2 秒后再次请求");
        let t3 = t2 + Duration::from_secs(4);
        assert!(l.wants_reset(t3, QUEUE), "4 秒后再次请求");
        let t4 = t3 + Duration::from_secs(8);
        assert!(l.wants_reset(t4, QUEUE), "8 秒后再次请求");
        // 封顶 16 秒
        let t5 = t4 + Duration::from_secs(15);
        assert!(!l.wants_reset(t5, QUEUE));
        let t5 = t4 + Duration::from_secs(16);
        assert!(l.wants_reset(t5, QUEUE));
        assert!(!l.wants_reset(t5 + Duration::from_secs(15), QUEUE));
        assert!(l.wants_reset(t5 + Duration::from_secs(16), QUEUE));
    }

    #[test]
    fn reset_backoff_recovers_after_keyframe() {
        let mut l = LagState::default();
        let t0 = Instant::now();
        l.failed();
        assert!(l.wants_reset(t0, QUEUE));
        assert!(l.wants_reset(t0 + Duration::from_secs(1), QUEUE));
        // 关键帧送达：恢复正常并开始计时
        l.sent(false, true, t0 + Duration::from_secs(2));
        assert!(!l.lagging());
        // 稳定 10 秒（总共 12 秒后）：退避回到 1 秒
        l.sent(false, false, t0 + Duration::from_secs(12));
        l.failed();
        assert!(l.wants_reset(t0 + Duration::from_secs(12), QUEUE));
        // 不到 1 秒不能再次请求（说明退避确实回到了 1 秒）
        assert!(!l.wants_reset(t0 + Duration::from_millis(12900), QUEUE));
        assert!(l.wants_reset(t0 + Duration::from_secs(13), QUEUE));
    }

    #[test]
    fn control_first_come_wins() {
        let t0 = Instant::now();
        let mut a = Arbiter::default();
        assert!(a.acquire("A", t0));
        assert_eq!(a.controller(), Some("A"));
        assert_eq!(a.last(), Some("A"));
        // 刚动过：别人抢不到
        assert!(!a.acquire("B", t0 + Duration::from_millis(500)));
        assert_eq!(a.controller(), Some("A"));
        // 停手 3 秒：被接管
        assert!(a.acquire("B", t0 + IDLE_RELEASE));
        assert_eq!(a.controller(), Some("B"));
        assert_eq!(a.last(), Some("B"));
    }

    #[test]
    fn control_same_controller_keeps_down() {
        let t0 = Instant::now();
        let mut a = Arbiter::default();
        assert!(a.acquire("A", t0));
        a.count(down_delta(&control::Ctl::Touch { action: 0, id: -2, x: 0, y: 0, w: 1, h: 1, p: 1.0, buttons: 0 }));
        assert_eq!(a.down(), 1);
        // 自己继续操作：down 不清零
        assert!(a.acquire("A", t0 + Duration::from_secs(10)));
        assert_eq!(a.down(), 1);
        assert_eq!(a.controller(), Some("A"));
    }

    #[test]
    fn control_down_blocks_and_safety_takeover() {
        let t0 = Instant::now();
        let mut a = Arbiter::default();
        assert!(a.acquire("A", t0));
        a.count(1);
        // 按着不放（down > 0）：3 秒后也抢不走
        assert!(!a.acquire("B", t0 + Duration::from_secs(5)));
        // 15 秒安全上限：可以接管，且 down 归零
        assert!(a.acquire("B", t0 + SAFETY_RELEASE));
        assert_eq!(a.controller(), Some("B"));
        assert_eq!(a.down(), 0);
        // 计数不会小于 0
        a.count(-1);
        a.count(-1);
        assert_eq!(a.down(), 0);
    }

    #[test]
    fn control_idle_release() {
        let t0 = Instant::now();
        let mut a = Arbiter::default();
        assert_eq!(a.release_idle(t0), None);
        assert!(a.acquire("A", t0));
        assert_eq!(a.release_idle(t0 + Duration::from_secs(1)), None);
        assert_eq!(a.release_idle(t0 + IDLE_RELEASE), Some("A".to_string()));
        assert_eq!(a.controller(), None);
        // 按着的时候不释放
        assert!(a.acquire("B", t0 + Duration::from_secs(4)));
        a.count(1);
        assert_eq!(a.release_idle(t0 + Duration::from_secs(30)), None);
        assert_eq!(a.controller(), Some("B"));
    }

    #[test]
    fn control_ai() {
        let t0 = Instant::now();
        let mut a = Arbiter::default();
        a.set_ai(t0);
        assert_eq!(a.controller(), Some("ai"));
        // AI 不参与剪贴板兜底
        assert_eq!(a.last(), None);
        // AI 一直在操作：观看者抢不到
        assert!(!a.acquire("A", t0 + Duration::from_millis(800)));
        // AI 停手 3 秒后可以被接管
        assert!(a.acquire("A", t0 + IDLE_RELEASE));
        assert_eq!(a.controller(), Some("A"));
        // paused：AI 释放控制权
        a.set_ai(t0 + Duration::from_secs(5));
        assert_eq!(a.release_if("ai"), Some("ai".to_string()));
        assert_eq!(a.controller(), None);
        assert_eq!(a.release_if("ai"), None);
    }

    #[test]
    fn control_leave_release() {
        let t0 = Instant::now();
        let mut a = Arbiter::default();
        assert!(a.acquire("A", t0));
        a.count(1);
        // 不是控制者离开：不影响
        assert_eq!(a.release_if("B"), None);
        assert_eq!(a.controller(), Some("A"));
        // 控制者离开：释放并清空 down
        assert_eq!(a.release_if("A"), Some("A".to_string()));
        assert_eq!(a.controller(), None);
        assert_eq!(a.down(), 0);
        // 最近一次控制者仍然记得
        assert_eq!(a.last(), Some("A"));
    }

    #[test]
    fn down_delta_rules() {
        let touch = |action| control::Ctl::Touch { action, id: -2, x: 0, y: 0, w: 1, h: 1, p: 1.0, buttons: 0 };
        assert_eq!(down_delta(&touch(0)), 1);
        assert_eq!(down_delta(&touch(1)), -1);
        assert_eq!(down_delta(&touch(2)), 0);
        assert_eq!(down_delta(&touch(3)), -1);
        let key = |action| control::Ctl::Key { action, code: 4, repeat: 0, meta: 0 };
        assert_eq!(down_delta(&key(0)), 1);
        assert_eq!(down_delta(&key(1)), -1);
        assert_eq!(down_delta(&control::Ctl::Back { action: 0 }), 1);
        assert_eq!(down_delta(&control::Ctl::Back { action: 1 }), -1);
        assert_eq!(down_delta(&control::Ctl::Cmd { name: "rotate".into() }), 0);
    }

    #[test]
    fn viewers_message() {
        let m = Mirror::new("abc", opts());
        let (v1, _r1) = viewer("v1", "小王", false);
        let (v2, _r2) = viewer("v2", "OPD2407 上的浏览器", true);
        let mut st = m.st.lock().unwrap();
        st.viewers.push(v1);
        st.viewers.push(v2);
        st.arb.acquire("v1", Instant::now());
        let v = st.viewers_msg("v2");
        assert_eq!(v["type"], "viewers");
        assert_eq!(v["you"], "v2");
        assert_eq!(v["list"][0]["name"], "小王");
        assert_eq!(v["list"][0]["audio"], false);
        assert_eq!(v["list"][1]["audio"], true);
        assert_eq!(v["controller"], "v1");
        assert_eq!(v["controller_name"], "小王");
        // AI 控制
        st.arb.set_ai(Instant::now());
        assert_eq!(st.viewers_msg("v1")["controller"], "ai");
        assert_eq!(st.viewers_msg("v1")["controller_name"], "AI");
        // 没有人控制
        st.arb.release();
        assert_eq!(st.viewers_msg("v1")["controller"], Value::Null);
        assert_eq!(st.viewers_msg("v1")["controller_name"], Value::Null);
    }

    /// 模拟设备端：收到读取请求回复剪贴板内容（reply=false 时不回复），收到写入后确认序号；收到的指令记在 log 里
    fn fake_device(m: Arc<Mirror>, mut rx: mpsc::Receiver<Cmd>, reply: bool, log: Arc<Mutex<Vec<String>>>) {
        tokio::spawn(async move {
            while let Some(Cmd::Ctl(c)) = rx.recv().await {
                log.lock().unwrap().push(serde_json::to_string(&c).unwrap());
                match &c {
                    control::Ctl::GetClipboard => {
                        if reply {
                            m.on_device_clipboard("orig".into());
                        }
                    }
                    control::Ctl::Clipboard { seq, .. } => m.on_device_ack(*seq),
                    _ => {}
                }
            }
        });
    }

    fn drain(rx: &mut mpsc::Receiver<Message>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(m) = rx.try_recv() {
            out.push(m.to_text().unwrap().to_string());
        }
        out
    }

    async fn wait_log(len: usize, log: &Arc<Mutex<Vec<String>>>) -> bool {
        for _ in 0..200 {
            if log.lock().unwrap().len() >= len {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn typing_keeps_device_clipboard() {
        let m = Arc::new(Mirror::new("abc", opts()));
        let (v, mut rx) = viewer("v1", "小王", false);
        let log = Arc::new(Mutex::new(Vec::new()));
        let (ctl_tx, ctl_rx) = mpsc::channel(CONTROL_QUEUE);
        {
            let mut st = m.st.lock().unwrap();
            st.ctl = Some(ctl_tx);
            st.viewers.push(v);
        }
        // 设备会把写入的剪贴板回传：输入期间不转发给观看者
        fake_device(m.clone(), ctl_rx, true, log.clone());
        // ASCII 文字（Ctl::Text）直接走原生注入，不碰剪贴板（速度快、密码框和锁屏可用）
        let ascii = m.handle_text("v1", r#"{"t":"text","text":"abc123!"}"#).map(|c| serde_json::to_string(&c).unwrap());
        assert_eq!(ascii, Some(r#"{"t":"text","text":"abc123!"}"#.to_string()));
        assert!(wait_log(1, &log).await);
        assert_eq!(log.lock().unwrap().clone(), vec![r#"{"t":"text","text":"abc123!"}"#]);
        log.lock().unwrap().clear();

        // 粘贴（中文/emoji/Ctrl+V）走剪贴板保存 / 恢复；输入期间设备回传的剪贴板不发给观看者
        let typed = m.handle_text("v1", r#"{"t":"clipboard","text":"你好","paste":true}"#).map(|c| serde_json::to_string(&c).unwrap());
        assert_eq!(typed, Some(r#"{"t":"clipboard","text":"你好","paste":true,"seq":0}"#.to_string()), "插件仍收到粘贴事件");
        assert!(wait_log(3, &log).await);
        let l = log.lock().unwrap().clone();
        assert_eq!(l[0], r#"{"t":"get_clipboard"}"#, "输入前先读取手机剪贴板");
        assert_eq!(l[1], r#"{"t":"clipboard","text":"你好","paste":true,"seq":1}"#, "粘贴文字");
        assert_eq!(l[2], r#"{"t":"clipboard","text":"orig","paste":false,"seq":2}"#, "输完恢复原内容");
        assert!(drain(&mut rx).iter().all(|m| !m.contains("clipboard")), "输入期间设备回传的剪贴板不发给观看者");

        // 再次输入时直接复用缓存的剪贴板：不再发 get_clipboard（零前置延迟），连续提交只恢复一次
        log.lock().unwrap().clear();
        m.handle_text("v1", r#"{"t":"clipboard","text":"你","paste":true}"#);
        m.handle_text("v1", r#"{"t":"clipboard","text":"好","paste":true}"#);
        assert!(wait_log(3, &log).await);
        let l = log.lock().unwrap().clone();
        assert_eq!(l.iter().filter(|l| l.contains("get_clipboard")).count(), 0);
        assert_eq!(l.iter().filter(|l| l.contains("\"paste\":false")).count(), 1);
        assert_eq!(l.iter().filter(|l| l.contains("\"paste\":true")).count(), 2);

        // 读不到手机剪贴板（设备不回复）：照常输入，不恢复；提示只发一次（中英文各验一次）
        m.st.lock().unwrap().ctl = None;
        let zh = unreadable_clipboard_notices(false).await;
        assert_eq!(zh.iter().filter(|n| n.contains("会替换手机上的剪贴板内容")).count(), 1, "{:?}", zh);
        let en = unreadable_clipboard_notices(true).await;
        assert_eq!(en.iter().filter(|n| n.contains("will replace its contents")).count(), 1, "{:?}", en);
    }

    const TIMEOUT: Duration = Duration::from_secs(5);

    /// 简单的假设备：记录收到的指令；按设置回复读取请求和确认，不回传
    fn plain_device(m: Arc<Mirror>, mut rx: mpsc::Receiver<Cmd>, log: Arc<Mutex<Vec<String>>>, reply_get: bool, ack: bool) {
        tokio::spawn(async move {
            while let Some(Cmd::Ctl(c)) = rx.recv().await {
                log.lock().unwrap().push(serde_json::to_string(&c).unwrap());
                match &c {
                    control::Ctl::GetClipboard if reply_get => m.on_device_clipboard("orig".into()),
                    control::Ctl::Clipboard { seq, .. } if ack => m.on_device_ack(*seq),
                    _ => {}
                }
            }
        });
    }

    async fn setup(log: Arc<Mutex<Vec<String>>>, viewers: &[&str], reply_get: bool, ack: bool) -> (Arc<Mirror>, Vec<mpsc::Receiver<Message>>) {
        let m = Arc::new(Mirror::new("abc", opts()));
        let (ctl_tx, ctl_rx) = mpsc::channel(CONTROL_QUEUE);
        let mut rxs = Vec::new();
        {
            let mut st = m.st.lock().unwrap();
            st.ctl = Some(ctl_tx);
            for id in viewers {
                let (v, rx) = viewer(id, id, false);
                st.viewers.push(v);
                rxs.push(rx);
            }
        }
        plain_device(m.clone(), ctl_rx, log, reply_get, ack);
        (m, rxs)
    }

    /// 等待 log 里出现满足条件的条目
    async fn wait_msg_in(log: &Arc<Mutex<Vec<String>>>, within: Duration, f: impl Fn(&str) -> bool) {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let snap = log.lock().unwrap().clone();
            if snap.iter().any(|l| f(l)) {
                return;
            }
            assert!(tokio::time::Instant::now() < deadline, "等待设备指令超时：{snap:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// 等观看者收到满足条件的消息，返回期间收到的全部消息
    async fn wait_msg(rx: &mut mpsc::Receiver<Message>, within: Duration, f: impl Fn(&str) -> bool) -> Vec<String> {
        let deadline = tokio::time::Instant::now() + within;
        let mut got = Vec::new();
        loop {
            got.extend(drain(rx));
            if got.iter().any(|m| f(m)) {
                return got;
            }
            assert!(tokio::time::Instant::now() < deadline, "等待观看者消息超时：{got:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn typing_busy_ack_timeout_late_reply_and_session_over() {
        // ---- 1. 控制权：A 的事务进行中，B 的文字拿不到控制权 → 不粘贴，B 收到 busy；恢复由 A 完成
        let log = Arc::new(Mutex::new(Vec::new()));
        let (m, mut rxs) = setup(log.clone(), &["a", "b"], true, true).await;
        let mut ra = rxs.remove(0);
        let mut rb = rxs.remove(0);
        m.handle_text("a", r#"{"t":"touch","action":0,"id":-2,"x":1,"y":1,"w":10,"h":10}"#);
        drain(&mut ra);
        m.handle_text("a", r#"{"t":"clipboard","text":"A1","paste":true}"#);
        wait_msg_in(&log, TIMEOUT, |l| l.contains("A1")).await;
        m.handle_text("b", r#"{"t":"clipboard","text":"B1","paste":true}"#);
        let got = wait_msg(&mut rb, TIMEOUT, |m| m.contains("busy")).await;
        assert!(got.iter().any(|m| m.contains("\"by\":\"a\"")), "{got:?}");
        wait_msg_in(&log, TIMEOUT, |l| l.contains("\"paste\":false")).await;
        assert!(!log.lock().unwrap().iter().any(|l| l.contains("B1")), "拿不到控制权的文字不粘贴：{:?}", log.lock().unwrap());
        // A 松开并停手 3 秒后，B 再输入：B 自己成为控制者，照常粘贴并恢复
        m.handle_text("a", r#"{"t":"touch","action":1,"id":-2,"x":1,"y":1,"w":10,"h":10}"#);
        drain(&mut ra);
        tokio::time::sleep(Duration::from_millis(3500)).await;
        let before = log.lock().unwrap().len();
        m.handle_text("b", r#"{"t":"clipboard","text":"B2","paste":true}"#);
        wait_msg_in(&log, TIMEOUT, |l| l.contains("B2") && log.lock().unwrap().iter().position(|x| x == l) >= Some(before)).await;
        m.st.lock().unwrap().ctl = None;

        // ---- 2. 设备不确认写入：照常输入、照常恢复；恢复没有被确认 → 提示一次“没能恢复”
        let log = Arc::new(Mutex::new(Vec::new()));
        let (m, mut rxs) = setup(log.clone(), &["a"], true, false).await;
        let mut ra = rxs.remove(0);
        m.handle_text("a", r#"{"t":"clipboard","text":"hi","paste":true}"#);
        wait_msg_in(&log, TIMEOUT, |l| l.contains("\"paste\":false")).await;
        let got = wait_msg(&mut ra, TIMEOUT, |m| m.contains("notice")).await;
        let n = got.iter().filter(|m| either(m, "没能恢复手机剪贴板", "could not be restored")).count();
        assert_eq!(n, 1, "{got:?}");
        assert!(got.iter().all(|m| !m.contains("已同步")), "{got:?}");
        m.st.lock().unwrap().ctl = None;

        // ---- 3. 读取超时后设备才回复：不当成手机同步，不转发给观看者；2 秒后恢复正常
        let log = Arc::new(Mutex::new(Vec::new()));
        let (m, mut rxs) = setup(log.clone(), &["a"], false, true).await;
        let mut ra = rxs.remove(0);
        m.handle_text("a", r#"{"t":"clipboard","text":"x","paste":true}"#);
        let got = wait_msg(&mut ra, TIMEOUT, |m| m.contains("notice")).await;
        assert!(got.iter().any(|m| either(m, "无法读取手机剪贴板", "could not be read")), "{got:?}");
        m.on_device_clipboard("late-reply".into());
        assert!(drain(&mut ra).is_empty(), "迟到的读取回复不转发");
        tokio::time::sleep(Duration::from_millis(2200)).await;
        m.on_device_clipboard("copied-later".into());
        let got = drain(&mut ra);
        assert!(got.iter().any(|m| m.contains("copied-later")), "{got:?}");
        m.st.lock().unwrap().ctl = None;

        // ---- 4. 事务进行中会话结束：尽力把保存的内容写回（不等确认）；控制通道已经没了就提示观看者
        let log = Arc::new(Mutex::new(Vec::new()));
        let (m, mut rxs) = setup(log.clone(), &["a"], true, false).await;
        let mut ra = rxs.remove(0);
        m.handle_text("a", r#"{"t":"clipboard","text":"x","paste":true}"#);
        wait_msg_in(&log, TIMEOUT, |l| l.contains("\"paste\":true")).await;
        m.session_over_clipboard();
        wait_msg_in(&log, TIMEOUT, |l| l.contains("\"seq\":0") && l.contains("orig")).await;
        let got = drain(&mut ra);
        assert!(got.iter().all(|m| !m.contains("notice")), "控制通道还在时不提示：{got:?}");
        // 控制通道没了：提示
        // 控制通道没了：提示
        m.st.lock().unwrap().ctl = None;
        m.st.lock().unwrap().clip_saved = Some(Some("orig".into()));
        m.session_over_clipboard();
        let got = drain(&mut ra);
        assert!(got.iter().any(|m| either(m, "连接已断开，没能恢复手机剪贴板", "connection closed before the device clipboard could be restored")), "{got:?}");
    }

    /// 设备不回复剪贴板读取：连续输入三段，照常粘贴，提示只来一次
    async fn unreadable_clipboard_notices(en: bool) -> Vec<String> {
        let m = Arc::new(Mirror::new("abc", opts()));
        let (v, mut rx) = viewer("v1", "小王", false);
        let log = Arc::new(Mutex::new(Vec::new()));
        let (ctl_tx, ctl_rx) = mpsc::channel(CONTROL_QUEUE);
        {
            let mut st = m.st.lock().unwrap();
            st.ctl = Some(ctl_tx);
            st.viewers.push(v);
        }
        fake_device(m.clone(), ctl_rx, false, log.clone());
        for (i, text) in ["a", "b", "c"].into_iter().enumerate() {
            crate::i18n::REQUEST_EN.sync_scope(en, || m.handle_text("v1", &format!(r#"{{"t":"clipboard","text":"{text}","paste":true}}"#)));
            // 仅首次未知时发一次 get_clipboard；记为 Unavailable 后直接粘贴，不再重复等超时
            let want = if i == 0 { 2 } else { 1 };
            assert!(wait_log(want, &log).await, "第 {i} 段粘贴应发给设备");
            log.lock().unwrap().clear();
            // 等这一段结束（停顿 300 ms 后才会去恢复 / 提示）
            tokio::time::sleep(Duration::from_millis(450)).await;
        }
        let mut notices = Vec::new();
        for _ in 0..100 {
            notices.extend(drain(&mut rx));
            if !notices.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        m.st.lock().unwrap().ctl = None;
        notices
    }

    #[test]
    fn mirrors_registry() {
        let m = Mirrors::default();
        let a = m.get_or_create("abc", &opts());
        assert!(Arc::ptr_eq(&a, &m.get_or_create("abc", &opts())));
        assert!(m.is_current("abc", &a));
        let b = m.get_or_create("xyz", &opts());
        assert!(!m.is_current("abc", &b));
        // 不是当前实例：不删除
        m.remove("abc", &b);
        assert!(m.get("abc").is_some());
        m.remove("abc", &a);
        assert!(m.get("abc").is_none());
        assert_eq!(m.list().len(), 1);
        assert_eq!(a.summary()["serial"], "abc");
        assert_eq!(a.summary()["controller"], Value::Null);
    }
}
