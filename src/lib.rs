//! DroidBridge 核心：HTTP/WebSocket 服务、adb/scrcpy 会话、远程节点中转。
//! 命令行版（src/main.rs）与桌面版（src/bin/desktop.rs）共用。

#[macro_use]
pub mod i18n;
pub mod access;
pub mod adb;
pub mod agent;
pub mod apps;
pub mod control;
pub mod discovery;
pub mod files;
pub mod harmony;
pub mod hdc;
mod ios;
#[cfg(target_os = "macos")]
pub fn run_ios_main_loop() {
    ios::run_main_loop();
}
#[cfg(target_os = "macos")]
pub fn stop_ios_main_loop() {
    ios::stop_main_loop();
}
#[doc(hidden)]
pub use ios::setup::probe as ios_probe;
pub mod icon;
pub mod link;
pub mod logcat;
pub mod mcp;
pub mod mdns;
pub mod media;
pub mod mirror;
pub mod peers;
pub mod perf;
pub mod plugin_host;
pub mod plugins;
pub mod remote;
pub mod scrcpy;
pub mod update;
pub mod util;
pub mod wireless;

use axum::body::Bytes;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

const SCRCPY_SERVER: &[u8] = include_bytes!("../third_party/scrcpy-server");
const SCRCPY_VERSION_RAW: &str = include_str!("../third_party/scrcpy-version.txt");
const INDEX_HTML: &str = include_str!("../web/index.html");

/// 拆分出去的样式与脚本（路径, Content-Type, 内容）
pub(crate) const ASSETS: &[(&str, &str, &str)] = &[
    ("app.css", "text/css; charset=utf-8", include_str!("../web/app.css")),
    ("js/i18n.js", "text/javascript; charset=utf-8", include_str!("../web/js/i18n.js")),
    ("js/core.js", "text/javascript; charset=utf-8", include_str!("../web/js/core.js")),
    ("js/ui.js", "text/javascript; charset=utf-8", include_str!("../web/js/ui.js")),
    ("js/api.js", "text/javascript; charset=utf-8", include_str!("../web/js/api.js")),
    ("js/devices.js", "text/javascript; charset=utf-8", include_str!("../web/js/devices.js")),
    ("js/peers.js", "text/javascript; charset=utf-8", include_str!("../web/js/peers.js")),
    ("js/viewer.js", "text/javascript; charset=utf-8", include_str!("../web/js/viewer.js")),
    ("js/hotkeys.js", "text/javascript; charset=utf-8", include_str!("../web/js/hotkeys.js")),
    ("js/logcat.js", "text/javascript; charset=utf-8", include_str!("../web/js/logcat.js")),
    ("js/audio.js", "text/javascript; charset=utf-8", include_str!("../web/js/audio.js")),
    ("js/gallery.js", "text/javascript; charset=utf-8", include_str!("../web/js/gallery.js")),
    ("js/files.js", "text/javascript; charset=utf-8", include_str!("../web/js/files.js")),
    ("js/update.js", "text/javascript; charset=utf-8", include_str!("../web/js/update.js")),
    ("js/titlebar.js", "text/javascript; charset=utf-8", include_str!("../web/js/titlebar.js")),
    ("js/contextmenu.js", "text/javascript; charset=utf-8", include_str!("../web/js/contextmenu.js")),
    ("js/access.js", "text/javascript; charset=utf-8", include_str!("../web/js/access.js")),
    ("js/plugins.js", "text/javascript; charset=utf-8", include_str!("../web/js/plugins.js")),
    ("js/plugin-sources.js", "text/javascript; charset=utf-8", include_str!("../web/js/plugin-sources.js")),
];

async fn asset_root(Path(file): Path<String>, headers: HeaderMap) -> Response {
    asset(Path(file), headers).await
}

async fn asset_js(Path(file): Path<String>, headers: HeaderMap) -> Response {
    asset(Path(format!("js/{file}")), headers).await
}

/// 静态资源的 ETag：版本 + 构建指纹，内容不变时浏览器只做一次 304 校验
fn etag() -> &'static str {
    static TAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TAG.get_or_init(|| format!("\"{}-{}\"", env!("CARGO_PKG_VERSION"), remote::build_id()))
}

/// 请求带的 If-None-Match 是否命中当前 ETag
fn etag_matches(headers: &HeaderMap) -> bool {
    let tag = etag();
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').map(str::trim).any(|t| t == tag || t == "*" || t.strip_prefix("W/").is_some_and(|t| t == tag)))
}

/// 304：内容没变，body 为空
fn not_modified() -> Response {
    let mut h = HeaderMap::new();
    h.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    h.insert(header::ETAG, etag().parse().unwrap());
    (StatusCode::NOT_MODIFIED, h).into_response()
}

/// 静态资源：内容随程序一起编译，每次都用 no-cache 返回最新版本
async fn asset(Path(path): Path<String>, headers: HeaderMap) -> Response {
    let Some((_, ct, body)) = ASSETS.iter().find(|(p, _, _)| *p == path) else {
        return err(StatusCode::NOT_FOUND, "Not found");
    };
    if etag_matches(&headers) {
        return not_modified();
    }
    let mut h = HeaderMap::new();
    h.insert(header::CONTENT_TYPE, (*ct).parse().unwrap());
    h.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    h.insert(header::ETAG, etag().parse().unwrap());
    (h, *body).into_response()
}

pub fn scrcpy_version() -> &'static str {
    SCRCPY_VERSION_RAW.trim()
}

pub struct Config {
    pub bind: String,
    pub port: u16,
    pub https_port: u16,
    pub token: Option<String>,
    pub name: String,
    pub adb: PathBuf,
    pub data_dir: PathBuf,
    pub server_jar: PathBuf,
    /// 局域网自动发现
    pub discovery: bool,
    /// 命令行指定的媒体目录（优先于 settings.json 与默认值）
    pub media_dir: Option<PathBuf>,
    /// 局域网内任何人无需授权即可访问（旧版行为）
    pub open: bool,
    /// 额外允许的主机名（反向代理、自定义域名）
    pub allow_hosts: Vec<String>,
    /// 安全模式：不加载任何插件（仍可在管理界面看到列表）
    pub no_plugins: bool,
}

const HELP_ZH: &str = "DroidBridge — 安卓设备投屏与远程操作

用法: droidbridge [选项]

  --port <端口>         HTTP 端口（默认 8730）
  --https-port <端口>   HTTPS 端口（默认 8731，0 表示关闭；手机/其他电脑浏览器访问需用 HTTPS）
  --bind <地址>         监听地址（默认 0.0.0.0）
  --token <令牌>        固定访问令牌，可代替授权（供脚本、AI 客户端、旧版本使用）
  --open                局域网内任何人无需授权即可访问（不推荐）
  --allow-host <主机名> 允许通过该域名访问（反向代理时使用，可重复）
  --name <名称>         本机显示名称（默认计算机名）
  --adb <路径>          adb 可执行文件路径（默认自动查找）
  --hdc <路径>          hdc 可执行文件路径，用于鸿蒙设备（默认自动查找）
  --data <目录>         数据目录
  --media-dir <目录>    截图与录屏保存目录（默认 <data>/media）
  --lang <zh|en>        界面与提示语言（默认跟随系统）
  --no-discovery        不参与局域网自动发现
  --no-plugins          安全模式：不加载任何插件
  --mcp                 通过 stdio 接入 MCP（桌面版按需启动到托盘，服务版需已运行）
  -h, --help            显示帮助
";

const HELP_EN: &str = "DroidBridge — mirror and control Android devices

Usage: droidbridge [options]

  --port <port>         HTTP port (default 8730)
  --https-port <port>   HTTPS port (default 8731, 0 to disable; browsers on other devices need HTTPS)
  --bind <addr>         Listen address (default 0.0.0.0)
  --token <token>       Fixed access token, accepted instead of authorization (scripts, AI clients, older versions)
  --open                Anyone on the LAN may connect without authorization (not recommended)
  --allow-host <host>   Allow access through this host name (reverse proxies; repeatable)
  --name <name>         Display name of this computer (default: host name)
  --adb <path>          Path to adb (found automatically by default)
  --hdc <path>          Path to hdc for HarmonyOS devices (found automatically by default)
  --data <dir>          Data directory
  --media-dir <dir>     Where to save screenshots and recordings (default: <data>/media)
  --lang <zh|en>        UI and message language (default: system)
  --no-discovery        Do not take part in LAN discovery
  --no-plugins          Safe mode: load no plugins
  --mcp                 MCP over stdio (desktop starts in the tray on demand, server edition must be running)
  -h, --help            Show help
";

/// 命令行帮助（按当前语言）
pub fn help() -> &'static str {
    if i18n::is_en() { HELP_EN } else { HELP_ZH }
}

impl Config {
    /// 从命令行参数解析（不含程序名）。返回 Ok(None) 表示用户请求了帮助。
    pub fn from_args(args: impl IntoIterator<Item = String>) -> Result<Option<Config>, String> {
        let mut port = peers::DEFAULT_PORT;
        let mut https_port = peers::DEFAULT_PORT + 1;
        let mut bind = "0.0.0.0".to_string();
        let mut token = std::env::var("DROIDBRIDGE_TOKEN").ok().filter(|t| !t.is_empty());
        let mut name = None;
        let mut adb = None;
        let mut hdc = None;
        let mut data = None;
        let mut media_dir = None;
        let mut discovery = true;
        let mut open = false;
        let mut no_plugins = false;
        let mut allow_hosts = Vec::new();

        let args: Vec<String> = args.into_iter().collect();
        i18n::init_from_args(&args);
        let mut it = args.into_iter();
        while let Some(a) = it.next() {
            let mut val = |n: &str| it.next().ok_or_else(|| tr!("{n} 需要一个参数值", "{n} requires a value"));
            match a.as_str() {
                "--port" => port = val("--port")?.parse().map_err(|_| tr!("--port 无效", "Invalid --port"))?,
                "--https-port" => https_port = val("--https-port")?.parse().map_err(|_| tr!("--https-port 无效", "Invalid --https-port"))?,
                "--bind" => bind = val("--bind")?,
                "--token" => token = Some(val("--token")?).filter(|t| !t.is_empty()),
                "--name" => name = Some(val("--name")?),
                "--adb" => adb = Some(PathBuf::from(val("--adb")?)),
                "--hdc" => hdc = Some(PathBuf::from(val("--hdc")?)),
                "--data" => data = Some(PathBuf::from(val("--data")?)),
                "--media-dir" => media_dir = Some(PathBuf::from(val("--media-dir")?)),
                "--no-discovery" => discovery = false,
                "--no-plugins" => no_plugins = true,
                "--open" => open = true,
                "--allow-host" => allow_hosts.push(val("--allow-host")?),
                "--lang" => {
                    val("--lang")?;
                }
                "-h" | "--help" => return Ok(None),
                other => {
                    let help = help();
                    return Err(tr!("未知参数：{other}\n\n{help}", "Unknown option: {other}\n\n{help}"));
                }
            }
        }

        let data_dir = data.unwrap_or_else(default_data_dir);
        hdc::init(hdc, &data_dir);
        let name = name
            .or_else(|| std::env::var("COMPUTERNAME").ok())
            .or_else(|| std::env::var("HOSTNAME").ok())
            .or_else(util::hostname)
            .unwrap_or_else(|| tr!("本机", "This computer"));
        let discovery = discovery && bind != "127.0.0.1" && bind != "localhost";
        Ok(Some(Config {
            discovery,
            bind,
            port,
            https_port,
            token,
            name,
            adb: adb::find_adb(adb),
            server_jar: data_dir.join("scrcpy-server.jar"),
            data_dir,
            media_dir,
            open,
            allow_hosts,
            no_plugins,
        }))
    }
}

/// `--authorize <名称> [--data <目录>]`：在数据目录里授权一个客户端并输出 `TOKEN=<令牌>`。
/// 通过 SSH 安装时由安装方调用（能 SSH 登录即证明是这台电脑的主人）。返回 None 表示不是该命令。
pub fn authorize_cli(args: Vec<String>) -> Option<i32> {
    let i = args.iter().position(|a| a == "--authorize")?;
    let Some(name) = args.get(i + 1).filter(|n| !n.starts_with("--")) else {
        eprintln!("--authorize <name>");
        return Some(2);
    };
    let data = args.iter().position(|a| a == "--data").and_then(|j| args.get(j + 1)).map(PathBuf::from).unwrap_or_else(default_data_dir);
    if let Err(e) = std::fs::create_dir_all(&data) {
        eprintln!("{e}");
        return Some(1);
    }
    let token = access::Access::load(&data, vec![], &[]).issue(name, "SSH", "manage");
    println!("TOKEN={token}");
    Some(0)
}

/// 默认数据目录：Windows 为程序目录下 data（便携）；macOS 为 ~/Library/Application Support/DroidBridge；
/// 其他系统为 $XDG_DATA_HOME/droidbridge 或 ~/.local/share/droidbridge
pub fn default_data_dir() -> PathBuf {
    #[cfg(not(windows))]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if cfg!(target_os = "macos") {
            if let Some(h) = home {
                return h.join("Library/Application Support/DroidBridge");
            }
        } else if let Some(x) = std::env::var_os("XDG_DATA_HOME").filter(|x| !x.is_empty()) {
            return PathBuf::from(x).join("droidbridge");
        } else if let Some(h) = home {
            return h.join(".local/share/droidbridge");
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("data")))
        .unwrap_or_else(|| PathBuf::from("data"))
}

pub struct AppState {
    pub cfg: Config,
    pub peers: peers::PeerStore,
    pub jobs: std::sync::Mutex<HashMap<String, remote::Job>>,
    pub discovery: discovery::Discovery,
    pub wireless: wireless::Wireless,
    /// 无线设备 serial → ro.serialno
    pub uids: std::sync::Mutex<HashMap<String, String>>,
    /// 命令行 `--media-dir` 指定的媒体目录（优先）
    pub media_dir_override: Option<PathBuf>,
    /// AI Agent：设备状态与操作事件
    pub agent: agent::AgentState,
    /// 已授权的电脑与配对请求
    pub access: access::Access,
    /// 插件管理器
    pub plugins: plugins::Plugins,
    /// 共享投屏会话（同一台设备只有一个 scrcpy-server）
    pub mirrors: scrcpy::Mirrors,
    /// 各设备保存在磁盘上的日志记录
    pub logs: logcat::Hub,
    /// 跨网络连接（实验性）：本机发布与到各远程电脑的连接
    pub links: Arc<link::Manager>,
}

type Shared = Arc<AppState>;

pub struct Started {
    pub port: u16,
    pub https_port: u16,
    pub state: Arc<AppState>,
}

#[derive(Debug)]
pub enum StartError {
    /// HTTP 端口被占用
    AddrInUse(SocketAddr),
    Other(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::AddrInUse(a) => f.write_str(&tr!("端口 {a} 已被占用（可用 --port 修改）", "Port {a} is already in use (change it with --port)")),
            StartError::Other(s) => f.write_str(s),
        }
    }
}

/// 准备数据目录与 scrcpy-server，绑定端口并在后台启动 HTTP/HTTPS 服务。
pub async fn start(mut cfg: Config) -> Result<Started, StartError> {
    std::fs::create_dir_all(&cfg.data_dir)
        .map_err(|e| { let d = cfg.data_dir.display(); StartError::Other(tr!("无法创建数据目录 {d}：{e}", "Cannot create data directory {d}: {e}")) })?;
    std::fs::write(&cfg.server_jar, SCRCPY_SERVER)
        .map_err(|e| StartError::Other(tr!("无法写出 scrcpy-server：{e}", "Cannot write scrcpy-server: {e}")))?;

    let http_addr: SocketAddr = format!("{}:{}", cfg.bind, cfg.port)
        .parse()
        .map_err(|e| StartError::Other(tr!("监听地址无效：{e}", "Invalid listen address: {e}")))?;
    let listener = tokio::net::TcpListener::bind(http_addr).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            StartError::AddrInUse(http_addr)
        } else {
            StartError::Other(tr!("无法监听 {http_addr}：{e}", "Cannot listen on {http_addr}: {e}"))
        }
    })?;
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(cfg.port);
    mcp::write_server_info(&cfg, port);

    update::report_missing_tailcat(&cfg.data_dir);

    match adb::run(&cfg.adb, &["start-server"]).await {
        Ok(_) => tracing::info!("adb: {}", cfg.adb.display()),
        Err(e) => tracing::error!("adb unavailable: {e} (use --adb to set its path)"),
    }

    let media_dir_override = cfg.media_dir.clone();
    let plugins = plugins::Plugins::new(&cfg.data_dir);
    // 实际监听的端口（--port 0 时由系统分配）
    cfg.port = port;
    let state = Arc::new(AppState {
        peers: peers::PeerStore::load(cfg.data_dir.join("peers.json")),
        jobs: std::sync::Mutex::new(HashMap::new()),
        discovery: discovery::Discovery::new(),
        wireless: wireless::Wireless::load(cfg.data_dir.join("wireless.json")),
        uids: std::sync::Mutex::new(HashMap::new()),
        media_dir_override,
        agent: agent::AgentState::default(),
        access: access::Access::load(&cfg.data_dir, cfg.allow_hosts.clone(), std::slice::from_ref(&cfg.name)),
        plugins,
        mirrors: scrcpy::Mirrors::default(),
        logs: logcat::Hub::default(),
        links: Arc::new(link::Manager::new(Arc::new(link::Tailcat::default()))),
        cfg,
    });
    let app = router(state.clone());
    // 跨网络入口：tailcat 把其他网络的连接转到这里；从这里进来的请求来源不是回环地址，仍要经过授权检查
    let ingress = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|e| StartError::Other(tr!("无法监听跨网络入口端口：{e}", "Cannot listen on the cross-network ingress port: {e}")))?;
    state.links.set_ingress_port(ingress.local_addr().map_err(|e| StartError::Other(e.to_string()))?.port());
    let ingress_app = ingress_router(app.clone());
    tokio::spawn(async move {
        if let Err(e) = axum::serve(ingress, ingress_app.into_make_service_with_connect_info::<SocketAddr>()).await {
            tracing::error!("cross-network ingress stopped: {e}");
        }
    });
    if state.access.cross_network() {
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = st.links.start_publish(&st).await {
                tracing::warn!("cross-network publishing not started: {e}");
            }
        });
    }
    let st = state.clone();
    tokio::spawn(async move { st.links.restore(&st).await });
    if state.cfg.discovery {
        tokio::spawn(discovery::run(state.clone(), port));
    }
    tokio::spawn(wireless::keeper(state.clone()));
    ios::start(&state);
    tokio::spawn(logcat::keeper(state.clone()));
    // 插件管理器：扫描、启动、热重载与事件轮询
    tokio::spawn(plugins::run(state.clone()));
    tokio::spawn(plugins::sources_run(state.clone()));
    let cleanup_state = state.clone();
    tokio::spawn(async move { media::recover_parts_loop(cleanup_state).await; });

    let mut https_port = state.cfg.https_port;
    if https_port != 0 {
        match format!("{}:{}", state.cfg.bind, https_port).parse::<SocketAddr>() {
            Ok(https_addr) => {
                let app2 = app.clone();
                let data_dir = state.cfg.data_dir.clone();
                let name = state.cfg.name.clone();
                tokio::spawn(async move {
                    match tls_config(&data_dir, &util::local_ips(), &name).await {
                        Ok(tls) => {
                            if let Err(e) = axum_server::bind_rustls(https_addr, tls).serve(app2.into_make_service_with_connect_info::<SocketAddr>()).await {
                                tracing::error!("HTTPS server stopped: {e}");
                            }
                        }
                        Err(e) => tracing::error!("HTTPS setup failed: {e}"),
                    }
                });
            }
            Err(e) => {
                tracing::error!("Invalid HTTPS address: {e}");
                https_port = 0;
            }
        }
    }

    use axum::serve::ListenerExt;
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await {
            tracing::error!("HTTP server stopped: {e}");
        }
    });

    Ok(Started { port, https_port, state })
}

/// 桌面版注册的“显示窗口”回调：再次启动 DroidBridge 时，由新进程请求已在运行的那个显示窗口
static SHOW_HOOK: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

/// 桌面版调用：注册显示窗口的回调（只能注册一次）
pub fn set_show_hook(f: impl Fn() + Send + Sync + 'static) {
    let _ = SHOW_HOOK.set(Box::new(f));
}

/// 请求本机已在运行的 DroidBridge 桌面版显示窗口；对方是服务版或旧版本时返回 false
pub async fn request_show(addr: &str, token: Option<&str>) -> bool {
    match peers::http_request_token(addr, "POST", "/api/app/show", token, b"{}", std::time::Duration::from_secs(3)).await {
        Ok((200, body)) => serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| v.get("shown").and_then(|s| s.as_bool())).unwrap_or(false),
        _ => false,
    }
}

/// 显示桌面版窗口（只接受本机请求）
async fn app_show(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Response {
    if !st.access.is_local_ip(addr.ip()) {
        return err(StatusCode::FORBIDDEN, tr!("仅本机可执行此操作", "Only local requests can do this"));
    }
    match SHOW_HOOK.get() {
        Some(f) => {
            f();
            Json(json!({"shown": true})).into_response()
        }
        None => Json(json!({"shown": false})).into_response(),
    }
}

fn router(state: Shared) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/{file}", get(asset_root))
        .route("/js/{file}", get(asset_js))
        .route("/api/info", get(info))
        .route("/api/devices", get(devices))
        .route("/api/mirrors", get(mirrors_list))
        .route("/api/presence", get(presence))
        .route("/api/app/show", post(app_show))
        .route("/api/peers", get(list_peers).post(add_peer))
        .route("/api/peers/{id}", put(edit_peer).delete(remove_peer))
        .route("/api/peers/pair", post(peer_pair_start))
        .route("/api/peers/pair/{id}", get(peer_pair_status).delete(peer_pair_cancel))
        .route("/api/pair/request", post(pair_request))
        .route("/api/pair/request/{id}", get(pair_poll).delete(pair_cancel))
        .route("/api/pair/pending", get(pair_pending))
        .route("/api/pair/pending/{id}", post(pair_decide))
        .route("/api/pair/invite", post(pair_invite))
        .route("/api/pair/invite/{code}", axum::routing::delete(pair_invite_cancel))
        .route("/api/pair/redeem", post(pair_redeem))
        .route("/api/me", get(me))
        .route("/api/clients", get(clients_list).post(clients_issue))
        .route("/api/clients/{id}", axum::routing::delete(clients_revoke).patch(clients_patch))
        .route("/api/access", get(access_get).put(access_put))
        .route("/api/install", post(install_start))
        .route("/api/peers/{id}/update", post(peer_update))
        .route("/api/peers/link", post(peer_link_add))
        .route("/api/peers/{id}/link/retry", post(peer_link_retry))
        .route("/api/link", get(link_get).put(link_put))
        .route("/api/link/restart", post(link_restart))
        .route("/api/node", get(node_info))
        .route("/api/install/{id}", get(install_status))
        .route("/api/ssh/keys", get(ssh_keys))
        .route("/api/discovered", get(discovered))
        .route("/api/adb/connect", post(adb_connect))
        .route("/api/adb/pair", post(adb_pair))
        .route("/api/adb/disconnect", post(adb_disconnect))
        .route("/api/adb/tcpip", post(adb_tcpip))
        .route("/api/adb/qr", post(adb_qr_start))
        .route("/api/adb/qr/{id}", get(adb_qr_status).delete(adb_qr_cancel))
        .route("/api/push", post(push_file).layer(DefaultBodyLimit::max(peers::PUSH_MAX as usize)))
        .route("/api/media", get(media::media_list_handler))
        .route("/api/media/shot", post(media::media_shot_handler).layer(DefaultBodyLimit::max(64usize << 20)))
        .route("/api/media/file/{name}", get(media::media_file_handler))
        .route("/api/media/rec/start", post(media::media_rec_start_handler))
        .route("/api/media/rec/{id}/finish", post(media::media_rec_finish_handler))
        .route("/api/media/rec/{id}", axum::routing::post(media::media_rec_chunk_handler).delete(media::media_rec_abort_handler).layer(DefaultBodyLimit::max(64usize << 20)))
        .route("/api/media/{name}", axum::routing::delete(media::media_delete_handler))
        .route("/api/media/reveal", post(media::media_reveal_handler))
        .route("/api/media/copy", post(media::media_copy_handler))
        .route("/api/media/delete", post(media::media_delete_many_handler))
        .route("/api/update/check", get(update_check))
        .route("/api/update/apply", post(update_apply))
        .route("/api/settings", axum::routing::get(media::settings_get_handler).put(media::settings_put_handler))
        .route("/api/device-settings", get(media::device_quality_get_handler))
        .route("/api/device-settings/{id}", put(media::device_quality_put_handler))
        .route("/ws/stream", get(ws_stream))
        .route("/ws/logcat", get(ws_logcat))
        .route("/ws/perf", get(ws_perf))
        .route("/mcp", post(mcp::handle).get(mcp::handle_get).delete(mcp::handle_get))
        .route("/api/agent/exec", post(agent_exec))
        .route("/api/ios/setup", post(ios_setup).layer(DefaultBodyLimit::max(24 << 20)))
        .route("/api/files/list", post(files_list))
        .route("/api/files/mkdir", post(files_mkdir))
        .route("/api/files/rename", post(files_rename))
        .route("/api/files/delete", post(files_delete))
        .route("/api/files/appdir", post(files_appdir))
        .route("/api/files/save", post(files_save))
        .route("/api/files/text", post(files_text))
        .route("/api/files/pickdir", post(files_pickdir))
        .route("/api/files/reveal", post(files_reveal))
        .route("/api/files/upload", post(files_upload).layer(DefaultBodyLimit::max(peers::UPLOAD_MAX as usize)))
        .route("/api/files/download", get(files_download))
        .route("/api/logs/export", get(logs_export))
        .route("/api/files/preview", get(files_preview))
        .route("/api/files/install", post(files_install))
        .route("/api/harmony/install", post(harmony_install_start))
        .route("/api/harmony/install/{job}", get(harmony_install_stage))
        .route("/api/agent/pause", post(agent_pause))
        .route("/api/apps", post(apps_list))
        .route("/api/apps/foreground", post(apps_foreground))
        .route("/api/volume", get(volume_get).post(volume_set))
        .route("/api/apps/action", post(apps_action))
        .route("/api/plugins", get(plugins::plugins_get))
        .route("/api/plugins/manage", post(plugins::plugins_manage))
        .route("/api/plugins/sources", get(plugins::sources_get).post(plugins::sources_post))
        .route("/api/plugins/contrib", get(plugins::plugins_contrib))
        .route("/api/plugins/invoke", post(plugins::plugins_invoke))
        .route("/api/plugins/panel", post(plugins::plugins_panel))
        .route("/api/plugins/metrics", get(plugins::plugins_metrics))
        .route("/api/plugins/web", post(plugins::plugins_web))
        .route("/api/plugins/dialog", post(plugins::plugins_dialog))
        .route("/api/plugins/upload", post(plugins::plugins_upload).layer(DefaultBodyLimit::max(peers::UPLOAD_MAX as usize)))
        .route("/api/plugins/devop", post(plugins::plugins_devop).layer(DefaultBodyLimit::max(peers::UPLOAD_MAX as usize)))
        .route("/api/plugins/console", get(plugins::plugins_console))
        .route("/api/plugins/mcp", get(plugins::plugins_mcp_list))
        .route("/ws/plugins", get(plugins::plugins_ws))
        .route("/plugin-web/sdk.js", get(plugins::plugin_web_sdk))
        .route("/plugin-web/{id}/{*path}", get(plugins::plugin_web_file))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

/// 跨网络入口上的服务：与主服务相同的路由，但请求的来源一律记为 INGRESS_IP（不是本机）
pub fn ingress_router(app: Router) -> Router {
    app.layer(middleware::map_request(|mut req: Request| async move {
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(link::INGRESS_IP, 0)));
        req
    }))
}

/// 检查某地址上是否已经运行着 DroidBridge
pub async fn probe(addr: &str) -> bool {
    match peers::http_get(addr, "/api/info").await {
        Ok((_, body)) => serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v.get("app").and_then(|a| a.as_str()).map(|a| a == "droidbridge"))
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// 自签名证书：首次启动生成并保存到 data 目录
async fn tls_config(
    data_dir: &std::path::Path,
    ips: &[String],
    name: &str,
) -> Result<axum_server::tls_rustls::RustlsConfig, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert_p = data_dir.join("cert.pem");
    let key_p = data_dir.join("key.pem");
    if !cert_p.exists() || !key_p.exists() {
        let mut sans = vec!["localhost".to_string(), "127.0.0.1".to_string(), name.to_string()];
        sans.extend(ips.iter().cloned());
        let ck = rcgen::generate_simple_self_signed(sans).map_err(|e| e.to_string())?;
        std::fs::write(&cert_p, ck.cert.pem()).map_err(|e| e.to_string())?;
        std::fs::write(&key_p, ck.signing_key.serialize_pem()).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&key_p, std::fs::Permissions::from_mode(0o600));
        }
    }
    axum_server::tls_rustls::RustlsConfig::from_pem_file(&cert_p, &key_p)
        .await
        .map_err(|e| e.to_string())
}

fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({"error": msg.into()}))).into_response()
}

/// 带错误码的错误响应（界面据此区分“需要授权”“需要管理权限”等情况）
fn err_code(code: StatusCode, msg: impl Into<String>, ecode: &str) -> Response {
    (code, Json(json!({"error": msg.into(), "code": ecode}))).into_response()
}

/// 管理类操作需要管理权限：本机、--token，或配对时给了 manage 的授权
fn require_manage(ident: &Option<axum::Extension<access::Ident>>) -> Result<(), Response> {
    if ident.as_ref().is_some_and(|e| e.0.manage) {
        return Ok(());
    }
    Err(err_code(StatusCode::FORBIDDEN, tr!("需要这台电脑的管理权限", "Management permission on this computer is required"), "manage_required"))
}

/// 把远程电脑的回复转给浏览器。对方的 401 表示“对方未授权本机 / 令牌失效”，
/// 不能原样转发：浏览器会当成本机要令牌而反复弹出口令框。
pub(crate) fn peer_reply(code: u16, content_type: String, body: Vec<u8>) -> Response {
    if code == 401 {
        // 对方的错误码（local_only / token_invalid …）原样带给界面，方便提示正确的原因
        let peer_code = serde_json::from_slice::<serde_json::Value>(&body).ok().and_then(|v| v.get("code").and_then(|c| c.as_str()).map(String::from));
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": tr!("对方电脑尚未授权本机（或令牌错误）", "Not authorized by the remote computer (or wrong token)"),
                "code": "peer_unauthorized",
                "peer_code": peer_code,
            })),
        )
            .into_response();
    }
    (StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY), [(header::CONTENT_TYPE, content_type)], body).into_response()
}

/// 中间件：按请求语言（?lang=、X-Lang、Accept-Language）输出提示，并校验访问令牌
async fn auth(State(st): State<Shared>, req: Request, next: Next) -> Response {
    let q = util::parse_query(req.uri().query());
    let lang_en = q
        .get("lang")
        .filter(|l| !l.is_empty())
        .map(|l| !l.to_ascii_lowercase().starts_with("zh"))
        .or_else(|| i18n::from_headers(req.headers()))
        .unwrap_or_else(i18n::is_en);
    i18n::REQUEST_EN.scope(lang_en, auth_inner(st, req, next)).await
}

/// 不需要授权的接口：页面与静态资源、基本信息、发起配对、兑换邀请码
fn is_public(path: &str) -> bool {
    !(path.starts_with("/api/") || path.starts_with("/ws/") || path == "/mcp")
        || path == "/api/info"
        || path.starts_with("/api/pair/request")
        || path == "/api/pair/redeem"
}

async fn auth_inner(st: Shared, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let is_api = path.starts_with("/api/") || path.starts_with("/ws/") || path == "/mcp";
    let headers = req.headers();
    // 1. 浏览器里其他网站发来的请求一律拒绝（跨站请求、WebSocket 劫持）
    if is_api && !st.access.origin_ok(headers) {
        tracing::warn!("blocked cross-site request: {path} (Origin: {:?})", headers.get(header::ORIGIN));
        return err(StatusCode::FORBIDDEN, tr!("已拦截来自其他网站的请求", "Blocked a request from another website"));
    }
    if !is_api {
        return next.run(req).await;
    }
    let q = util::parse_query(req.uri().query());
    let peer_ip = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    let ip_s = peer_ip.map(client_ip).unwrap_or_default();
    let local = is_local_request(&st, headers, peer_ip, &q);
    // 2. 仅本机模式：其他电脑 / 浏览器一律拒绝，即使带着有效令牌；配对与邀请码兑换也不例外
    //    （--open 明确要求局域网开放，优先于保存的模式）
    if st.access.mode() == access::Mode::Local && !st.cfg.open && !local && path != "/api/info" {
        return err_code(StatusCode::FORBIDDEN, tr!("这台电脑只允许本机访问", "This computer only accepts local access"), "local_only");
    }
    if is_public(&path) {
        return next.run(req).await;
    }
    // 3. 带有效令牌：启动参数 --token（管理权限），或配对得到的专属令牌
    let mut token_invalid = false;
    if let Some(given) = access::token_from(headers, &q) {
        let global = st.cfg.token.as_deref().is_some_and(|t| access::token_matches(&given, t));
        if global {
            let ident = if local {
                local_ident(&st)
            } else {
                access::Ident { key: format!("ip:{ip_s}"), name: ip_s.clone(), addr: ip_s.clone(), manage: true }
            };
            return run_as(&st, ident, req, next).await;
        }
        match st.access.verify(&given) {
            Some(id) => {
                let (name, role) = st.access.client_info(&id).unwrap_or_else(|| (ip_s.clone(), "use".into()));
                let ident = access::Ident { name, key: format!("c:{id}"), addr: ip_s.clone(), manage: role == "manage" };
                return run_as(&st, ident, req, next).await;
            }
            None => token_invalid = true,
        }
    }
    // 4. 本机访问（经反向代理转发的除外；设置了 --token 时本机也需要令牌），或局域网开放：
    //    不需要令牌，但 Host 必须可信（防 DNS 重绑定）
    if local || is_open(&st) {
        if !st.access.local_host_ok(headers) {
            let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
            tracing::warn!("blocked request with untrusted Host: {host} {path}");
            return err(StatusCode::FORBIDDEN, tr!("不允许通过 {host} 访问（可用 --allow-host 允许）", "Access through {host} is not allowed (allow it with --allow-host)"));
        }
        let ident = if local {
            local_ident(&st)
        } else {
            access::Ident { key: format!("ip:{ip_s}"), name: ip_s.clone(), addr: ip_s, manage: false }
        };
        return run_as(&st, ident, req, next).await;
    }
    let code = if token_invalid { "token_invalid" } else { "unauthorized" };
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": tr!("需要对方授权才能访问", "Authorization required"), "pair": true, "code": code})),
    )
        .into_response()
}

fn local_ident(st: &AppState) -> access::Ident {
    access::Ident { key: "local".into(), name: st.cfg.name.clone(), addr: String::new(), manage: true }
}

/// 记下这次访问是谁发起的（“谁连着这台电脑”），并把身份交给后面的处理函数
async fn run_as(st: &AppState, ident: access::Ident, mut req: Request, next: Next) -> Response {
    st.access.touch(&ident);
    req.extensions_mut().insert(ident);
    next.run(req).await
}

/// 谁连着这台电脑：最近 15 秒内访问过的电脑 / 浏览器，以及正在投屏的人。
/// `you` 标出发起这次查询的连接者自己。
pub fn presence_json(st: &AppState, me: Option<&str>) -> serde_json::Value {
    use std::collections::BTreeMap;
    let mut by: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    let entry = |by: &mut BTreeMap<String, serde_json::Value>, key: &str, name: &str, addr: &str, ago: u64| {
        by.entry(key.to_string()).or_insert_with(|| json!({"key": key, "name": name, "addr": addr, "ago": ago, "you": Some(key) == me, "views": []}));
    };
    for (i, ago) in st.access.recent(std::time::Duration::from_secs(15)) {
        entry(&mut by, &i.key, &i.name, &i.addr, ago);
    }
    for m in st.mirrors.list() {
        for v in m.views() {
            let key = v["ident"].as_str().unwrap_or("").to_string();
            if key.is_empty() {
                continue;
            }
            entry(&mut by, &key, v["ident_name"].as_str().unwrap_or(""), v["addr"].as_str().unwrap_or(""), 0);
            if let Some(e) = by.get_mut(&key) {
                e["ago"] = json!(0);
                if let Some(a) = e["views"].as_array_mut() {
                    a.push(json!({"serial": m.serial, "who": v["who"], "controlling": v["controlling"]}));
                }
            }
        }
    }
    let mut list: Vec<serde_json::Value> = by.into_values().collect();
    list.sort_by_key(|e| (e["you"].as_bool() != Some(true), e["name"].as_str().unwrap_or("").to_lowercase()));
    json!({"list": list})
}

async fn presence(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Query(q): Query<HashMap<String, String>>) -> Response {
    let me = ident.map(|e| e.0.key);
    let st2 = st.clone();
    local_or_peer(&st, &q, "GET", "/api/presence", b"", || async move { Ok(presence_json(&st2, me.as_deref())) }).await
}

/// 是不是“本机请求”（与 auth 中间件里的判断一致）：来源 IP 是本机、没有经过反向代理
/// （无 X-Forwarded-For / Forwarded）；设置了 `--token` 时，本机还要带上全局令牌。
/// 插件管理这类操作只允许本机请求。
pub fn is_local_request(st: &AppState, headers: &HeaderMap, ip: Option<std::net::IpAddr>, q: &HashMap<String, String>) -> bool {
    let forwarded = headers.contains_key("x-forwarded-for") || headers.contains_key(header::FORWARDED);
    if forwarded || !ip.is_some_and(|ip| st.access.is_local_ip(ip)) {
        return false;
    }
    match st.cfg.token.as_deref() {
        None => true,
        Some(expected) => access::token_from(headers, q).is_some_and(|t| access::token_matches(&t, expected)),
    }
}

async fn index(headers: HeaderMap) -> Response {
    if etag_matches(&headers) {
        return not_modified();
    }
    let mut h = HeaderMap::new();
    h.insert(header::CACHE_CONTROL, "no-cache".parse().unwrap());
    h.insert(header::ETAG, etag().parse().unwrap());
    (h, Html(INDEX_HTML)).into_response()
}

async fn info(State(st): State<Shared>, req: Request) -> Json<serde_json::Value> {
    let q = util::parse_query(req.uri().query());
    info_json(&st, &req, &q)
}

fn info_json(st: &AppState, req: &Request, q: &HashMap<String, String>) -> Json<serde_json::Value> {
    let headers = req.headers();
    let peer_ip = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    let has_valid_token = access::token_from(headers, q).is_some_and(|given| {
        st.cfg.token.as_deref().is_some_and(|t| access::token_matches(&given, t)) || st.access.verify(&given).is_some()
    });
    let local = is_local_request(st, headers, peer_ip, q);
    let show_ips = local || is_open(st) || has_valid_token;
    let mut v = json!({
        "app": "droidbridge",
        "name": st.cfg.name,
        "version": env!("CARGO_PKG_VERSION"),
        "build": remote::build_id(),
        "official": remote::OFFICIAL,
        "os": std::env::consts::OS,
        "lang": i18n::code(),
        "scrcpy": scrcpy_version(),
        "auth": !is_open(st) || st.cfg.token.is_some(),
        // --open 时对外报告实际生效的模式
        "mode": if st.cfg.open { "open" } else { st.access.mode().as_str() },
        "pairing": true,
        "ips": if show_ips { util::local_ips() } else { Vec::<String>::new() },
        "port": st.cfg.port,
        "https_port": st.cfg.https_port,
    });
    if local {
        if let Some(mut spec) = mcp::local_stdio_spec(&st.cfg.data_dir, st.cfg.port) {
            spec["auto_start"] = json!(SHOW_HOOK.get().is_some());
            v["mcp_stdio"] = spec;
        }
    }
    Json(v)
}

fn remote_id(q: &HashMap<String, String>) -> Option<&str> {
    q.get("peer").map(String::as_str).filter(|p| !p.is_empty() && *p != "local")
}

/// 按 id 取远程电脑，不存在时返回 404
pub(crate) async fn peer_or_404(st: &AppState, id: &str) -> Result<peers::Peer, Response> {
    st.peers.get(id).await.ok_or_else(|| err(StatusCode::NOT_FOUND, tr!("远程电脑不存在", "Remote computer not found")))
}

async fn devices(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    match remote_id(&q) {
        None => match local_devices(&st).await {
            Ok(list) => Json(list).into_response(),
            Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
        },
        Some(id) => {
            let peer = match peer_or_404(&st, id).await {
                Ok(p) => p,
                Err(r) => return r,
            };
            match peers::get_json(&peer, "/api/devices").await {
                Ok(v) => Json(v).into_response(),
                Err(e) => err(StatusCode::BAD_GATEWAY, e),
            }
        }
    }
}

async fn list_peers(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>) -> Json<Vec<peers::PeerPublic>> {
    let manage = ident.as_ref().is_some_and(|e| e.0.manage);
    let mut list = st.peers.list().await;
    for p in list.iter_mut() {
        if st.peers.get(&p.id).await.is_some_and(|p| p.link.is_some()) {
            p.link = st.links.forward_json(&p.id, manage).await.map(|j| peers::LinkInfo {
                kind: "tailcat",
                state: j["state"].as_str().unwrap_or("").to_string(),
                error: j["error"].as_str().map(String::from),
                address: j["address"].as_str().map(String::from),
                // direct / relay / unknown
                path: j["path"].as_str().unwrap_or("unknown").to_string(),
                relay_limits: j["relay_limits"].as_array().and_then(|a| a.iter().map(|v| v.as_u64()).collect::<Option<Vec<u64>>>()).map(|v| v.iter().map(|x| *x as u32).collect()),
            });
        }
    }
    Json(list)
}

/// 本机（或 ?peer= 指定的远程电脑）当前所有共享投屏会话的概况，供侧栏显示
async fn mirrors_list(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let st2 = st.clone();
    local_or_peer(&st, &q, "GET", "/api/mirrors", b"", || async move { Ok(scrcpy::mirrors_json(&st2)) }).await
}

#[derive(Deserialize)]
struct NewPeer {
    #[serde(default)]
    name: String,
    #[serde(default)]
    addr: String,
    #[serde(default)]
    token: Option<String>,
    /// 对方的跨网络地址（tailcat）：有值时本机启动 tailcat forward，把 addr 设为本机的转发端口
    #[serde(default)]
    link: Option<String>,
}

/// 用跨网络地址添加（或修改）远程电脑：先建立到对方的连接，再按现有方式校验并保存。
/// 返回 {id, name, addr, need_pair}；need_pair 表示对方需要批准本机
pub async fn save_link_peer(st: &AppState, id: Option<String>, address: &str, name: &str, token: Option<String>) -> Result<serde_json::Value, String> {
    let address = address.trim();
    if !link::valid_address(address) {
        return Err(tr!("跨网络地址格式不正确", "Invalid cross-network address"));
    }
    let id = match &id {
        Some(id) => id.clone(),
        None => format!("p{:08x}", util::random_scid()),
    };
    // 先把记录写进去（还没有令牌）：连接进程按记录管理，重启后自动重建
    let old = st.peers.get(&id).await;
    if old.is_none() {
        let peer = peers::Peer { id: id.clone(), name: name.trim().to_string(), addr: String::new(), token: None, ssh: None, link: Some(address.to_string()) };
        st.peers.upsert(peer).await?;
    } else if old.as_ref().and_then(|p| p.link.as_deref()) != Some(address) {
        let mut peer = old.clone().unwrap();
        peer.link = Some(address.to_string());
        st.peers.update(peer).await?;
    }
    async fn rollback(st: &AppState, id: &str, old: Option<peers::Peer>) {
        st.links.remove_forward(id).await;
        match old {
            None => {
                let _ = st.peers.remove(id).await;
            }
            Some(prev) => {
                let _ = st.peers.update(prev.clone()).await;
                if let Some(prev_link) = prev.link.as_deref() {
                    let _ = st.links.start_forward(st, id, prev_link).await;
                }
            }
        }
    }
    let port = match st.links.start_forward(st, &id, address).await {
        Ok(p) => p,
        Err(e) => {
            rollback(st, &id, old).await;
            return Err(e);
        }
    };
    let addr = format!("127.0.0.1:{port}");
    let mut peer = match st.peers.get(&id).await {
        Some(p) => p,
        None => {
            rollback(st, &id, old).await;
            return Err(tr!("远程电脑不存在", "Remote computer not found"));
        }
    };
    peer.name = if name.trim().is_empty() { peer.name.clone() } else { name.trim().to_string() };
    peer.addr = addr.clone();
    peer.token = token.clone().filter(|t| !t.is_empty()).or_else(|| peer.token.clone());
    // 刚建立的连接可能还在握手（经中继要一两秒）：最多试 4 次
    let mut info = serde_json::Value::Null;
    for attempt in 0..4 {
        match peers::get_json(&peer, "/api/info").await {
            Ok(v) => {
                info = v;
                break;
            }
            Err(e) if attempt == 3 => {
                rollback(st, &id, old).await;
                return Err(tr!("无法通过跨网络地址访问对方：{e}", "Cannot reach the other side through the cross-network address: {e}"));
            }
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(1500)).await,
        }
    }
    if info.get("app").and_then(|v| v.as_str()) != Some("droidbridge") {
        rollback(st, &id, old).await;
        return Err(tr!("对方不是 DroidBridge", "The other side is not DroidBridge"));
    }
    let (code, _) = match peers::forward(&peer, "GET", "/api/devices", b"", std::time::Duration::from_secs(10)).await {
        Ok(r) => r,
        Err(e) => {
            rollback(st, &id, old).await;
            return Err(e);
        }
    };
    if peer.name.is_empty() {
        peer.name = info.get("name").and_then(|v| v.as_str()).unwrap_or(&peer.addr).to_string();
    }
    st.peers.update(peer.clone()).await?;
    let need_pair = code == 401;
    Ok(json!({"id": peer.id, "name": peer.name, "addr": peer.addr, "need_pair": need_pair}))
}

/// 校验对端（确认是 DroidBridge、令牌正确）并保存。id 为 None 时新增（同地址则覆盖），否则编辑；
/// 编辑时令牌留空表示保持原令牌。名称为空时使用对端的计算机名。
pub async fn save_peer(
    st: &AppState,
    id: Option<String>,
    addr: &str,
    name: &str,
    token: Option<String>,
) -> Result<serde_json::Value, String> {
    let addr = peers::normalize_addr(addr)?;
    let token = token.filter(|t| !t.is_empty());
    let mut peer = match &id {
        Some(id) => {
            let old = st.peers.get(id).await.ok_or_else(|| tr!("远程电脑不存在", "Remote computer not found"))?;
            peers::Peer { id: id.clone(), name: name.trim().to_string(), addr, token: token.or(old.token), ssh: old.ssh, link: old.link }
        }
        None => {
            // 同一地址已在列表中（如重新安装、更新）：沿用原来的 id、名称和令牌，已打开的投屏不受影响
            let old_id = st.peers.list().await.into_iter().find(|p| p.addr == addr).map(|p| p.id);
            let old = match old_id { Some(i) => st.peers.get(&i).await, None => None };
            peers::Peer {
                id: old.as_ref().map(|p| p.id.clone()).unwrap_or_else(|| format!("p{:08x}", util::random_scid())),
                name: Some(name.trim()).filter(|n| !n.is_empty()).or(old.as_ref().map(|p| p.name.as_str())).unwrap_or("").to_string(),
                addr,
                token: token.or_else(|| old.as_ref().and_then(|p| p.token.clone())),
                ssh: None,
                link: None,
            }
        }
    };
    let info = peers::get_json(&peer, "/api/info")
        .await
        .map_err(|e| { let a = &peer.addr; tr!("无法访问 {a}：{e}", "Cannot reach {a}: {e}") })?;
    if info.get("app").and_then(|v| v.as_str()) != Some("droidbridge") {
        return Err(tr!("对端不是 DroidBridge", "The other side is not DroidBridge"));
    }
    let (code, _) = peers::forward(&peer, "GET", "/api/devices", b"", std::time::Duration::from_secs(10)).await?;
    // 只确认对方接受本机的令牌；对方 adb 暂时不可用等问题不影响添加
    if code == 401 {
        return Err(if info.get("pairing").and_then(|v| v.as_bool()) == Some(true) {
            need_pair_msg()
        } else {
            tr!("对方电脑尚未授权本机（或令牌错误）", "Not authorized by the remote computer (or wrong token)")
        });
    }
    if peer.name.is_empty() {
        peer.name = info.get("name").and_then(|v| v.as_str()).unwrap_or(&peer.addr).to_string();
    }
    if id.is_some() {
        st.peers.update(peer.clone()).await?;
    } else {
        st.peers.upsert(peer.clone()).await?;
    }
    Ok(json!({"id": peer.id, "name": peer.name, "addr": peer.addr}))
}

/// 对方需要授权（save_peer 返回此错误时，界面改为发起授权请求）
pub fn need_pair_msg() -> String {
    tr!("需要对方电脑授权本机", "This computer needs to be authorized by the remote computer")
}

fn save_peer_reply(r: Result<serde_json::Value, String>) -> Response {
    match r {
        Ok(v) => Json(v).into_response(),
        Err(e) if e == need_pair_msg() => (StatusCode::FORBIDDEN, Json(json!({"error": e, "need_pair": true, "code": "need_pair"}))).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e),
    }
}

async fn add_peer(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Json(np): Json<NewPeer>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    if let Some(link) = np.link.as_deref().filter(|l| !l.trim().is_empty()) {
        return save_peer_reply(save_link_peer(&st, None, link, &np.name, np.token).await);
    }
    save_peer_reply(save_peer(&st, None, &np.addr, &np.name, np.token).await)
}

/// 用跨网络地址添加远程电脑
async fn peer_link_add(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Json(np): Json<NewPeer>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    let Some(link) = np.link.as_deref().filter(|l| !l.trim().is_empty()) else {
        return err(StatusCode::BAD_REQUEST, tr!("请填写跨网络地址", "Enter the cross-network address"));
    };
    save_peer_reply(save_link_peer(&st, None, link, &np.name, np.token).await)
}

/// 重新建立到某台远程电脑的跨网络连接
async fn peer_link_retry(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Path(id): Path<String>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    let peer = match peer_or_404(&st, &id).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some(address) = peer.link.as_deref() else {
        return err(StatusCode::BAD_REQUEST, tr!("这台远程电脑不是通过跨网络地址添加的", "This remote computer was not added with a cross-network address"));
    };
    match st.links.start_forward(&st, &id, address).await {
        Ok(_) => Json(json!({"ok": true})).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e),
    }
}

async fn edit_peer(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Path(id): Path<String>, Json(np): Json<NewPeer>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    if let Some(link) = np.link.as_deref().filter(|l| !l.trim().is_empty()) {
        return save_peer_reply(save_link_peer(&st, Some(id), link, &np.name, np.token).await);
    }
    // 从跨网络地址改成普通地址：结束连接进程
    if let Some(mut peer) = st.peers.get(&id).await.filter(|p| p.link.is_some()) {
        peer.link = None;
        let _ = st.peers.update(peer).await;
        st.links.remove_forward(&id).await;
    }
    save_peer_reply(save_peer(&st, Some(id), &np.addr, &np.name, np.token).await)
}

// ---------------------------------------------------------------- 跨网络连接（实验性）

/// 本机发布状态：开关、是否可用、地址与二维码
async fn link_get(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    let publish = st.links.publish_json().await;
    let svg = publish["address"].as_str().filter(|a| !a.is_empty()).and_then(|a| wireless::qr_svg(a).ok());
    Json(json!({
        "enabled": st.access.cross_network(),
        "available": st.links.link_available(),
        "kind": "tailcat",
        "publish": publish,
        "svg": svg,
        // 只允许这些电脑连入（公钥）；本机作为连接方的公钥
        "allow": st.access.link_allow(),
        "client_key": st.links.client_key(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct LinkPut {
    #[serde(default)]
    enabled: Option<bool>,
    /// 只允许这些电脑（公钥）连入；给出时替换整个列表（空列表 = 不限制）
    #[serde(default)]
    allow: Option<Vec<String>>,
}

/// 打开或关闭本机发布；可以同时修改允许连入的电脑
async fn link_put(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Json(r): Json<LinkPut>) -> Response {
    if let Err(resp) = require_manage(&ident) {
        return resp;
    }
    if let Some(keys) = &r.allow {
        if let Some(bad) = keys.iter().map(|k| k.trim()).find(|k| !k.is_empty() && !st.links.valid_client_key(k)) {
            return err(StatusCode::BAD_REQUEST, tr!("电脑公钥格式不正确：{k}", "Invalid computer key: {k}", k = crate::util::url_encode(bad)));
        }
        if let Err(e) = st.access.set_link_allow(keys.clone()) {
            return err(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
        // 正在发布时按新的名单重新启动（新地址）
        if st.access.cross_network() && r.enabled.is_none() {
            return match st.links.start_publish(&st).await {
                Ok(()) => Json(json!({"ok": true})).into_response(),
                Err(e) => err(StatusCode::BAD_GATEWAY, e),
            };
        }
    }
    match st.links.set_enabled(&st, r.enabled.unwrap_or(false)).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e),
    }
}


/// 重新启动本机发布（进程意外退出后重试）；开关关闭时不动
async fn link_restart(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>) -> Response {
    if let Err(resp) = require_manage(&ident) {
        return resp;
    }
    if !st.access.cross_network() {
        return err(StatusCode::BAD_REQUEST, tr!("跨网络连接没有打开", "Cross-network connection is off"));
    }
    match st.links.start_publish(&st).await {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(e) => err(StatusCode::BAD_GATEWAY, e),
    }
}

// ---------------------------------------------------------------- 授权（配对）

fn client_ip(ip: std::net::IpAddr) -> String {
    let ip = ip.to_canonical();
    if ip == link::INGRESS_IP { tr!("跨网络", "cross-network") } else { ip.to_string() }
}

#[derive(Deserialize)]
struct PairReq {
    #[serde(default)]
    name: String,
}

/// 对方（其他电脑或浏览器）请求授权：不需要令牌
async fn pair_request(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<SocketAddr>, Json(r): Json<PairReq>) -> Response {
    let ip = client_ip(addr.ip());
    match st.access.pair_request(&r.name, &ip) {
        Ok((id, code)) => {
            tracing::info!("authorization request from {} ({ip})", r.name);
            Json(json!({"id": id, "code": code, "name": st.cfg.name})).into_response()
        }
        // 被拒绝过的地址返回 403（不再反复弹请求），其余错误（请求太多）仍是 429
        Err(e) if st.access.is_blocked(&ip) => err_code(StatusCode::FORBIDDEN, e, "blocked"),
        Err(e) => err(StatusCode::TOO_MANY_REQUESTS, e),
    }
}

async fn pair_poll(State(st): State<Shared>, Path(id): Path<String>) -> Json<serde_json::Value> {
    Json(st.access.pair_poll(&id))
}

async fn pair_cancel(State(st): State<Shared>, Path(id): Path<String>) -> Json<serde_json::Value> {
    st.access.pair_cancel(&id);
    Json(json!({"ok": true}))
}

/// 等待批准的请求（本机或 ?peer= 指定的远程电脑）
async fn pair_pending(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    let st2 = st.clone();
    local_or_peer(&st, &q, "GET", "/api/pair/pending", b"", || async move { Ok(json!({"list": st2.access.pending_list()})) }).await
}

#[derive(Deserialize)]
struct Decide {
    allow: bool,
    /// 允许时给对方的权限（默认只用设备）
    #[serde(default)]
    manage: bool,
    /// 拒绝时记住这个地址，之后不再弹请求
    #[serde(default)]
    block: bool,
}

async fn pair_decide(
    State(st): State<Shared>,
    ident: Option<axum::Extension<access::Ident>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    let st2 = st.clone();
    let b = body.clone();
    let path = format!("/api/pair/pending/{}", util::url_encode(&id));
    local_or_peer(&st, &q, "POST", &path, &body, || async move {
        let d: Decide = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
        st2.access.pair_decide(&id, d.allow, d.manage, d.block)?;
        Ok(json!({"ok": true}))
    })
    .await
}

async fn clients_list(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    let st2 = st.clone();
    local_or_peer(&st, &q, "GET", "/api/clients", b"", || async move { Ok(json!({"list": st2.access.list()})) }).await
}

#[derive(Deserialize)]
struct IssueReq {
    #[serde(default)]
    name: String,
    /// 需要管理权限时传 "manage"
    #[serde(default)]
    role: Option<String>,
}

/// 手动生成访问令牌（给旧版本、脚本、AI 客户端用）；令牌只返回这一次。只能在本机直连（不含反向代理）生成
async fn clients_issue(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, Json(r): Json<IssueReq>) -> Response {
    if !is_local_request(&st, &headers, Some(addr.ip()), &q) {
        return err(StatusCode::FORBIDDEN, tr!("只能在本机生成访问令牌", "Access tokens can only be created on the computer itself"));
    }
    let name = if r.name.trim().is_empty() { tr!("访问令牌", "Access token") } else { r.name };
    let role = if r.role.as_deref() == Some("manage") { "manage" } else { "use" };
    Json(json!({"token": st.access.issue(&name, "", role)})).into_response()
}

async fn clients_revoke(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Path(id): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    let st2 = st.clone();
    let path = format!("/api/clients/{}", util::url_encode(&id));
    local_or_peer(&st, &q, "DELETE", &path, b"", || async move {
        if st2.access.revoke(&id) { Ok(json!({"ok": true})) } else { Err(tr!("授权不存在", "Authorization not found")) }
    })
    .await
}

#[derive(Deserialize)]
struct ClientPatch {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    role: Option<String>,
}

/// 修改授权记录的名称 / 权限（需要管理权限）
async fn clients_patch(
    State(st): State<Shared>,
    ident: Option<axum::Extension<access::Ident>>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    let st2 = st.clone();
    let b = body.clone();
    let path = format!("/api/clients/{}", util::url_encode(&id));
    local_or_peer(&st, &q, "PATCH", &path, &body, || async move {
        let r: ClientPatch = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
        if st2.access.update_client(&id, r.name.as_deref(), r.role.as_deref())? {
            Ok(json!({"ok": true}))
        } else {
            Err(tr!("授权不存在", "Authorization not found"))
        }
    })
    .await
}

/// 当前请求的身份与权限
async fn me(ident: Option<axum::Extension<access::Ident>>) -> Json<serde_json::Value> {
    match ident {
        Some(e) => {
            let i = e.0;
            Json(json!({"key": i.key, "name": i.name, "manage": i.manage, "local": i.key == "local"}))
        }
        None => Json(json!({"key": "", "name": "", "manage": false, "local": false})),
    }
}

/// 一次性邀请码：对方扫码后直接兑换访问令牌（需要管理权限）
async fn pair_invite(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    let code = st.access.new_invite();
    let ip = util::local_ips().into_iter().next().unwrap_or_else(|| "127.0.0.1".into());
    let url = if st.cfg.https_port != 0 {
        format!("https://{ip}:{}/#invite={code}", st.cfg.https_port)
    } else {
        format!("http://{ip}:{}/#invite={code}", st.cfg.port)
    };
    let svg = match wireless::qr_svg(&url) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    };
    Json(json!({"code": code, "expires_in": 300, "url": url, "svg": svg})).into_response()
}

/// 撤销还没被扫的邀请码（需要管理权限）
async fn pair_invite_cancel(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Path(code): Path<String>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    st.access.cancel_invite(&code);
    Json(json!({"ok": true})).into_response()
}

#[derive(Deserialize)]
struct RedeemReq {
    #[serde(default)]
    code: String,
    #[serde(default)]
    name: String,
}

/// 用邀请码兑换访问令牌（公共接口，只给“使用”权限）
async fn pair_redeem(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<SocketAddr>, Json(r): Json<RedeemReq>) -> Response {
    let ip = client_ip(addr.ip());
    if st.access.redeem_blocked(&ip) {
        return err_code(StatusCode::TOO_MANY_REQUESTS, tr!("尝试次数过多，请稍后再试", "Too many attempts; try again later"), "too_many");
    }
    let code = r.code.trim();
    if code.is_empty() || !st.access.redeem_invite(code) {
        st.access.redeem_failed(&ip);
        return err_code(StatusCode::FORBIDDEN, tr!("邀请码无效或已过期", "The invite is invalid or has expired"), "invite_invalid");
    }
    let name = if r.name.trim().is_empty() { ip.clone() } else { r.name };
    Json(json!({"token": st.access.issue(&name, &ip, "use")})).into_response()
}

/// 局域网内无需授权即可访问：启动参数 --open，或界面里打开了这项设置
pub(crate) fn is_open(st: &AppState) -> bool {
    st.cfg.open || st.access.is_open()
}

fn access_json(st: &AppState) -> serde_json::Value {
    json!({
        "discoverable": st.access.is_discoverable(),
        "discovery": st.cfg.discovery,
        "mode": if st.cfg.open { "open" } else { st.access.mode().as_str() },
        "mode_forced": st.cfg.open,
        "open": is_open(st),
        "open_forced": st.cfg.open,
        "fixed_token": st.cfg.token.is_some(),
    })
}

async fn access_get(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let st2 = st.clone();
    local_or_peer(&st, &q, "GET", "/api/access", b"", || async move { Ok(access_json(&st2)) }).await
}

#[derive(Deserialize)]
struct AccessPut {
    #[serde(default)]
    discoverable: Option<bool>,
    /// 旧字段：open = true 等同于 mode = "open"，false 等同于 "approve"
    #[serde(default)]
    open: Option<bool>,
    #[serde(default)]
    mode: Option<String>,
}

/// 修改“允许被局域网发现”“访问模式”（需要管理权限）。
/// 带 ?peer= 时转发给远程电脑（例如用 SSH 安装、没有界面的电脑）。
async fn access_put(
    State(st): State<Shared>,
    ident: Option<axum::Extension<access::Ident>>,
    Query(q): Query<HashMap<String, String>>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    if remote_id(&q).is_some() {
        return local_or_peer(&st, &q, "PUT", "/api/access", &body, || async { Ok(json!({})) }).await;
    }
    let r: AccessPut = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let mode = match r.mode.as_deref() {
        Some(m) => match access::Mode::parse(m) {
            Some(m) => Some(m),
            None => return err(StatusCode::BAD_REQUEST, tr!("访问模式不正确", "Invalid access mode")),
        },
        None => None,
    };
    // 以 --open 启动时不能改成别的模式；旧字段 open=false 同理
    if st.cfg.open && (mode.is_some_and(|m| m != access::Mode::Open) || r.open == Some(false)) {
        return err(StatusCode::BAD_REQUEST, tr!("这台电脑以 --open 启动，需去掉该参数后重启", "This computer was started with --open; remove it and restart"));
    }
    let res = r
        .discoverable
        .map_or(Ok(()), |d| st.access.set_discoverable(d))
        .and_then(|_| match (mode, r.open) {
            (Some(m), _) => st.access.set_mode(m),
            (None, Some(o)) => st.access.set_open(o),
            (None, None) => Ok(()),
        });
    match res {
        Ok(()) => Json(access_json(&st)).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

#[derive(Deserialize)]
struct PairStart {
    addr: String,
    #[serde(default)]
    name: String,
    /// 已在列表中的远程电脑（重新授权）
    #[serde(default)]
    id: Option<String>,
}

/// 添加远程电脑时向对方请求授权
async fn peer_pair_start(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Json(r): Json<PairStart>) -> Response {
    if let Err(resp) = require_manage(&ident) {
        return resp;
    }
    let addr = match peers::normalize_addr(&r.addr) {
        Ok(a) => a,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    let body = json!({"name": st.cfg.name}).to_string();
    let (code, b) = match peers::http_request(&addr, "POST", "/api/pair/request", body.as_bytes(), std::time::Duration::from_secs(8)).await {
        Ok(x) => x,
        Err(e) => return err(StatusCode::BAD_GATEWAY, tr!("无法访问 {addr}：{e}", "Cannot reach {addr}: {e}")),
    };
    let v: serde_json::Value = serde_json::from_slice(&b).unwrap_or_default();
    if code == 404 || code == 405 || code == 401 {
        return err(StatusCode::BAD_GATEWAY, tr!("对方的 DroidBridge 版本较旧，不支持授权请求。请更新对方，或填写对方的访问令牌", "The remote DroidBridge is too old for authorization requests. Update it, or enter its access token"));
    }
    if code >= 400 {
        return err(StatusCode::BAD_GATEWAY, v.get("error").and_then(|e| e.as_str()).unwrap_or("error").to_string());
    }
    let (Some(remote_id), Some(pcode)) = (v.get("id").and_then(|x| x.as_str()), v.get("code").and_then(|x| x.as_str())) else {
        return err(StatusCode::BAD_GATEWAY, tr!("对端返回的内容无法识别", "Unexpected response from the remote computer"));
    };
    let job = format!("{:08x}{:08x}", util::random_scid(), util::random_scid());
    let mut out = st.access.outgoing.lock().unwrap();
    out.retain(|_, o| o.created.elapsed() < std::time::Duration::from_secs(600));
    out.insert(
        job.clone(),
        access::Outgoing { addr, name: r.name.trim().to_string(), peer_id: r.id, remote_id: remote_id.to_string(), created: std::time::Instant::now() },
    );
    Json(json!({"job": job, "code": pcode, "name": v.get("name").cloned().unwrap_or_default()})).into_response()
}

async fn peer_pair_status(State(st): State<Shared>, Path(job): Path<String>) -> Response {
    let Some(o) = st.access.outgoing.lock().unwrap().get(&job).cloned() else {
        return Json(json!({"state": "expired"})).into_response();
    };
    let path = format!("/api/pair/request/{}", util::url_encode(&o.remote_id));
    let v = match peers::http_request(&o.addr, "GET", &path, b"", std::time::Duration::from_secs(8)).await {
        Ok((_, b)) => serde_json::from_slice::<serde_json::Value>(&b).unwrap_or_default(),
        // 暂时连不上：继续等
        Err(_) => return Json(json!({"state": "pending"})).into_response(),
    };
    let state = v.get("state").and_then(|s| s.as_str()).unwrap_or("expired").to_string();
    if state == "pending" {
        return Json(json!({"state": "pending"})).into_response();
    }
    st.access.outgoing.lock().unwrap().remove(&job);
    if state != "approved" {
        return Json(json!({"state": state})).into_response();
    }
    let token = v.get("token").and_then(|t| t.as_str()).map(String::from);
    match save_peer(&st, o.peer_id.clone(), &o.addr, &o.name, token).await {
        Ok(p) => Json(json!({"state": "done", "peer": p})).into_response(),
        Err(e) => Json(json!({"state": "failed", "error": e})).into_response(),
    }
}

async fn peer_pair_cancel(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Path(job): Path<String>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    let o = st.access.outgoing.lock().unwrap().remove(&job);
    if let Some(o) = o {
        let path = format!("/api/pair/request/{}", util::url_encode(&o.remote_id));
        let _ = peers::http_request(&o.addr, "DELETE", &path, b"", std::time::Duration::from_secs(5)).await;
    }
    Json(json!({"ok": true})).into_response()
}

async fn install_start(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Json(req): Json<remote::InstallReq>,
) -> Response {
    if !is_local_request(&st, &headers, Some(addr.ip()), &q) {
        return err(StatusCode::FORBIDDEN, tr!("只能在这台电脑上操作", "This can only be done on the computer itself"));
    }
    match remote::start(st, req) {
        Ok(id) => Json(json!({"job": id})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

/// 一键更新：用保存的 SSH 登录方式把本机版本装到远程电脑
async fn peer_update(
    State(st): State<Shared>,
    Path(id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !is_local_request(&st, &headers, Some(addr.ip()), &q) {
        return err(StatusCode::FORBIDDEN, tr!("只能在这台电脑上操作", "This can only be done on the computer itself"));
    }
    let peer = match peer_or_404(&st, &id).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let req = match remote::InstallReq::for_update(&peer) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    match remote::start(st, req) {
        Ok(job) => Json(json!({"job": job})).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

/// 节点信息（版本、构建、系统）：本机或 ?peer= 指定的远程电脑
async fn node_info(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, req: Request) -> Response {
    match remote_id(&q) {
        None => info_json(&st, &req, &q).into_response(),
        Some(id) => {
            let peer = match peer_or_404(&st, id).await {
                Ok(p) => p,
                Err(r) => return r,
            };
            match peers::get_json(&peer, "/api/info").await {
                Ok(v) => Json(v).into_response(),
                Err(e) => err(StatusCode::BAD_GATEWAY, e),
            }
        }
    }
}

async fn install_status(
    State(st): State<Shared>,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let since = q.get("since").and_then(|s| s.parse().ok()).unwrap_or(0);
    match remote::get(&st, &id, since) {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, tr!("任务不存在", "Job not found")),
    }
}

async fn remove_peer(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Path(id): Path<String>) -> Response {
    if let Err(r) = require_manage(&ident) {
        return r;
    }
    match st.peers.remove(&id).await {
        Ok(true) => {
            st.links.remove_forward(&id).await;
            Json(json!({"ok": true})).into_response()
        }
        Ok(false) => err(StatusCode::NOT_FOUND, tr!("远程电脑不存在", "Remote computer not found")),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// 离开作用域时删除的临时文件：请求被取消时也不留在电脑上
struct TmpFile(PathBuf);

impl Drop for TmpFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 登记过的安装编号不能用了：把原因换成给调用方看的回应
fn job_error(e: harmony::install::JobError) -> Response {
    const BAD: StatusCode = StatusCode::BAD_REQUEST;
    match e {
        harmony::install::JobError::NotFound => err(StatusCode::NOT_FOUND, tr!("安装任务不存在", "Install job not found")),
        harmony::install::JobError::OtherDevice => err(BAD, tr!("这个安装任务登记的不是这台设备", "This install job was registered for another device")),
        harmony::install::JobError::OtherCaller => err(StatusCode::FORBIDDEN, tr!("这个安装任务不是你登记的", "This install job was registered by someone else")),
        harmony::install::JobError::Used => err(StatusCode::CONFLICT, tr!("这个安装任务已经用过了", "This install job has already been used")),
    }
}

/// 界面登记的安装进度记录所属的一方
fn caller(ident: &Option<axum::Extension<access::Ident>>) -> Option<String> {
    ident.as_ref().map(|ident| ident.key.clone())
}

/// 上传文件到设备：.apk 安装，其它文件推送到 dir（默认 /sdcard/Download/）（流式接收与级联转发，大文件不占内存）
async fn push_file(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: axum::body::Body) -> Response {
    let Some(serial) = q.get("serial").filter(|s| !s.is_empty()).cloned() else {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 serial 参数", "Missing serial parameter"));
    };
    let raw_name = q.get("name").map(String::as_str).unwrap_or("file");
    let name: String = raw_name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("file")
        .chars()
        .map(|c| if c.is_control() || "\"'`$;&|<>*?".contains(c) { '_' } else { c })
        .collect();
    let name = if name.trim().is_empty() { "file".to_string() } else { name };
    // 鸿蒙设备安装 APK 用的时间长：界面先登记一次安装（/api/harmony/install），带着登记得到的编号来上传，凭编号查询进度
    let job = q.get("job").map(String::as_str);
    // 传到指定目录（文件面板打开时拖到画面上的文件）；鸿蒙设备只能传到“文档”目录，忽略
    let push_dir = match q.get("dir").filter(|d| !d.is_empty()).map(String::as_str) {
        Some(d) if remote_id(&q).is_none() && !is_harmony(&st, &serial).await => match files::check_path(d, true) {
            Ok(d) => Some(d),
            Err(e) => return err(StatusCode::BAD_REQUEST, e),
        },
        _ => None,
    };

    if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        let path = format!("/api/push?serial={}&name={}{}{}", util::url_encode(&serial), util::url_encode(&name), job.map(|j| format!("&job={}", util::url_encode(j))).unwrap_or_default(), q.get("dir").filter(|d| !d.is_empty()).map(|d| format!("&dir={}", util::url_encode(d))).unwrap_or_default());
        let clen = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok());
        let timeout = if job.is_some() { std::time::Duration::from_secs(1800) } else { std::time::Duration::from_secs(600) };
        return match peers::post_body_stream(&peer, &path, &[], clen, body, timeout).await {
            Ok(v) => Json(v).into_response(),
            Err(e) => err(StatusCode::BAD_GATEWAY, e),
        };
    }

    let is_ios = ios::matches(&serial);
    let harmony = !is_ios && is_harmony(&st, &serial).await;
    let is_apk = !is_ios && name.to_ascii_lowercase().ends_with(".apk");
    let is_ipa = is_ios && name.to_ascii_lowercase().ends_with(".ipa");
    let is_hap = harmony && harmony::install::is_hap_name(&name);
    let job = match job {
        Some(id) if harmony && is_apk => match harmony::install::claim(id, &serial, caller(&ident).as_deref()) {
            Ok(job) => Some(job),
            Err(e) => return job_error(e),
        },
        Some(_) => return err(StatusCode::BAD_REQUEST, tr!("这台设备上安装不需要安装任务编号", "Installing on this device does not use an install job")),
        None => None,
    };
    let dir = st.cfg.data_dir.join("uploads");
    let _ = tokio::fs::create_dir_all(&dir).await;
    let tmp_ext = if is_apk {
        ".apk"
    } else if is_ipa {
        ".ipa"
    } else if is_hap {
        if name.to_ascii_lowercase().ends_with(".hsp") { ".hsp" } else { ".hap" }
    } else {
        ".bin"
    };
    let tmp = TmpFile(dir.join(format!("{:08x}{tmp_ext}", util::random_scid())));
    match peers::save_body_to_file(body, &tmp.0, peers::PUSH_MAX).await {
        Ok(0) => return err(StatusCode::BAD_REQUEST, tr!("文件为空", "File is empty")),
        Ok(_) => {}
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
    let tmp_s = tmp.0.to_string_lossy().into_owned();
    let result = if is_ipa {
        ios::apps::install_ipa(&st, &serial, &tmp.0).await
    } else if is_ios {
        match push_dir.as_deref().filter(|d| !d.is_empty() && *d != "/") {
            Some(dest_dir) => ios::files::upload(&st, &serial, dest_dir, &name, &tmp.0)
                .await
                .map(|dest| tr!("已传到手机 {dest}", "Copied to {dest} on the device")),
            None => Err(tr!(
                "请先打开文件管理并进入某个支持文件共享的应用目录后再传文件（或直接拖入 .ipa 安装）",
                "Open Files and enter an app with File Sharing before uploading files (or drop an .ipa to install)"
            )),
        }
    } else if harmony && is_apk {
        // 鸿蒙设备：经手机上的安卓应用兼容容器安装
        harmony::install::install(&st, job, &serial, harmony::install::Apk::Local(&tmp.0), &name, harmony::install::By::User).await
    } else if is_hap {
        // 鸿蒙原生 .hap / .hsp：直接通过 hdc install 安装
        harmony::install::install_hap(&serial, &tmp.0, &name).await
    } else if is_apk {
        // 安装前后对比包名，拿到包名时通知插件 app.installed
        plugins::install_new_package(&st, &serial, || async {
            adb::run_timeout(&st.cfg.adb, &["-s", &serial, "install", "-r", "-t", &tmp_s], std::time::Duration::from_secs(600)).await.map(|_| ())
        })
        .await
        .map(|pkg| {
            if let Some(pkg) = pkg {
                plugins::on_installed(&st, &serial, &pkg);
            }
            tr!("已安装 {name}", "Installed {name}")
        })
    } else if harmony {
        // 鸿蒙设备：传到“文档”目录
        harmony::files::push(&st, &serial, std::path::Path::new(&tmp_s), &name).await
    } else {
        let dest = format!("{}/{name}", push_dir.unwrap_or_else(|| "/sdcard/Download".to_string()));
        adb::run_timeout(&st.cfg.adb, &["-s", &serial, "push", &tmp_s, &dest], std::time::Duration::from_secs(600))
            .await
            .map(|_| tr!("已传到手机 {dest}", "Copied to {dest} on the device"))
    };
    drop(tmp);
    match result {
        Ok(msg) => Json(json!({"ok": true, "msg": msg})).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// 设备日志 / 性能浮层的 WebSocket：带 ?peer= 时桥接到远程电脑，否则在本机用 `run` 运行
async fn ws_device_stream<F, Fut>(st: Shared, ws: WebSocketUpgrade, req_uri: axum::http::Uri, path: &'static str, run: F) -> Response
where
    F: FnOnce(Shared, String, axum::extract::ws::WebSocket) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let raw_query = req_uri.query().map(String::from);
    let q = util::parse_query(raw_query.as_deref());
    let Some(serial) = q.get("serial").cloned().filter(|s| !s.is_empty()) else {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 serial 参数", "Missing serial parameter"));
    };
    if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        return ws.on_upgrade(move |socket| peers::proxy_ws(socket, peer, path, raw_query));
    }
    let en = i18n::is_en();
    ws.on_upgrade(move |socket| i18n::REQUEST_EN.scope(en, run(st, serial, socket)))
}

async fn ws_logcat(State(st): State<Shared>, ws: WebSocketUpgrade, req_uri: axum::http::Uri) -> Response {
    let raw_query = req_uri.query().map(String::from);
    let q = util::parse_query(raw_query.as_deref());
    let v2 = q.get("v").is_some_and(|v| v == "2");
    ws_device_stream(st, ws, req_uri, "/ws/logcat", move |st, serial, socket| logcat::run(st, serial, socket, v2)).await
}

/// 导出日志：?serial=&spec=<过滤条件的 JSON>（与日志面板相同），返回纯文本
async fn logs_export(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(serial) = q.get("serial").filter(|s| !s.is_empty()) else {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 serial 参数", "Missing serial parameter"));
    };
    let spec = q.get("spec").cloned().unwrap_or_else(|| "{}".into());
    let spec2 = spec.clone();
    let target = format!("/api/logs/export?serial={}&spec={}", util::url_encode(serial), util::url_encode(&spec));
    let text = if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        match peers::forward_raw(&peer, &target, std::time::Duration::from_secs(120)).await {
            Ok((200, _, body)) => String::from_utf8_lossy(&body).into_owned(),
            Ok((code, _, body)) => return err(StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY), String::from_utf8_lossy(&body)),
            Err(e) => return err(StatusCode::BAD_GATEWAY, e),
        }
    } else {
        String::from_utf8_lossy(&logcat::export(&st, serial, &spec2).await).into_owned()
    };
    let name = serial.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_', "_");
    (
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8"), (header::CONTENT_DISPOSITION, &format!("attachment; filename=\"{name}-logcat.txt\""))],
        text,
    )
        .into_response()
}

async fn ws_perf(State(st): State<Shared>, ws: WebSocketUpgrade, req_uri: axum::http::Uri) -> Response {
    ws_device_stream(st, ws, req_uri, "/ws/perf", perf::run).await
}

async fn ws_stream(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, ws: WebSocketUpgrade, req_uri: axum::http::Uri) -> Response {
    let raw_query = req_uri.query().map(String::from);
    let q = util::parse_query(raw_query.as_deref());
    let Some(serial) = q.get("serial").cloned().filter(|s| !s.is_empty()) else {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 serial 参数", "Missing serial parameter"));
    };
    let ws = ws.max_message_size(64 << 20).max_frame_size(64 << 20);

    if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        let dev_id = format!("{id}/{serial}");
        let tap = Some((st.clone(), dev_id));
        // 经中继的跨网络连接：带宽只有几 Mbit/s，把码率和帧率降下来
        let query = match st.links.stream_limits(&id).await {
            Some((bit_rate, max_fps)) => {
                tracing::info!("remote computer {id} is reached via a relay; limiting the stream to {bit_rate} bit/s, {max_fps} fps");
                link::limit_stream_query(raw_query.as_deref(), bit_rate, max_fps)
            }
            None => raw_query,
        };
        return ws.on_upgrade(move |socket| peers::proxy_ws_with_ctl(socket, peer, "/ws/stream", query, tap));
    }

    let num = |k: &str, d: u32| q.get(k).and_then(|v| v.parse::<u32>().ok()).unwrap_or(d);
    let opts = scrcpy::StreamOpts {
        max_size: num("max_size", 1280),
        bit_rate: num("bit_rate", 8_000_000),
        max_fps: num("max_fps", 60),
        stay_awake: q.get("stay_awake").map(|v| v == "1" || v == "true").unwrap_or(true),
        audio: q.get("audio").is_some_and(|v| v == "1" || v == "true"),
        audio_codec: q.get("audio_codec").cloned().unwrap_or_else(|| "opus".into()),
        audio_dup: q.get("audio_dup").is_some_and(|v| v == "1" || v == "true"),
        hevc: q.get("hevc").map(|v| v != "0" && v != "false").unwrap_or(true),
    };
    // 观看者身份（多人共享投屏）：id 与名称由前端提供，非法时后端生成 / 清洗
    let guest = scrcpy::Guest {
        id: scrcpy::sanitize_vid(q.get("vid").map(String::as_str)),
        name: scrcpy::sanitize_who(q.get("who").map(String::as_str)),
        force: q.get("force").is_some_and(|v| v == "1" || v == "true"),
        ident: ident.map(|e| e.0),
    };
    let en = i18n::is_en();
    ws.on_upgrade(move |socket| i18n::REQUEST_EN.scope(en, scrcpy::run_session(st, serial, opts, guest, socket)))
}

// ---------------------------------------------------------------- 发现与无线 adb

/// 读取无线设备的 ro.serialno（结果缓存），用于识别“同一台设备换了连接方式”
async fn fill_uids(st: &AppState, list: &mut [adb::Device]) {
    use futures_util::{stream, StreamExt};
    stream::iter(list.iter_mut().filter(|d| d.wireless)).for_each_concurrent(8, |d| async move {
        let cached = st.uids.lock().unwrap().get(&d.serial).cloned();
        let uid = match cached {
            Some(u) => u,
            None if d.state != "device" => String::new(),
            None => {
                let u = adb::run_timeout(&st.cfg.adb, &["-s", &d.serial, "shell", "getprop ro.serialno"], std::time::Duration::from_secs(4))
                    .await
                    .map(|o| o.trim().to_string())
                    .unwrap_or_default();
                if !u.is_empty() {
                    st.uids.lock().unwrap().insert(d.serial.clone(), u.clone());
                }
                u
            }
        };
        d.uid = uid;
    }).await;
}

/// 缓存的设备列表：`adb devices -l` 与 `hdc list targets -v` 的结果，短时间内供所有调用方共用
struct DeviceCache {
    adb: PathBuf,
    hdc: Option<PathBuf>,
    epoch: u64,
    at: std::time::Instant,
    val: Result<Vec<adb::Device>, String>,
}

/// 设备列表世代：设备可能已变化时递增，缓存随之失效
static DEVICES_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 让下一次设备列表查询重新执行 adb（无线连接 / 断开 / 配对等操作后调用）
pub(crate) fn invalidate_devices() {
    DEVICES_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// 本机设备列表：补上无线设备的 uid，把同一台设备的 USB 和无线连接合并成一条，再加上 hdc 发现的鸿蒙设备。
/// 结果缓存 1.5 秒（出错时 0.5 秒），并发的调用共用同一次刷新。
pub(crate) async fn local_devices(st: &AppState) -> Result<Vec<adb::Device>, String> {
    let found = cached_devices(st).await;
    let apple = st.mirrors.ios.devices();
    if apple.is_empty() { return found; }
    let mut devices = found.unwrap_or_default();
    devices.extend(apple);
    Ok(devices)
}

async fn cached_devices(st: &AppState) -> Result<Vec<adb::Device>, String> {
    const TTL: std::time::Duration = std::time::Duration::from_millis(1500);
    const TTL_ERR: std::time::Duration = std::time::Duration::from_millis(500);
    static CACHE: std::sync::OnceLock<tokio::sync::Mutex<Option<DeviceCache>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    // 锁一直持有到刷新结束：刷新期间的调用方等同一个结果，而不是各自再执行一次 adb
    let mut guard = cache.lock().await;
    let epoch = DEVICES_GEN.load(std::sync::atomic::Ordering::Relaxed);
    let hdc = hdc::path();
    if let Some(c) = guard.as_ref() {
        let ttl = if c.val.is_ok() { TTL } else { TTL_ERR };
        if c.epoch == epoch && c.adb == st.cfg.adb && c.hdc == hdc && c.at.elapsed() < ttl {
            return c.val.clone();
        }
    }
    // 没有 hdc 的电脑不会执行任何 hdc 命令
    let (adb_list, harmony) = tokio::join!(adb::list_devices(&st.cfg.adb), async {
        match hdc.as_deref() {
            Some(h) => hdc::devices(h).await,
            None => Vec::new(),
        }
    });
    let val = match adb_list {
        Ok(list) => {
            let mut list = list;
            fill_uids(st, &mut list).await;
            let mut list = adb::merge_same(list);
            list.extend(harmony);
            Ok(list)
        }
        // adb 不可用但 hdc 看到了鸿蒙设备：只列出它们
        Err(_) if !harmony.is_empty() => Ok(harmony),
        Err(e) => Err(e),
    };
    *guard = Some(DeviceCache { adb: st.cfg.adb.clone(), hdc, epoch, at: std::time::Instant::now(), val: val.clone() });
    val
}

/// 这台设备是不是 hdc 发现的鸿蒙设备；设备暂时查不到时按安卓处理
pub(crate) async fn is_harmony(st: &AppState, serial: &str) -> bool {
    local_devices(st)
        .await
        .ok()
        .and_then(|list| list.into_iter().find(|d| d.serial == serial || d.also.iter().any(|a| a == serial)))
        .is_some_and(|d| d.is_harmony())
}

impl AppState {
    /// 这台设备的投屏用哪种画面来源：按设备类型选择
    pub(crate) async fn source_for(self: &Arc<Self>, serial: &str) -> Arc<dyn mirror::Source> {
        if ios::matches(serial) {
            return Arc::new(ios::IosSource);
        }
        if is_harmony(self, serial).await {
            return Arc::new(harmony::HarmonySource);
        }
        Arc::new(scrcpy::AndroidSource)
    }
}

/// 局域网中发现的其他节点（已添加的电脑和本机除外）。
/// 带 ?fresh=1 时先向局域网询问一遍谁在线：关机或关掉被发现的电脑不会在列表里停到超时
async fn discovered(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Json<serde_json::Value> {
    if q.contains_key("fresh") {
        st.discovery.probe();
    }
    let known: Vec<String> = st.peers.list().await.into_iter().map(|p| p.addr).collect();
    let mine: Vec<String> = util::local_ips().into_iter().map(|ip| format!("{ip}:{}", st.cfg.port)).collect();
    let list: Vec<_> = st
        .discovery
        .list()
        .into_iter()
        .filter(|f| !known.contains(&f.addr) && !mine.contains(&f.addr))
        .collect();
    Json(json!({"enabled": st.cfg.discovery, "discoverable": st.access.is_discoverable(), "list": list}))
}

/// 带 ?peer= 时把请求转发给远程电脑，否则在本机执行
pub(crate) async fn local_or_peer<F, Fut>(st: &AppState, q: &HashMap<String, String>, method: &str, path: &str, body: &[u8], local: F) -> Response
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<serde_json::Value, String>>,
{
    if let Some(id) = remote_id(q) {
        let peer = match peer_or_404(st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        let seconds = if path.starts_with("/api/ios/setup?") && path.ends_with("&action=mount_ddi") {
            315
        } else {
            60
        };
        return match peers::forward(&peer, method, path, body, std::time::Duration::from_secs(seconds)).await {
            Ok((code, b)) => peer_reply(code, "application/json".into(), b),
            Err(e) => err(StatusCode::BAD_GATEWAY, e),
        };
    }
    match local().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

macro_rules! adb_post {
    ($name:ident, $req:ty, $path:literal, $f:path) => {
        async fn $name(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
            let st2 = st.clone();
            let b = body.clone();
            local_or_peer(&st, &q, "POST", $path, &body, || async move {
                let r: $req = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
                $f(&st2, r).await
            })
            .await
        }
    };
}
adb_post!(adb_connect, wireless::ConnectReq, "/api/adb/connect", wireless::connect);
adb_post!(adb_pair, wireless::PairReq, "/api/adb/pair", wireless::pair);
adb_post!(adb_disconnect, wireless::SerialReq, "/api/adb/disconnect", wireless::disconnect);
adb_post!(adb_tcpip, wireless::SerialReq, "/api/adb/tcpip", wireless::tcpip);
adb_post!(apps_list, apps::ListReq, "/api/apps", apps::list);

adb_post!(files_list, files::ListReq, "/api/files/list", files::list);
adb_post!(files_mkdir, files::TwoReq, "/api/files/mkdir", files::mkdir);
adb_post!(files_rename, files::TwoReq, "/api/files/rename", files::rename);
adb_post!(files_delete, files::DeleteReq, "/api/files/delete", files::delete);
adb_post!(files_appdir, files::PkgReq, "/api/files/appdir", files::app_dirs);

/// 当前前台应用的包名：{"pkg": "…"}，识别不到时 pkg 为 null
async fn apps_foreground_impl(st: &AppState, r: wireless::SerialReq) -> Result<serde_json::Value, String> {
    Ok(json!({ "pkg": logcat::foreground_pkg(st, &r.serial).await }))
}
adb_post!(apps_foreground, wireless::SerialReq, "/api/apps/foreground", apps_foreground_impl);

/// 设备的媒体音量：{"level": 8, "max": 15}。读不到（系统太旧、设备不在线）时返回错误，界面改用音量键
async fn volume_get(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let serial = q.get("serial").cloned().unwrap_or_default();
    let path = format!("/api/volume?serial={}", util::url_encode(&serial));
    let st2 = st.clone();
    local_or_peer(&st, &q, "GET", &path, b"", || async move {
        let v = adb::volume(&st2.cfg.adb, &serial).await.ok_or_else(|| tr!("读不到这台设备的音量", "Cannot read the volume of this device"))?;
        Ok(json!({ "level": v.level, "max": v.max }))
    })
    .await
}

#[derive(serde::Deserialize)]
struct VolumeReq {
    serial: String,
    level: u32,
}
async fn volume_set_impl(st: &AppState, r: VolumeReq) -> Result<serde_json::Value, String> {
    adb::set_volume(&st.cfg.adb, &r.serial, r.level).await?;
    Ok(json!({ "ok": true }))
}
adb_post!(volume_set, VolumeReq, "/api/volume", volume_set_impl);

#[derive(serde::Deserialize)]
struct SaveReq {
    serial: String,
    paths: Vec<String>,
    /// 保存到这台电脑上的哪个文件夹
    dir: String,
}

/// 把设备上的文件保存到这台电脑上指定的文件夹（仅本机请求）：远程电脑上的设备经转发流式取回。
/// 返回保存到的本地路径和失败列表
async fn files_save(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    if !is_local_request(&st, &headers, Some(addr.ip()), &q) {
        return err(StatusCode::FORBIDDEN, tr!("仅本机可执行此操作", "Only local requests can do this"));
    }
    let r: SaveReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    if r.paths.is_empty() {
        return err(StatusCode::BAD_REQUEST, tr!("没有选中文件", "Nothing selected"));
    }
    // 只能写到系统下载文件夹或用户通过选择对话框明确选过的目录
    let approved: Vec<String> = media::load_settings_raw(&st).await.get("save_dirs").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let dir = match files::check_save_dir(&r.dir, &approved) {
        Ok(d) => d,
        Err(e) => return err(StatusCode::FORBIDDEN, e),
    };
    let harmony = is_harmony(&st, &r.serial).await;
    // 源路径在本层按设备类型校验（远程电脑上的设备由对端再校验一次）
    let mut paths = Vec::new();
    for p in &r.paths {
        match files::check_device_path(&st, &r.serial, p, harmony) {
            Ok(p) => paths.push(p),
            Err(e) => return err(StatusCode::BAD_REQUEST, e),
        }
    }
    let (adb, serial) = (st.cfg.adb.clone(), r.serial.clone());
    let peer = match remote_id(&q) {
        Some(id) => match peer_or_404(&st, id).await {
            Ok(p) => Some(p),
            Err(resp) => return resp,
        },
        None => None,
    };
    // 远程电脑上的设备只能取回文件：文件夹整个取回暂不支持（取回来会变成一个普通文件），先问对端哪些是文件夹
    if let Some(peer) = &peer {
        for p in &paths {
            let Some((parent, name)) = p.rsplit_once('/') else { continue };
            let body = json!({"serial": serial, "path": parent}).to_string();
            let Ok((code, b)) = peers::forward(peer, "POST", "/api/files/list", body.as_bytes(), std::time::Duration::from_secs(60)).await else { continue };
            if code != 200 {
                continue;
            }
            let list: serde_json::Value = serde_json::from_slice(&b).unwrap_or_default();
            if list["items"].as_array().is_some_and(|a| a.iter().any(|e| e["dir"] == true && e["name"] == name)) {
                return err(StatusCode::BAD_REQUEST, tr!("远程设备暂不支持整个文件夹保存，请进入文件夹后多选文件", "Saving a whole folder from a device on another computer is not supported yet; open the folder and select the files instead"));
            }
        }
    }
    let result = files::save_local(&paths, &dir, |p, dest| {
        let (adb, serial, harmony, st, peer) = (adb.clone(), serial.clone(), harmony, st.clone(), peer.clone());
        async move {
            if let Some(peer) = peer {
                let target = format!("/api/files/download?serial={}&path={}", util::url_encode(&serial), util::url_encode(&p));
                let resp = peers::forward_download_stream(&peer, &target, std::time::Duration::from_secs(900)).await?;
                peers::save_body_to_file(resp.into_body(), &dest, peers::UPLOAD_MAX).await.map(|_| ())
            } else if ios::matches(&serial) {
                ios::files::download(&st, &serial, &p, &dest).await
            } else if harmony {
                harmony::files::download(&st, &serial, &p, &dest).await
            } else {
                let dest_s = dest.to_string_lossy().into_owned();
                adb::run_timeout(&adb, &["-s", &serial, "pull", &p, &dest_s], std::time::Duration::from_secs(900))
                    .await
                    .map_err(|e| tr!("下载失败：{e}", "Download failed: {e}"))
                    .map(|_| ())
            }
        }
    })
    .await;
    match result {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

/// 弹出“选择文件夹”对话框，返回 {"dir"}；取消时 dir 为 null（仅本机请求）
async fn files_pickdir(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap) -> Response {
    if !is_local_request(&st, &headers, Some(addr.ip()), &HashMap::new()) {
        return err(StatusCode::FORBIDDEN, tr!("仅本机可执行此操作", "Only local requests can do this"));
    }
    match media::pick_folder().await {
        Ok(dir) => {
            if let Some(d) = &dir {
                // 用户明确选过的目录以后才允许“保存到电脑”写入
                let mut v = media::load_settings_raw(&st).await;
                let mut dirs: Vec<serde_json::Value> = v.get("save_dirs").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                let text = serde_json::json!(d.to_string_lossy());
                if !dirs.contains(&text) {
                    dirs.push(text);
                }
                v.insert("save_dirs".into(), serde_json::Value::Array(dirs));
                if let Err(e) = media::save_settings_raw(&st, v).await {
                    return err(StatusCode::INTERNAL_SERVER_ERROR, e);
                }
            }
            Json(json!({ "dir": dir })).into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

/// 保存编辑过的文本文件：带打开时的修改时间和大小，设备上的文件已经变了（或已不存在）就返回 409、不覆盖；带 ?peer= 时转发给远程电脑
async fn files_text(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        return match peers::forward(&peer, "POST", "/api/files/text", &body, std::time::Duration::from_secs(120)).await {
            Ok((code, b)) => peer_reply(code, "application/json".into(), b),
            Err(e) => err(StatusCode::BAD_GATEWAY, e),
        };
    }
    let r: files::TextReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    match files::save_text(&st, r).await {
        Ok(v) => Json(v).into_response(),
        Err(files::TextSaveError::Conflict(m)) => err(StatusCode::CONFLICT, m),
        Err(files::TextSaveError::Other(m)) => err(StatusCode::BAD_REQUEST, m),
    }
}

/// 在文件管理器里显示这台电脑上的一个文件（仅本机请求）：body {"path":"…"}
async fn files_reveal(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>, headers: HeaderMap, body: Bytes) -> Response {
    if !is_local_request(&st, &headers, Some(addr.ip()), &HashMap::new()) {
        return err(StatusCode::FORBIDDEN, tr!("仅本机可执行此操作", "Only local requests can do this"));
    }
    let v: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let path = v.get("path").and_then(|p| p.as_str()).unwrap_or("");
    if path.is_empty() {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 path 参数", "Missing path parameter"));
    }
    match media::reveal_path(path) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

/// 登记一次鸿蒙设备上的安装，返回它的编号 {"job"}；带 ?peer= 时登记在远程电脑上
async fn harmony_install_start(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        return match peers::forward(&peer, "POST", "/api/harmony/install", &body, std::time::Duration::from_secs(30)).await {
            Ok((code, b)) => peer_reply(code, "application/json".into(), b),
            Err(e) => err(StatusCode::BAD_GATEWAY, e),
        };
    }
    let serial = match serde_json::from_slice::<wireless::SerialReq>(&body) {
        Ok(r) => r.serial,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    if !is_harmony(&st, &serial).await {
        return err(StatusCode::BAD_REQUEST, tr!("这台设备不是鸿蒙设备", "This device is not a HarmonyOS device"));
    }
    Json(json!({"job": harmony::install::new_job(&serial, caller(&ident))})).into_response()
}

/// 查询一次安装进行到哪一步：{"state": …, "msg": 结束时的说明}；带 ?peer= 时向远程电脑查询
async fn harmony_install_stage(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Path(job): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        return match peers::get_json(&peer, &format!("/api/harmony/install/{}", util::url_encode(&job))).await {
            Ok(v) => Json(v).into_response(),
            Err(e) => err(StatusCode::NOT_FOUND, e),
        };
    }
    match harmony::install::lookup(&job, caller(&ident).as_deref()) {
        Ok((state, msg)) => Json(json!({"state": state.name(), "msg": msg})).into_response(),
        Err(e) => job_error(e),
    }
}

/// 安装设备上的 APK。鸿蒙设备装得久，转发给远程电脑时等得比别的操作长
async fn files_install(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        return match peers::forward(&peer, "POST", "/api/files/install", &body, std::time::Duration::from_secs(1800)).await {
            Ok((code, b)) => peer_reply(code, "application/json".into(), b),
            Err(e) => err(StatusCode::BAD_GATEWAY, e),
        };
    }
    let r: files::TwoReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let job = match r.job.as_deref() {
        Some(id) => match harmony::install::claim(id, &r.serial, caller(&ident).as_deref()) {
            Ok(job) => Some(job),
            Err(e) => return job_error(e),
        },
        None => None,
    };
    match files::install(&st, r, job).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

/// 上传文件到设备：?path=目录&name=文件名，body 为文件内容（流式接收与转发）
async fn files_upload(State(st): State<Shared>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>, body: axum::body::Body) -> Response {
    let Some(serial) = q.get("serial").filter(|s| !s.is_empty()).cloned() else {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 serial 参数", "Missing serial parameter"));
    };
    let name = q.get("name").map(String::as_str).unwrap_or("file").to_string();
    if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        let path = format!(
            "/api/files/upload?serial={}&path={}&name={}",
            util::url_encode(&serial),
            util::url_encode(q.get("path").map(String::as_str).unwrap_or("")),
            util::url_encode(&name)
        );
        let clen = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok());
        return match peers::post_body_stream(&peer, &path, &[], clen, body, std::time::Duration::from_secs(600)).await {
            Ok(v) => Json(v).into_response(),
            Err(e) => err(StatusCode::BAD_GATEWAY, e),
        };
    }
    let default_dir = if ios::matches(&serial) { "/" } else { "/sdcard" };
    let dir = q.get("path").map(String::as_str).unwrap_or(default_dir).to_string();
    match files::upload_body(&st, &serial, &dir, &name, body).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

/// 从设备下载文件：?path=完整路径。远程电脑流式代理下载，本机设备直接 pull 流式返回
async fn files_download(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(serial) = q.get("serial").filter(|s| !s.is_empty()) else {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 serial 参数", "Missing serial parameter"));
    };
    let Some(path) = q.get("path").filter(|p| !p.is_empty()) else {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 path 参数", "Missing path parameter"));
    };
    if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        let target = format!("/api/files/download?serial={}&path={}", util::url_encode(serial), util::url_encode(path));
        return match peers::forward_download_stream(&peer, &target, std::time::Duration::from_secs(900)).await {
            Ok(resp) => resp,
            Err(e) => err(StatusCode::BAD_GATEWAY, e),
        };
    }
    match files::download(&st, serial, path).await {
        Ok(r) => r,
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

/// 预览 / 缩略图：?serial=&path=&thumb=像素（可选）；带 ?peer= 时转发给远程电脑
async fn files_preview(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, uri: axum::http::Uri) -> Response {
    let Some(serial) = q.get("serial").filter(|s| !s.is_empty()) else {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 serial 参数", "Missing serial parameter"));
    };
    let Some(path) = q.get("path").filter(|p| !p.is_empty()) else {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 path 参数", "Missing path parameter"));
    };
    if let Some(id) = remote_id(&q) {
        let peer = match peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        let query: Vec<String> = util::parse_query(uri.query()).into_iter().filter(|(k, _)| k != "peer" && k != "token").map(|(k, v)| format!("{}={}", util::url_encode(&k), util::url_encode(&v))).collect();
        return match peers::forward_raw(&peer, &format!("/api/files/preview?{}", query.join("&")), std::time::Duration::from_secs(90)).await {
            Ok((code, ct, body)) => peer_reply(code, ct, body),
            Err(e) => err(StatusCode::BAD_GATEWAY, e),
        };
    }
    let thumb = q.get("thumb").and_then(|v| v.parse::<u32>().ok()).map(|v| v.clamp(32, 1024));
    match files::preview(&st, serial, path, thumb).await {
        Ok(r) => r,
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

/// 在本机执行 AI 工具（由收到 MCP 请求的节点转发过来）：{"tool":"tap","args":{"serial":..,..}}
async fn agent_exec(State(st): State<Shared>, Json(body): Json<serde_json::Value>) -> Response {
    let tool = body.get("tool").and_then(|v| v.as_str()).unwrap_or("");
    let args = body.get("args").cloned().unwrap_or(json!({}));
    match agent::exec(&st, tool, &args).await {
        Ok(content) => Json(json!({"content": content})).into_response(),
        Err(e) => Json(json!({"content": [{"type":"text","text": e}], "isError": true})).into_response(),
    }
}

#[derive(serde::Deserialize)]
pub struct PauseReq {
    serial: String,
    paused: bool,
}
async fn ios_setup(State(st): State<Shared>, ident: Option<axum::Extension<access::Ident>>, Query(q): Query<HashMap<String,String>>, body: Bytes) -> Response {
    if let Err(r) = require_manage(&ident) { return r; }
    let serial = q.get("serial").cloned().unwrap_or_default();
    let action = q.get("action").cloned().unwrap_or_default();
    if !ios::matches(&serial) || !matches!(action.as_str(), "status" | "reveal" | "mount_ddi" | "enable_wifi") || (action != "mount_ddi" && !body.is_empty()) {
        return err(StatusCode::BAD_REQUEST, "Invalid iOS request");
    }
    let path = format!("/api/ios/setup?serial={}&action={action}", util::url_encode(&serial));
    let state = st.clone();
    let data = body.clone();
    let secs = if action == "mount_ddi" { 300 } else { 35 };
    local_or_peer(&st, &q, "POST", &path, &body, || async move {
        tokio::time::timeout(std::time::Duration::from_secs(secs), ios::setup::execute(&state, &serial, &action, data))
            .await.map_err(|_| "iOS setup timed out".to_string())?
    }).await
}

async fn agent_pause(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    let st2 = st.clone();
    let b = body.clone();
    local_or_peer(&st, &q, "POST", "/api/agent/pause", &body, || async move {
        let r: PauseReq = serde_json::from_slice(&b).map_err(|e| e.to_string())?;
        st2.agent.set_paused(&r.serial, r.paused);
        Ok(json!({"ok": true, "paused": r.paused}))
    })
    .await
}
adb_post!(apps_action, apps::ActionReq, "/api/apps/action", apps::action);

async fn adb_qr_start(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let st2 = st.clone();
    local_or_peer(&st, &q, "POST", "/api/adb/qr", b"", || async move { wireless::qr_start(st2) }).await
}

async fn adb_qr_status(State(st): State<Shared>, Path(id): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let path = format!("/api/adb/qr/{}", util::url_encode(&id));
    let st2 = st.clone();
    local_or_peer(&st, &q, "GET", &path, b"", || async move {
        wireless::qr_status(&st2, &id)
            .map(|j| serde_json::to_value(j).unwrap_or_default())
            .ok_or_else(|| tr!("任务不存在", "Job not found"))
    })
    .await
}

async fn adb_qr_cancel(State(st): State<Shared>, Path(id): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let path = format!("/api/adb/qr/{}", util::url_encode(&id));
    let st2 = st.clone();
    local_or_peer(&st, &q, "DELETE", &path, b"", || async move {
        wireless::qr_cancel(&st2, &id);
        Ok(json!({"ok": true}))
    })
    .await
}

/// 检查更新（只读；带 ?peer= 时检查远程电脑）
async fn update_check(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    let st2 = st.clone();
    local_or_peer(&st, &q, "GET", "/api/update/check", b"", || async move { update::check(&st2).await }).await
}

/// 下载并安装更新：只在本机执行（远程电脑用 SSH 更新）
async fn update_apply(
    State(st): State<Shared>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !is_local_request(&st, &headers, Some(addr.ip()), &q) {
        return err(StatusCode::FORBIDDEN, tr!("只允许在本机执行更新", "Updates can only be started on the computer itself"));
    }
    match update::apply(&st).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

/// 本机 ~/.ssh 下可用的私钥文件（只列本机，不读远程）
async fn ssh_keys(State(st): State<Shared>, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>) -> Response {
    if !is_local_request(&st, &headers, Some(addr.ip()), &q) {
        return err(StatusCode::FORBIDDEN, tr!("只能在这台电脑上操作", "This can only be done on the computer itself"));
    }
    Json(json!({ "keys": remote::list_keys() })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state() -> Shared {
        test_state_in(std::env::temp_dir().join("droidbridge-test-media"), "test")
    }

    fn test_state_in(data_dir: PathBuf, name: &str) -> Shared {
        test_state_with_adb(data_dir, name, PathBuf::from("adb-not-installed"))
    }

    fn test_state_with_adb(data_dir: PathBuf, name: &str, adb: PathBuf) -> Shared {
        test_state_full(data_dir, name, adb, None)
    }

    fn test_state_full(data_dir: PathBuf, name: &str, adb: PathBuf, token: Option<String>) -> Shared {
        let _ = std::fs::create_dir_all(&data_dir);
        let cfg = Config {
            bind: "127.0.0.1".into(),
            port: 0,
            https_port: 0,
            token,
            name: name.into(),
            adb,
            data_dir,
            server_jar: PathBuf::new(),
            discovery: false,
            media_dir: None,
            open: false,
            allow_hosts: vec![],
            no_plugins: false,
        };
        Arc::new(AppState {
            peers: peers::PeerStore::load(cfg.data_dir.join("peers.json")),
                jobs: std::sync::Mutex::new(HashMap::new()),
            discovery: discovery::Discovery::new(),
            wireless: wireless::Wireless::load(cfg.data_dir.join("wireless.json")),
            uids: std::sync::Mutex::new(HashMap::new()),
            media_dir_override: None,
            agent: agent::AgentState::default(),
            access: access::Access::load(&cfg.data_dir, vec![], &[]),
            plugins: plugins::Plugins::new(&cfg.data_dir),
            mirrors: scrcpy::Mirrors::default(),
            logs: logcat::Hub::default(),
            links: Arc::new(link::Manager::new(Arc::new(link::Tailcat::default()))),
            cfg,
        })
    }

    /// 构建 router 不应 panic（重复 path 会在 .route 时 panic）
    #[test]
    fn media_routes_register_without_panic() {
        let st = test_state();
        let _app = router(st);
    }

    async fn call(app: &Router, from: &str, uri: &str, headers: &[(&str, &str)]) -> u16 {
        use tower::Service;
        let mut b = axum::http::Request::builder().uri(uri);
        if !headers.iter().any(|(k, _)| *k == "host") {
            b = b.header("host", "127.0.0.1:8730");
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let mut req = b.body(axum::body::Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(from.parse::<SocketAddr>().unwrap()));
        let mut svc = app.clone();
        svc.call(req).await.unwrap().status().as_u16()
    }

    /// 访问控制：本机免授权、其他电脑需要授权、其他网站的请求被拦截
    #[tokio::test]
    async fn access_rules() {
        let st = test_state();
        let app = router(st.clone());
        let lan = "192.0.2.10:50000";
        // 本机
        assert_eq!(call(&app, "127.0.0.1:5000", "/api/access", &[]).await, 200);
        assert_eq!(call(&app, "127.0.0.1:5000", "/api/access", &[("origin", "http://127.0.0.1:8730")]).await, 200);
        // 本机浏览器里的其他网站（跨站请求 / WebSocket 劫持）
        assert_eq!(call(&app, "127.0.0.1:5000", "/api/access", &[("origin", "https://evil.example")]).await, 403);
        assert_eq!(call(&app, "127.0.0.1:5000", "/ws/stream?serial=x", &[("origin", "https://evil.example")]).await, 403);
        // DNS 重绑定
        assert_eq!(call(&app, "127.0.0.1:5000", "/api/access", &[("host", "evil.example:8730")]).await, 403);
        // 经本机反向代理转发的请求不算本机
        assert_eq!(call(&app, "127.0.0.1:5000", "/api/access", &[("x-forwarded-for", "192.0.2.10")]).await, 401);
        // 其他电脑：未授权
        assert_eq!(call(&app, lan, "/api/access", &[]).await, 401);
        assert_eq!(call(&app, lan, "/api/devices", &[("authorization", "Bearer wrong")]).await, 401);
        // 公开接口与页面
        assert_eq!(call(&app, lan, "/api/info", &[]).await, 200);
        assert_eq!(call(&app, lan, "/", &[("sec-fetch-site", "cross-site")]).await, 200);
        assert_eq!(call(&app, lan, "/api/pair/request/nope", &[]).await, 200);
        // 授权后可访问；撤销后不能
        let token = st.access.issue("PC", "192.0.2.10", "use");
        assert_eq!(call(&app, lan, &format!("/api/access?token={token}"), &[]).await, 200);
        assert_eq!(call(&app, lan, "/api/access", &[("authorization", &format!("Bearer {token}"))]).await, 200);
        let id = st.access.list()[0].id.clone();
        st.access.revoke(&id);
        assert_eq!(call(&app, lan, &format!("/api/access?token={token}"), &[]).await, 401);
    }

    /// “谁连着这台电脑”：授权的电脑访问过之后出现在列表里，查询者自己标为 you
    #[tokio::test]
    async fn presence_lists_connected_clients() {
        let st = test_state_in(std::env::temp_dir().join(format!("droidbridge-presence-{:08x}", util::random_scid())), "Host");
        let app = router(st.clone());
        let token = st.access.issue("Office Mac", "192.0.2.30", "use");
        assert_eq!(call(&app, "192.0.2.30:5000", &format!("/api/access?token={token}"), &[]).await, 200);
        let (code, v) = call_json(&app, "GET", "/api/presence", json!({})).await;
        assert_eq!(code, 200, "{v}");
        let list = v["list"].as_array().unwrap();
        let mac = list.iter().find(|e| e["name"] == "Office Mac").expect("authorized client listed");
        assert_eq!(mac["you"], false);
        assert_eq!(mac["addr"], "192.0.2.30");
        let me = list.iter().find(|e| e["key"] == "local").expect("local listed");
        assert_eq!(me["you"], true);
        assert_eq!(list[0]["you"], true, "the requester comes first");
        // 以授权电脑的身份查询：它自己是 you
        let mut req = axum::http::Request::builder().uri(format!("/api/presence?token={token}")).header("host", "127.0.0.1:8730").body(axum::body::Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo("192.0.2.30:5000".parse::<SocketAddr>().unwrap()));
        let res = tower::Service::call(&mut app.clone(), req).await.unwrap();
        let b = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        let mac = v["list"].as_array().unwrap().iter().find(|e| e["name"] == "Office Mac").unwrap().clone();
        assert_eq!(mac["you"], true);
    }

    async fn call_json(app: &Router, method: &str, uri: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        use tower::Service;
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:8730")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo("127.0.0.1:5000".parse::<SocketAddr>().unwrap()));
        let mut svc = app.clone();
        let res = svc.call(req).await.unwrap();
        let code = res.status().as_u16();
        let b = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (code, serde_json::from_slice(&b).unwrap_or_default())
    }

    /// 从指定地址、带可选 Bearer 令牌发请求
    async fn from_addr(app: &Router, method: &str, from: &str, uri: &str, token: Option<&str>, body: serde_json::Value) -> (u16, serde_json::Value) {
        use tower::Service;
        let mut b = axum::http::Request::builder().method(method).uri(uri).header("host", "127.0.0.1:8730").header("content-type", "application/json");
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        let mut req = b.body(axum::body::Body::from(body.to_string())).unwrap();
        req.extensions_mut().insert(ConnectInfo(from.parse::<SocketAddr>().unwrap()));
        let res = app.clone().call(req).await.unwrap();
        let code = res.status().as_u16();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (code, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// 权限等级：use 只能用设备，manage 才能管理授权与访问设置
    #[tokio::test]
    async fn use_role_cannot_manage() {
        let st = test_state_in(std::env::temp_dir().join(format!("droidbridge-role-{:08x}", util::random_scid())), "HostRole");
        let app = router(st.clone());
        let (uip, mip) = ("192.0.2.40:5000", "192.0.2.41:5000");
        let use_tok = st.access.issue("Phone", "192.0.2.40", "use");
        let mgr_tok = st.access.issue("Admin", "192.0.2.41", "manage");

        // use：能看自己的身份，也能用普通接口
        let (code, v) = from_addr(&app, "GET", uip, "/api/me", Some(&use_tok), json!({})).await;
        assert_eq!((code, v["manage"].as_bool(), v["local"].as_bool()), (200, Some(false), Some(false)), "{v}");
        let (code, v) = from_addr(&app, "GET", uip, "/api/presence", Some(&use_tok), json!({})).await;
        assert_eq!(code, 200, "{v}");
        // use：管理接口一律 403 manage_required
        for uri in ["/api/clients", "/api/pair/pending"] {
            let (code, v) = from_addr(&app, "GET", uip, uri, Some(&use_tok), json!({})).await;
            assert_eq!((code, v["code"].as_str()), (403, Some("manage_required")), "{uri}: {v}");
        }
        let (code, v) = from_addr(&app, "PUT", uip, "/api/access", Some(&use_tok), json!({"mode": "open"})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("manage_required")), "{v}");
        let (code, v) = from_addr(&app, "POST", uip, "/api/pair/pending/x", Some(&use_tok), json!({"allow": true})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("manage_required")), "{v}");
        let (code, v) = from_addr(&app, "POST", uip, "/api/peers", Some(&use_tok), json!({"addr": "127.0.0.1:1"})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("manage_required")), "{v}");

        // manage：通过
        let (code, v) = from_addr(&app, "GET", mip, "/api/me", Some(&mgr_tok), json!({})).await;
        assert_eq!((code, v["manage"].as_bool()), (200, Some(true)), "{v}");
        let (code, v) = from_addr(&app, "GET", mip, "/api/clients", Some(&mgr_tok), json!({})).await;
        assert_eq!(code, 200, "{v}");
        assert_eq!(v["list"].as_array().unwrap().len(), 2, "{v}");
        assert!(v["list"].as_array().unwrap().iter().any(|c| c["role"] == "use"));
        let (code, _v) = from_addr(&app, "GET", mip, "/api/pair/pending", Some(&mgr_tok), json!({})).await;
        assert_eq!(code, 200);
        // 改权限：use → manage
        let id = st.access.list().iter().find(|c| c.name == "Phone").unwrap().id.clone();
        let (code, v) = from_addr(&app, "PATCH", mip, &format!("/api/clients/{id}"), Some(&mgr_tok), json!({"role": "manage", "name": "Phone 2"})).await;
        assert_eq!((code, v["ok"].as_bool()), (200, Some(true)), "{v}");
        assert_eq!(st.access.client_info(&id).unwrap(), ("Phone 2".to_string(), "manage".to_string()));
        let (code, v) = from_addr(&app, "PATCH", mip, "/api/clients/nope", Some(&mgr_tok), json!({"role": "use"})).await;
        assert_eq!(code, 400, "{v}");
    }

    /// 仅本机模式：局域网请求即使带有效令牌也被拒绝，本机照常
    #[tokio::test]
    async fn local_mode_refuses_lan_even_with_token() {
        let st = test_state_in(std::env::temp_dir().join(format!("droidbridge-localmode-{:08x}", util::random_scid())), "HostLocal");
        let app = router(st.clone());
        let tok = st.access.issue("LAN Mac", "192.0.2.50", "manage");
        st.access.set_mode(access::Mode::Local).unwrap();
        let lan = "192.0.2.50:5000";
        // 普通接口：403 local_only
        let (code, v) = from_addr(&app, "GET", lan, "/api/devices", Some(&tok), json!({})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("local_only")), "{v}");
        // 配对请求与邀请码兑换也一样
        let (code, v) = from_addr(&app, "POST", lan, "/api/pair/request", None, json!({"name": "X"})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("local_only")), "{v}");
        let (code, v) = from_addr(&app, "POST", lan, "/api/pair/redeem", None, json!({"code": "0123456789abcdef0123"})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("local_only")), "{v}");
        // /api/info 仍然公开并报告模式
        let (code, v) = from_addr(&app, "GET", lan, "/api/info", None, json!({})).await;
        assert_eq!((code, v["mode"].as_str()), (200, Some("local")), "{v}");
        // 本机照常
        let (code, v) = from_addr(&app, "GET", "127.0.0.1:5000", "/api/access", None, json!({})).await;
        assert_eq!((code, v["mode"].as_str(), v["mode_forced"].as_bool()), (200, Some("local"), Some(false)), "{v}");
    }

    /// 401 的 code 区分“没带令牌”和“令牌无效”
    #[tokio::test]
    async fn auth_error_codes() {
        let st = test_state_in(std::env::temp_dir().join(format!("droidbridge-errcode-{:08x}", util::random_scid())), "HostErr");
        let app = router(st);
        let lan = "192.0.2.60:5000";
        let (code, v) = from_addr(&app, "GET", lan, "/api/access", None, json!({})).await;
        assert_eq!((code, v["code"].as_str(), v["pair"].as_bool()), (401, Some("unauthorized"), Some(true)), "{v}");
        let (code, v) = from_addr(&app, "GET", lan, "/api/access", Some("wrong"), json!({})).await;
        assert_eq!((code, v["code"].as_str()), (401, Some("token_invalid")), "{v}");
    }

    /// 邀请码：本机生成，对方兑换一次，只有使用权限
    #[tokio::test]
    async fn invite_qr_flow() {
        let st = test_state_in(std::env::temp_dir().join(format!("droidbridge-invite-{:08x}", util::random_scid())), "HostInvite");
        let app = router(st.clone());
        // 局域网 use 令牌不能生成邀请码
        let use_tok = st.access.issue("Phone", "192.0.2.69", "use");
        let (code, v) = from_addr(&app, "POST", "192.0.2.69:5000", "/api/pair/invite", Some(&use_tok), json!({})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("manage_required")), "{v}");
        // 本机生成
        let (code, v) = from_addr(&app, "POST", "127.0.0.1:5000", "/api/pair/invite", None, json!({})).await;
        assert_eq!(code, 200, "{v}");
        let code_s = v["code"].as_str().unwrap().to_string();
        assert_eq!((code_s.len(), v["expires_in"].as_u64()), (20, Some(300)));
        assert!(v["url"].as_str().unwrap().contains(&format!("#invite={code_s}")));
        assert!(v["svg"].as_str().unwrap().contains("<svg"));
        // 兑换一次，再兑换就无效
        let lan = "192.0.2.70:5000";
        let (code, v) = from_addr(&app, "POST", lan, "/api/pair/redeem", None, json!({"code": code_s, "name": "Phone"})).await;
        assert_eq!(code, 200, "{v}");
        let tok = v["token"].as_str().unwrap().to_string();
        let (code, v) = from_addr(&app, "POST", lan, "/api/pair/redeem", None, json!({"code": code_s})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("invite_invalid")), "{v}");
        // 兑换来的是 use 权限
        let (code, v) = from_addr(&app, "GET", lan, "/api/me", Some(&tok), json!({})).await;
        assert_eq!((code, v["manage"].as_bool()), (200, Some(false)), "{v}");
        let (code, _v) = from_addr(&app, "GET", lan, "/api/presence", Some(&tok), json!({})).await;
        assert_eq!(code, 200);
        // 过期
        let (_, v) = from_addr(&app, "POST", "127.0.0.1:5000", "/api/pair/invite", None, json!({})).await;
        let c2 = v["code"].as_str().unwrap().to_string();
        st.access.expire_invites();
        let (code, v) = from_addr(&app, "POST", "192.0.2.71:5000", "/api/pair/redeem", None, json!({"code": c2})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("invite_invalid")), "{v}");
        // 撤销
        let (_, v) = from_addr(&app, "POST", "127.0.0.1:5000", "/api/pair/invite", None, json!({})).await;
        let c3 = v["code"].as_str().unwrap().to_string();
        let (code, _v) = from_addr(&app, "DELETE", "127.0.0.1:5000", &format!("/api/pair/invite/{c3}"), None, json!({})).await;
        assert_eq!(code, 200);
        let (code, v) = from_addr(&app, "POST", "192.0.2.72:5000", "/api/pair/redeem", None, json!({"code": c3})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("invite_invalid")), "{v}");
    }

    /// 拒绝并记住：该地址之后的配对请求直接 403 blocked
    #[tokio::test]
    async fn blocked_requester_is_refused() {
        let st = test_state_in(std::env::temp_dir().join(format!("droidbridge-block-{:08x}", util::random_scid())), "HostBlock");
        let app = router(st.clone());
        let ip = "192.0.2.90:5000";
        let (code, v) = from_addr(&app, "POST", ip, "/api/pair/request", None, json!({"name": "X"})).await;
        assert_eq!(code, 200, "{v}");
        let id = v["id"].as_str().unwrap().to_string();
        let (code, v) = from_addr(&app, "POST", "127.0.0.1:5000", &format!("/api/pair/pending/{id}"), None, json!({"allow": false, "block": true})).await;
        assert_eq!((code, v["ok"].as_bool()), (200, Some(true)), "{v}");
        let (code, v) = from_addr(&app, "POST", ip, "/api/pair/request", None, json!({"name": "X"})).await;
        assert_eq!((code, v["code"].as_str()), (403, Some("blocked")), "{v}");
    }

    /// 同一 IP 连续兑换失败 10 次后返回 429
    #[tokio::test]
    async fn invite_redeem_rate_limit() {
        let st = test_state_in(std::env::temp_dir().join(format!("droidbridge-redeem-{:08x}", util::random_scid())), "HostRedeem");
        let app = router(st);
        let lan = "192.0.2.80:5000";
        for i in 0..10 {
            let (code, v) = from_addr(&app, "POST", lan, "/api/pair/redeem", None, json!({"code": "fedcba9876543210fedc"})).await;
            assert_eq!((code, v["code"].as_str()), (403, Some("invite_invalid")), "第 {i} 次: {v}");
        }
        let (code, v) = from_addr(&app, "POST", lan, "/api/pair/redeem", None, json!({"code": "fedcba9876543210fedc"})).await;
        assert_eq!((code, v["code"].as_str()), (429, Some("too_many")), "{v}");
    }

    /// PUT /api/access 接受 mode 与旧的 open，非法值 400
    #[tokio::test]
    async fn access_mode_api() {
        let st = test_state_in(std::env::temp_dir().join(format!("droidbridge-modeapi-{:08x}", util::random_scid())), "HostMode");
        let app = router(st.clone());
        let (code, v) = from_addr(&app, "PUT", "127.0.0.1:5000", "/api/access", None, json!({"mode": "open"})).await;
        assert_eq!((code, v["mode"].as_str(), v["open"].as_bool()), (200, Some("open"), Some(true)), "{v}");
        let (code, v) = from_addr(&app, "PUT", "127.0.0.1:5000", "/api/access", None, json!({"open": false})).await;
        assert_eq!((code, v["mode"].as_str()), (200, Some("approve")), "{v}");
        let (code, _v) = from_addr(&app, "PUT", "127.0.0.1:5000", "/api/access", None, json!({"mode": "everyone"})).await;
        assert_eq!(code, 400);
        assert_eq!(st.access.mode(), access::Mode::Approve);
    }

    /// 完整流程：A 添加 B → B 要求授权 → A 发起请求 → B 允许 → A 保存专属令牌并能访问 B；B 撤销后 A 不能再访问
    #[tokio::test]
    async fn pairing_end_to_end() {
        let base = std::env::temp_dir().join(format!("droidbridge-pair-{:08x}", util::random_scid()));
        let a = test_state_in(base.join("a"), "A");
        let b = test_state_in(base.join("b"), "B");
        // B 把所有连接都当作来自局域网的其他电脑
        let b_app = router(b.clone()).layer(axum::middleware::map_request(|mut req: Request| async move {
            req.extensions_mut().insert(ConnectInfo("192.0.2.20:40000".parse::<SocketAddr>().unwrap()));
            req
        }));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b_addr = l.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(l, b_app.into_make_service()).await.unwrap() });
        let a_app = router(a.clone());

        let (code, v) = call_json(&a_app, "POST", "/api/peers", json!({"addr": b_addr})).await;
        assert_eq!(code, 403, "{v}");
        assert_eq!(v["need_pair"], true);

        let (code, v) = call_json(&a_app, "POST", "/api/peers/pair", json!({"addr": b_addr})).await;
        assert_eq!(code, 200, "{v}");
        let job = v["job"].as_str().unwrap().to_string();
        assert_eq!(v["name"], "B");
        let pending = b.access.pending_list();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["name"], "A");
        assert_eq!(pending[0]["code"], v["code"]);

        let (_, v) = call_json(&a_app, "GET", &format!("/api/peers/pair/{job}"), json!({})).await;
        assert_eq!(v["state"], "pending");
        b.access.pair_decide(pending[0]["id"].as_str().unwrap(), true, true, false).unwrap();
        let (_, v) = call_json(&a_app, "GET", &format!("/api/peers/pair/{job}"), json!({})).await;
        assert_eq!(v["state"], "done", "{v}");
        let pid = v["peer"]["id"].as_str().unwrap().to_string();
        assert_eq!(b.access.list().len(), 1);

        // 通过 A 访问 B 的接口：已授权
        let (code, v) = call_json(&a_app, "GET", &format!("/api/clients?peer={pid}"), json!({})).await;
        assert_eq!(code, 200, "{v}");
        assert_eq!(v["list"][0]["name"], "A");

        // 在 A 的界面里修改 B 的访问设置（B 可能没有界面）
        let (code, v) = call_json(&a_app, "PUT", &format!("/api/access?peer={pid}"), json!({"discoverable": false, "open": true})).await;
        assert_eq!(code, 200, "{v}");
        assert!(!b.access.is_discoverable() && b.access.is_open());
        let (_, v) = call_json(&a_app, "GET", &format!("/api/access?peer={pid}"), json!({})).await;
        assert_eq!(v["open"], true, "{v}");
        b.access.set_open(false).unwrap();

        // B 撤销后 A 不能再访问；对方的 401 不能原样转给浏览器（否则浏览器会反复要本机令牌）
        b.access.revoke(&b.access.list()[0].id);
        let (code, v) = call_json(&a_app, "GET", &format!("/api/clients?peer={pid}"), json!({})).await;
        assert_eq!(code, 502, "{v}");
        assert!(v.get("pair").is_none(), "{v}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 1.2.4 验证：未授权外部请求访问 /api/info 不泄露网卡 IP 列表，且经反向代理或非回环 IP 禁止签发访问令牌
    #[tokio::test]
    async fn info_redacts_ips_for_unauthenticated_callers_and_guards_clients_issue() {
        use tower::Service;
        let dir = std::env::temp_dir().join(format!("droidbridge-infosec-{:08x}", util::random_scid()));
        let st = test_state_in(dir.clone(), "HostSec");
        let app = router(st.clone());

        let (code, local) = from_addr(&app, "GET", "127.0.0.1:5000", "/api/info", None, json!({})).await;
        assert_eq!(code, 200);
        assert_eq!(local["mcp_stdio"]["pid"], std::process::id());

        // 1) 局域网未授权请求 /api/info：能拿到基本信息供配对使用，但 ips 为空数组
        let mut req = axum::http::Request::builder().uri("/api/info").header("host", "192.0.2.1:8730").body(axum::body::Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo("192.0.2.55:50000".parse::<SocketAddr>().unwrap()));
        let res = app.clone().call(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(res.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(v["ips"], json!([]));
        assert!(v.get("mcp_stdio").is_none());

        // 2) 授权令牌访问 /api/info：允许读取 ips
        let tok = st.access.issue("Trusted", "192.0.2.55", "use");
        let mut req2 = axum::http::Request::builder()
            .uri(format!("/api/info?token={tok}"))
            .header("host", "192.0.2.1:8730")
            .body(axum::body::Body::empty())
            .unwrap();
        req2.extensions_mut().insert(ConnectInfo("192.0.2.55:50000".parse::<SocketAddr>().unwrap()));
        let res2 = app.clone().call(req2).await.unwrap();
        let v2: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(res2.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(v2["ips"], json!(util::local_ips()));
        assert!(v2.get("mcp_stdio").is_none());

        // 3) 即使源 IP 是 127.0.0.1，只要带 X-Forwarded-For 反向代理头（即使附带客户端 token），也绝不允许调用 POST /api/clients 签发新令牌
        let mut req3 = axum::http::Request::builder()
            .method("POST")
            .uri("/api/clients")
            .header("host", "127.0.0.1:8730")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {tok}"))
            .header("x-forwarded-for", "192.0.2.99")
            .body(axum::body::Body::from(r#"{"name":"evil"}"#))
            .unwrap();
        req3.extensions_mut().insert(ConnectInfo("127.0.0.1:5000".parse::<SocketAddr>().unwrap()));
        let res3 = app.clone().call(req3).await.unwrap();
        assert_eq!(res3.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 启用 --token 时，本机界面用 ?token= 也能生成访问令牌
    #[tokio::test]
    async fn clients_issue_accepts_query_token() {
        use tower::Service;
        let dir = std::env::temp_dir().join(format!("droidbridge-issue-{:08x}", util::random_scid()));
        let st = test_state_full(dir.clone(), "HostTok", PathBuf::from("adb-not-installed"), Some("s3cret".into()));
        let app = router(st);
        let call = |uri: &str| {
            let mut req = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", "127.0.0.1:8730")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"name":"cli"}"#))
                .unwrap();
            req.extensions_mut().insert(ConnectInfo("127.0.0.1:5000".parse::<SocketAddr>().unwrap()));
            app.clone().call(req)
        };
        assert_eq!(call("/api/clients?token=s3cret").await.unwrap().status(), StatusCode::OK);
        assert_ne!(call("/api/clients?token=wrong").await.unwrap().status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SSH 私钥列表只给本机：局域网（即使令牌有效）403，回环地址 200
    #[tokio::test]
    async fn ssh_keys_are_local_only() {
        use tower::Service;
        let dir = std::env::temp_dir().join(format!("droidbridge-sshkeys-{:08x}", util::random_scid()));
        let st = test_state_in(dir.clone(), "HostSsh");
        let tok = st.access.issue("LAN", "192.0.2.66", "use");
        let app = router(st);
        let call = |from: &str, auth: Option<String>| {
            let mut b = axum::http::Request::builder().method("GET").uri("/api/ssh/keys").header("host", "127.0.0.1:8730");
            if let Some(a) = auth {
                b = b.header("authorization", a);
            }
            let mut req = b.body(axum::body::Body::empty()).unwrap();
            req.extensions_mut().insert(ConnectInfo(from.parse::<SocketAddr>().unwrap()));
            app.clone().call(req)
        };
        let lan = call("192.0.2.66:5000", Some(format!("Bearer {tok}"))).await.unwrap();
        assert_eq!(lan.status(), StatusCode::FORBIDDEN, "局域网不能读本机私钥");
        let local = call("127.0.0.1:5000", None).await.unwrap();
        assert_eq!(local.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// MCP 的传文件 / 安装工具用的是本机路径：局域网调用被拒绝，本机调用能通过这层检查
    #[tokio::test]
    async fn mcp_file_tools_need_manage() {
        use tower::Service;
        let dir = std::env::temp_dir().join(format!("droidbridge-mcp-{:08x}", util::random_scid()));
        let st = test_state_in(dir.clone(), "HostMcp");
        let use_tok = st.access.issue("LAN", "192.0.2.77", "use");
        let manage_tok = st.access.issue("Boss", "192.0.2.78", "manage");
        let app = router(st);
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "pull_file", "arguments": {"remote": "/sdcard/a.jpg", "local": "/tmp/a.jpg"}}
        })
        .to_string();
        let call = |from: &str, auth: Option<String>| {
            let mut b = axum::http::Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "127.0.0.1:8730")
                .header("content-type", "application/json");
            if let Some(a) = auth {
                b = b.header("authorization", a);
            }
            let mut req = b.body(axum::body::Body::from(body.clone())).unwrap();
            req.extensions_mut().insert(ConnectInfo(from.parse::<SocketAddr>().unwrap()));
            app.clone().call(req)
        };
        let text = |v: &serde_json::Value| v["result"]["content"][0]["text"].as_str().unwrap_or("").to_string();
        let denied = |t: &str| t.contains("管理权限") || t.contains("Managing this computer");
        // 只有“使用”权限的电脑：不能传文件 / 装 APK
        let lan = call("192.0.2.77:5000", Some(format!("Bearer {use_tok}"))).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(lan.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(v["result"]["isError"], true, "{v}");
        assert!(denied(&text(&v)), "{}", text(&v));
        // 有“管理”权限的远程电脑：照常可用（没有设备，报“没有设备”而不是权限不足）
        let lan = call("192.0.2.78:5000", Some(format!("Bearer {manage_tok}"))).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(lan.into_body(), 65536).await.unwrap()).unwrap();
        assert!(!denied(&text(&v)), "{}", text(&v));
        // 本机不需要令牌
        let local = call("127.0.0.1:5000", None).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(local.into_body(), 65536).await.unwrap()).unwrap();
        assert!(!denied(&text(&v)), "{}", text(&v));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同步操作：连在一组的设备，一台上的按下 / 移动 / 抬起按顺序同步到正在投屏的远程设备，并在它的画面上显示扩散圈
    #[tokio::test]
    async fn linked_devices_relay_full_gestures_to_remote_mirror() {
        let dir = std::env::temp_dir().join(format!("droidbridge-link-{:08x}", util::random_scid()));
        let st = test_state_in(dir.clone(), "HostLink");
        st.plugins.load();
        let ph = st.plugins.get("group-control").unwrap();
        st.plugins.set_state(&ph, plugins::PluginState::Running, None);
        *ph.link.lock().unwrap() = vec!["S1".into(), "pc/S2".into()];
        let (mut rx, tx) = st.plugins.remote_attach("pc/S2");
        let mut events = st.plugins.subscribe();

        let touch = |action: u8, x: i32| control::Ctl::Touch { action, id: -1, x, y: 500, w: 1080, h: 2400, p: 1.0, buttons: 0 };
        for (a, x) in [(0, 100), (2, 200), (2, 300), (1, 400)] {
            st.plugins.on_user_ctl(&st, "S1", &touch(a, x), None);
        }
        st.plugins.on_user_ctl(&st, "S1", &control::Ctl::Text { text: "hi".into() }, None);
        let mut got = Vec::new();
        while let Ok(c) = rx.try_recv() {
            got.push(match c {
                control::Ctl::Touch { action, x, .. } => format!("t{action}:{x}"),
                control::Ctl::Text { text } => format!("text:{text}"),
                other => format!("{other:?}"),
            });
        }
        assert_eq!(got, vec!["t0:100", "t2:200", "t2:300", "t1:400", "text:hi"]);
        let ev = events.try_recv().expect("应发出扩散圈事件");
        let v: serde_json::Value = serde_json::from_str(&ev.text).unwrap();
        assert_eq!((v["type"].as_str(), v["serial"].as_str()), (Some("ripple"), Some("pc/S2")));

        // 不在组里的设备、组被清空后都不再同步
        st.plugins.on_user_ctl(&st, "S3", &touch(0, 1), None);
        *ph.link.lock().unwrap() = vec![];
        st.plugins.on_user_ctl(&st, "S1", &touch(0, 1), None);
        assert!(rx.try_recv().is_err());
        st.plugins.remote_detach("pc/S2", &tx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 按设备保存的投屏参数：本机保存后读取一致，清除后消失；需要管理权限；写到远程电脑时落在它的 settings.json 里
    #[tokio::test]
    async fn device_quality_settings_roundtrip() {
        use tower::Service;
        let base = std::env::temp_dir().join(format!("droidbridge-devq-{:08x}", util::random_scid()));
        let _ = std::fs::create_dir_all(&base);
        let a = test_state_in(base.join("a"), "NodeA");
        let b = test_state_in(base.join("b"), "NodeB");
        let b_token = b.access.issue("NodeA", "127.0.0.1", "manage");
        let b_use = b.access.issue("Viewer", "127.0.0.2", "use");
        let b_app = router(b.clone()).layer(axum::middleware::map_request(|mut req: Request| async move {
            req.extensions_mut().insert(ConnectInfo("192.0.2.88:41000".parse::<SocketAddr>().unwrap()));
            req
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b_addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(listener, b_app.into_make_service()).await.unwrap() });
        let pid = save_peer(&a, None, &b_addr, "NodeB", Some(b_token)).await.unwrap()["id"].as_str().unwrap().to_string();
        let app = router(a.clone());
        let call = |method: &str, uri: &str, body: &str, auth: Option<String>| {
            let mut b = axum::http::Request::builder().method(method).uri(uri).header("host", "127.0.0.1:8730").header("content-type", "application/json");
            if let Some(a) = auth {
                b = b.header("authorization", a);
            }
            let mut req = b.body(axum::body::Body::from(body.to_string())).unwrap();
            req.extensions_mut().insert(ConnectInfo("127.0.0.1:5000".parse::<SocketAddr>().unwrap()));
            app.clone().call(req)
        };
        let body = axum::body::to_bytes;
        // 本机：保存、读取、合并更新、清除
        let r = call("PUT", "/api/device-settings/uid1", r#"{"size":"1920","rate":"4000000","fps":"30"}"#, None).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{}
{}", r.status(), std::fs::read_to_string(base.join("a/settings.json")).unwrap_or_default());
        let r = call("PUT", "/api/device-settings/uid1", r#"{"fps":"60"}"#, None).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body(call("GET", "/api/device-settings", "", None).await.unwrap().into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(v, json!({"uid1": {"size": "1920", "rate": "4000000", "fps": "60"}}));
        // 设置里的其他项不受影响
        let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(base.join("a/settings.json")).unwrap()).unwrap();
        assert!(raw.get("device_quality").is_some());
        let r = call("PUT", "/api/device-settings/uid1", "{}", None).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body(call("GET", "/api/device-settings", "", None).await.unwrap().into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(v, json!({}), "清除后为空");
        // 非法的值与标识
        assert_eq!(call("PUT", "/api/device-settings/uid1", r#"{"rate":"1"}"#, None).await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(call("PUT", "/api/device-settings/a%2Fb", "{}", None).await.unwrap().status(), StatusCode::BAD_REQUEST);
        // 远程电脑：写在 NodeB 上；NodeB 要求管理权限（“使用”权限的令牌被拒绝）
        let pid_enc = format!("?peer={pid}");
        let r = call("PUT", &format!("/api/device-settings/uid2{pid_enc}"), r#"{"rate":"2000000"}"#, None).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "经本机（管理权限）写到远程电脑");
        let raw_b: serde_json::Value = serde_json::from_slice(&std::fs::read(base.join("b/settings.json")).unwrap()).unwrap();
        assert_eq!(raw_b["device_quality"]["uid2"]["rate"], "2000000", "落在远程电脑的 settings.json");
        let v: serde_json::Value = serde_json::from_slice(&body(call("GET", &format!("/api/device-settings{pid_enc}"), "", None).await.unwrap().into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(v["uid2"]["rate"], "2000000", "从远程电脑读取");
        let (code, _) = peers::http_request_token(&b_addr, "PUT", "/api/device-settings/uid9", Some(&b_use), br#"{"rate":"2000000"}"#, std::time::Duration::from_secs(5)).await.unwrap();
        assert_eq!(code, 403, "只有“使用”权限不能修改");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 流式保存请求体超过上限时中止并删除文件
    #[tokio::test]
    async fn save_body_enforces_limit() {
        let dir = std::env::temp_dir().join(format!("droidbridge-limit-{:08x}", util::random_scid()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("x.bin");
        let ok = peers::save_body_to_file(axum::body::Body::from(vec![1u8; 100]), &f, 100).await;
        assert_eq!(ok, Ok(100));
        let big = peers::save_body_to_file(axum::body::Body::from(vec![1u8; 101]), &f, 100).await;
        assert!(big.is_err());
        assert!(!f.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 1.2.1 & 1.2.3 端到端测试：流式分块上传转发（A → B）与远程节点设备文件流式下载（含 Content-Disposition 保留）
    #[tokio::test]
    async fn streaming_upload_and_remote_files_download_end_to_end() {
        use tower::Service;
        let base = std::env::temp_dir().join(format!("droidbridge-stream-{:08x}", util::random_scid()));
        let _ = std::fs::create_dir_all(&base);

        // 在 B 上放置一个模拟 adb 脚本：pull 时生成 192 KB 测试文件，满足 files::download 真实执行路径
        let sample_src = base.join("sample_device_file.bin");
        let expected_dl: Vec<u8> = (0..(192 * 1024)).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
        std::fs::write(&sample_src, &expected_dl).unwrap();

        let fake_adb = if cfg!(windows) {
            let p = base.join("fake-adb.cmd");
            // 参数: -s S1 pull /sdcard/Download/demo.mp4 <local_dest>
            let script = format!("@echo off\r\nif \"%~3\"==\"pull\" (\r\n  copy /y \"{}\" \"%~5\" >nul\r\n  exit /b 0\r\n)\r\nexit /b 0\r\n", sample_src.display());
            std::fs::write(&p, script).unwrap();
            p
        } else {
            let p = base.join("fake-adb.sh");
            let script = format!("#!/bin/sh\nif [ \"$3\" = \"pull\" ]; then cp \"{}\" \"$5\"; exit 0; fi\nexit 0\n", sample_src.display());
            std::fs::write(&p, script).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755));
            }
            p
        };

        let a = test_state_in(base.join("a"), "NodeA");
        let b = test_state_with_adb(base.join("b"), "NodeB", fake_adb);

        let b_token = b.access.issue("NodeA", "127.0.0.1", "manage");
        let b_app = router(b.clone()).layer(axum::middleware::map_request(|mut req: Request| async move {
            req.extensions_mut().insert(ConnectInfo("192.0.2.88:41000".parse::<SocketAddr>().unwrap()));
            req
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let b_addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move { axum::serve(listener, b_app.into_make_service()).await.unwrap() });

        let peer_res = save_peer(&a, None, &b_addr, "NodeB", Some(b_token)).await.expect("save_peer");
        let pid = peer_res["id"].as_str().unwrap().to_string();
        let a_app = router(a.clone());

        // 1) 测试未知 Content-Length 的多分块流式上传经 A 转发到 B（Transfer-Encoding: chunked → B 流式落盘）
        let upload_chunks: Vec<Vec<u8>> = (0..8).map(|c| vec![b'A' + c; 32 * 1024]).collect();
        let expected_up: Vec<u8> = upload_chunks.iter().flatten().copied().collect();
        let body_stream = futures_util::stream::iter(upload_chunks.into_iter().map(Ok::<Vec<u8>, std::io::Error>));
        let mut up_req = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/api/plugins/upload?peer={pid}&name=test_bundle.apk"))
            .header("host", "127.0.0.1:8730")
            .body(axum::body::Body::from_stream(body_stream))
            .unwrap();
        up_req.extensions_mut().insert(ConnectInfo("127.0.0.1:5000".parse::<SocketAddr>().unwrap()));
        let up_res = a_app.clone().call(up_req).await.unwrap();
        assert_eq!(up_res.status(), StatusCode::OK);
        let up_json: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(up_res.into_body(), 65536).await.unwrap()).unwrap();
        let saved_on_b = PathBuf::from(up_json["path"].as_str().expect("returned path on B"));
        assert_eq!(std::fs::read(&saved_on_b).unwrap(), expected_up, "流式级联上传后的文件内容应字节级一致");

        // 2) 测试远程节点设备文件流式下载 `/api/files/download?peer=<pid>&serial=S1&path=/sdcard/Download/demo.mp4`
        let mut dl_req = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/api/files/download?peer={pid}&serial=S1&path=/sdcard/Download/demo.mp4"))
            .header("host", "127.0.0.1:8730")
            .body(axum::body::Body::empty())
            .unwrap();
        dl_req.extensions_mut().insert(ConnectInfo("127.0.0.1:5000".parse::<SocketAddr>().unwrap()));
        let dl_res = a_app.clone().call(dl_req).await.unwrap();
        assert_eq!(dl_res.status(), StatusCode::OK);
        let disp = dl_res
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(disp.contains("demo.mp4"), "应保留远程文件下载的 Content-Disposition 文件名: {disp}");
        let dl_bytes = axum::body::to_bytes(dl_res.into_body(), 1 << 20).await.unwrap();
        assert_eq!(dl_bytes.as_ref(), expected_dl.as_slice(), "流式代理下载的文件内容应完整无损");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn etag_revalidation() {
        let mut h = HeaderMap::new();
        assert!(!etag_matches(&h), "没有 If-None-Match");
        assert_eq!(etag().matches('"').count(), 2, "ETag 带引号");
        h.insert(header::IF_NONE_MATCH, etag().parse().unwrap());
        assert!(etag_matches(&h));
        h.insert(header::IF_NONE_MATCH, format!("W/{}", etag()).parse().unwrap());
        assert!(etag_matches(&h), "弱校验值同样命中");
        h.insert(header::IF_NONE_MATCH, format!("\"other\", {}", etag()).parse().unwrap());
        assert!(etag_matches(&h), "列表里有一个命中即可");
        h.insert(header::IF_NONE_MATCH, "*".parse().unwrap());
        assert!(etag_matches(&h));
        h.insert(header::IF_NONE_MATCH, "\"other\"".parse().unwrap());
        assert!(!etag_matches(&h));
        h.insert(header::IF_NONE_MATCH, format!("\"{}-x\"", env!("CARGO_PKG_VERSION")).parse().unwrap());
        assert!(!etag_matches(&h), "版本相同但构建不同");
    }
}
