//! iOS 远程控制子系统（与 Android 链路完全独立）。
//!
//! 设计见 `docs/ios/DESIGN.md`，协议见 `docs/ios/PROTOCOL.md`。
//!
//! 与主程序的接触面只有两处：
//! - `routes()`：在 `lib.rs` 的 `router()` 里 `merge` 进来（放在 `auth` 中间件之前，
//!   因此 iOS 接口自动继承跨站拦截、配对、令牌与 `manage` 权限）；
//! - `init()`：在 `start()` 里调用一次，准备数据目录并写出边车脚本。
//!
//! 其余状态全部在模块内的 `OnceLock` 里，**不占 `AppState` 的字段**——删掉本目录与上面
//! 两个调用即可完全回退，不影响任何 Android 代码。

pub mod agent;
pub mod backend;
pub mod client;
pub mod routes;
pub mod session;
pub mod sidecar;

use axum::Router;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::OnceLock;

/// 主程序的路由状态类型。
pub type Shared = std::sync::Arc<crate::AppState>;

/// 嵌入的边车脚本：每次启动写到 `<data>/ios/bridge.py`（与 scrcpy-server 同样的做法，
/// 这样发布包里不必额外带一个 .py 文件，出问题时又能直接在数据目录里看/改）。
pub const BRIDGE_PY: &str = include_str!("../../tools/ios/bridge.py");

pub struct Ios {
    /// `<data>/ios`
    pub data_dir: PathBuf,
    /// 边车后端（今天是 Python 边车，将来可换成纯 Rust 实现）
    pub backend: backend::Dyn,
    /// 每台设备的共享投屏会话
    pub sessions: std::sync::Arc<session::Sessions>,
    /// `/api/ios/setup` 正在安装中（避免并发装两遍）
    pub installing: AtomicBool,
}

static IOS: OnceLock<Ios> = OnceLock::new();

/// 准备 iOS 数据目录并写出边车脚本。幂等，可重复调用。
pub fn init(state: &Shared) -> &'static Ios {
    IOS.get_or_init(|| {
        let data_dir = state.cfg.data_dir.join("ios");
        let _ = std::fs::create_dir_all(&data_dir);
        let script = data_dir.join("bridge.py");
        // 内容随程序一起编译：总是重写，避免旧版本残留
        let _ = std::fs::write(&script, BRIDGE_PY);
        let backend: backend::Dyn = Box::new(sidecar::Sidecar::new(data_dir.clone(), script));
        Ios {
            data_dir,
            backend,
            sessions: std::sync::Arc::new(session::Sessions::default()),
            installing: AtomicBool::new(false),
        }
    })
}

/// 已初始化时取回子系统；`init()` 之前返回 `None`（handler 里按“不可用”处理）。
pub fn get() -> Option<&'static Ios> {
    IOS.get()
}

/// 子系统路由；由 `crate::router()` 合并。
pub fn routes() -> Router<Shared> {
    routes::router()
}

/// 场景说明：在 status 里告诉用户 iOS 为什么不可用。
pub fn unavailable_detail() -> String {
    tr!(
        "iOS 支持尚未初始化（服务未正常启动）",
        "iOS support is not initialized (the server did not start normally)"
    )
}
