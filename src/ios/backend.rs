//! iOS 后端的公共数据类型与抽象。
//!
//! 今天只有一个实现（`sidecar::Sidecar`，Python 边车）。之所以还留一层 trait，是因为
//! 「纯 Rust 实现 RSD 隧道 + RTP/RTCP + DTX HID」是明确的后续方向：换实现时只需要
//! 在 `mod.rs::init()` 里把 `Box::new(Sidecar…)` 换成 `Box::new(native::Native…)`，
//! `session.rs` 与 `routes.rs` 一行都不用动。
//!
//! trait 用「返回装箱 Future」而不是 `async fn`，是为了保持对象安全（能放进 `Box<dyn>`）。

use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;

/// 一台 iPhone / iPad。字段名与边车 JSON 一一对应（见 PROTOCOL.md 1.3）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IosDevice {
    pub udid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub product_type: String,
    #[serde(default)]
    pub ios_version: String,
    #[serde(default)]
    pub build: String,
    /// `usb` / `wifi`
    #[serde(default)]
    pub connection: String,
    /// 本机是否已与它配对（信任）
    #[serde(default)]
    pub paired: bool,
    /// 开发者模式：`null` 表示未知（iOS 16 以前没有这个概念）
    #[serde(default)]
    pub developer_mode: Option<bool>,
    /// 物理分辨率（点阵），串流前可能未知
    #[serde(default)]
    pub screen: Option<ScreenSize>,
}

impl IosDevice {
    /// 界面显示名：优先设备名，退化为型号，最后用 udid 尾段
    pub fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.trim().to_string();
        }
        if !self.model.trim().is_empty() {
            return self.model.clone();
        }
        self.udid.clone()
    }

    /// 这台设备现在能不能投屏；返回 `None` 表示可以，否则是给用户看的原因。
    pub fn blocked_reason(&self) -> Option<String> {
        if !self.paired {
            return Some(tr!(
                "这台 iPhone 还没信任本机：解锁手机，点“信任”",
                "This iPhone has not trusted this computer: unlock it and tap Trust"
            ));
        }
        match self.developer_mode {
            Some(false) => Some(tr!(
                "需要打开开发者模式：设置 → 隐私与安全性 → 开发者模式",
                "Developer Mode is off: Settings → Privacy & Security → Developer Mode"
            )),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct ScreenSize {
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

/// `start` 的结果。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SessionStart {
    pub session: String,
    #[serde(default)]
    pub udid: String,
    pub port: u16,
    #[serde(default)]
    pub transport: String,
}

/// 边车侧某个会话的状态。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SessionInfo {
    pub session: String,
    #[serde(default)]
    pub udid: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BridgeStatus {
    #[serde(default)]
    pub usbmuxd: bool,
    #[serde(default)]
    pub sessions: Vec<SessionInfo>,
}

/// 传输方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Auto,
    Usb,
    Wifi,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Usb => "usb",
            Self::Wifi => "wifi",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "usb" => Self::Usb,
            "wifi" => Self::Wifi,
            _ => Self::Auto,
        }
    }
}

/// 后端运行状态（`/api/ios/status` 用；**只读**，不会触发启动）。
#[derive(Debug, Clone)]
pub struct Runtime {
    /// absent / installing / starting / ready / failed
    pub state: &'static str,
    pub python: String,
    pub pymobiledevice3: String,
    /// 给人看的一句话（为什么不可用 / 正在做什么）
    pub detail: String,
}

impl Default for Runtime {
    fn default() -> Self {
        Self {
            state: "absent",
            python: String::new(),
            pymobiledevice3: String::new(),
            detail: tr!("尚未启动 iOS 组件", "The iOS component has not been started yet").to_string(),
        }
    }
}

/// 设备日志（syslog）事件：边车把行攒批发上来，这里原样广播给所有观看者。
#[derive(Debug, Clone)]
pub enum LogEvent {
    /// 某台设备的一批日志行；`dropped` 是这一批之前因为太快被丢掉的条数
    Lines { udid: String, lines: Vec<String>, dropped: u64 },
    /// 日志流结束（设备断开 / 服务不可用）
    End { udid: String, msg: String },
    /// 当前应用变了（springboard 提示，或另一个应用进程开始打日志）
    App { udid: String, app: serde_json::Value },
    /// 已安装的用户应用表（`exe` / `bundle` / `name`），给前端的下拉框用
    Apps { udid: String, apps: serde_json::Value },
}

/// 后端错误：`code` 给程序判断，`msg` 给人看（中文，来自边车或本模块）。
#[derive(Debug, Clone)]
pub struct IosError {
    pub code: String,
    pub msg: String,
}

impl IosError {
    pub fn new(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self { code: code.into(), msg: msg.into() }
    }

    /// 内部错误（不可恢复的解析/IO 问题）
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new("internal", msg)
    }

    /// 这个错误是不是「还没装/没起来」，界面据此显示安装按钮
    pub fn needs_install(&self) -> bool {
        self.code == "needs_install" || self.code == "no_python"
    }
}

impl std::fmt::Display for IosError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl From<String> for IosError {
    fn from(s: String) -> Self {
        Self::internal(s)
    }
}

pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, IosError>> + Send + 'a>>;

/// iOS 能力后端。所有耗时操作都要求调用方自己加超时（`sidecar` 内部也有）。
pub trait IosBackend: Send + Sync {
    /// 枚举当前可见的 iPhone（USB + 已配对的 Wi-Fi）
    fn list(&self) -> BackendFuture<'_, Vec<IosDevice>>;

    /// 为某台设备拉起串流会话，返回 ScreenStreamServer 的本地端口
    fn start(&self, udid: &str, transport: Transport) -> BackendFuture<'_, SessionStart>;

    /// 结束会话（幂等）
    fn stop(&self, session: &str) -> BackendFuture<'_, ()>;

    /// 边车与 usbmuxd 的健康状态
    fn status(&self) -> BackendFuture<'_, BridgeStatus>;

    /// 一次性写入 Wi-Fi 配对记录（需要 USB 在线）
    fn pair_wifi(&self, udid: &str) -> BackendFuture<'_, bool>;

    /// 服务端截图（PNG 字节）；尽力而为，失败返回 `no_screenshot`
    fn screenshot(&self, session: &str) -> BackendFuture<'_, Vec<u8>>;

    /// 当前状态。**纯读**：不启动边车（`/api/ios/status` 会被前端每几秒轮询一次）。
    fn runtime(&self) -> Runtime;

    /// 安装/修复运行时（边车实现：建 venv + pip；原生实现：空操作）。
    fn setup(&self) -> BackendFuture<'_, ()>;

    /// 开始订阅某台设备的 syslog（内部按引用计数：第一个订阅者才真正开启）
    fn log_start(&self, udid: &str) -> BackendFuture<'_, ()>;

    /// 取消订阅（最后一个订阅者离开时真正停止）
    fn log_stop(&self, udid: &str) -> BackendFuture<'_, ()>;

    /// 通过 DVT ProcessControl 启动应用并捕获 stdout/stderr（Unity C# / Lua / printf）注入日志流
    fn log_console(&self, udid: &str, bundle: &str, exe: &str) -> BackendFuture<'_, ()>;

    /// 通用边车 JSON 调用（供性能采样、文件管理等扩展能力使用）
    fn raw_call(&self, method: &str, params: serde_json::Value) -> BackendFuture<'_, serde_json::Value>;

    /// 广播通道：每台设备的日志行（与 Android 的 `/ws/logcat` 同一类数据）
    fn logs(&self) -> tokio::sync::broadcast::Receiver<LogEvent>;
}

/// 装箱后的后端，放进 `Ios`。
pub type Dyn = Box<dyn IosBackend>;
