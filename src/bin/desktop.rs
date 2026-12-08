//! DroidBridge 桌面版：独立窗口，内置服务端，同时作为局域网节点。
//! Windows 使用 WebView2，macOS 使用 WKWebView，Linux 使用 WebKitGTK。

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use droidbridge::{tr, Config, StartError};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon, ResizeDirection, UserAttentionType, WindowBuilder};
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

fn main() {
    // 插件宿主进程（--plugin-host）：同步运行，不创建任何窗口
    if droidbridge::plugin_host::hook() {
        return;
    }
    // 作为 SSH_ASKPASS 被 ssh 调用时，只输出密码后退出
    if droidbridge::remote::askpass_hook() {
        return;
    }
    let raw: Vec<String> = std::env::args().skip(1).collect();
    // `--webview` 只影响窗口用哪个壳，不进入 Config 的解析
    let force_webview = raw.iter().any(|a| a == "--webview")
        || std::env::var("DROIDBRIDGE_WEBVIEW").map(|v| v == "1").unwrap_or(false);
    let args: Vec<String> = raw.into_iter().filter(|a| a != "--webview").collect();
    let cfg = match Config::from_args(args.clone()) {
        Ok(Some(c)) => Ok(c),
        Ok(None) => Err(droidbridge::help().to_string()),
        Err(e) => Err(e),
    };
    let data_dir = cfg.as_ref().map(|c| c.data_dir.clone()).unwrap_or_else(|_| droidbridge::default_data_dir());
    let _ = std::fs::create_dir_all(&data_dir);
    init_log(&data_dir);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let target = match cfg {
        Ok(cfg) => match rt.block_on(launch(cfg, args)) {
            // 已有一个 DroidBridge 在运行，并且已经把它的窗口显示出来了
            Ok(None) => return,
            Ok(Some(url)) => Ok(url),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    };
    if let Err(e) = &target {
        tracing::error!("startup failed: {e}");
    }

    // 有 Chrome / Edge 就用它的 app 窗口（和 Pane 同一套做法）：WebView2 解不了 iPhone 的
    // HEVC，而 Chrome / Edge 可以。没有可用的浏览器时退回内置的 WebView2 窗口。
    // `--webview`（或 DROIDBRIDGE_WEBVIEW=1）强制使用 WebView2（有托盘、自绘标题栏）。
    if let (Ok(url), false) = (&target, force_webview) {
        if let Some(browser) = find_chromium() {
            // Chrome 窗口里没有 window.ipc：窗口控制改走本机 HTTP（网页据此画自己的标题栏）
            #[cfg(windows)]
            {
                droidbridge::set_window_hook(win_command);
                let url = format!("{url}&shell=chrome");
                let code = run_chrome_shell(&browser, &url, &data_dir);
                drop(rt);
                std::process::exit(code);
            }
            #[cfg(not(windows))]
            {
                let code = run_chrome_shell(&browser, url, &data_dir);
                drop(rt);
                std::process::exit(code);
            }
        }
        tracing::warn!("no Chrome / Edge found; falling back to the built-in WebView2 window");
    }

    if let Err(e) = run_window(target, &data_dir) {
        tracing::error!("cannot create window: {e}");
        eprintln!("{e}");
    }
    drop(rt);
}

// ---------------------------------------------------------------- Chrome app 窗口

/// 接管到的 Chrome 窗口句柄（0 = 还没找到）
static APP_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// 等 Chrome 把窗口建出来，去掉系统标题栏（保留可缩放边框），记下句柄。
///
/// **持续看守**：Chrome 在窗口初始化/激活/最大化之后可能把 WS_CAPTION 加回来，
/// 只剥一次不够，所以这里一直循环（300ms 一次，代价可以忽略）。
///
/// 两种找法：
/// 1. 按子进程 pid —— 正常情况，窗口就是这个进程画的；
/// 2. 按标题 + 窗口类名兜底 —— 同一份 `--user-data-dir` 已有 Chrome 在跑时，
///    新窗口由**已有的**进程创建，pid 就不再是我们的子进程了。
#[cfg(windows)]
fn adopt_window(pid: u32) {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    unsafe extern "system" fn cb_pid(h: HWND, l: LPARAM) -> i32 {
        unsafe {
            let ctx = &mut *(l as *mut (u32, Option<HWND>));
            let mut wpid = 0u32;
            GetWindowThreadProcessId(h, &mut wpid);
            if wpid == ctx.0 && IsWindowVisible(h) != 0 && GetWindowTextLengthW(h) > 0 {
                ctx.1 = Some(h);
                return 0;
            }
            1
        }
    }

    unsafe extern "system" fn cb_title(h: HWND, l: LPARAM) -> i32 {
        unsafe {
            let ctx = &mut *(l as *mut Option<HWND>);
            if IsWindowVisible(h) == 0 || GetWindowTextLengthW(h) <= 0 {
                return 1;
            }
            let mut cls = [0u16; 64];
            let cgot = GetClassNameW(h, cls.as_mut_ptr(), cls.len() as i32);
            let class = String::from_utf16_lossy(&cls[..cgot.max(0) as usize]);
            // 只认 Chromium 的窗口类，避免把资源管理器等同样叫 DroidBridge 的窗口当成目标
            if class != "Chrome_WidgetWin_1" && class != "Chrome_WidgetWin_0" {
                return 1;
            }
            let n = GetWindowTextLengthW(h) as usize;
            let mut buf = vec![0u16; n + 2];
            let got = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
            if got <= 0 {
                return 1;
            }
            if String::from_utf16_lossy(&buf[..got as usize]).to_ascii_lowercase().starts_with("droidbridge") {
                *ctx = Some(h);
                return 0;
            }
            1
        }
    }

    loop {
        let mut ctx: (u32, Option<HWND>) = (pid, None);
        unsafe { EnumWindows(Some(cb_pid), &mut ctx as *mut _ as LPARAM) };
        let mut found = ctx.1;
        if found.is_none() {
            let mut t: Option<HWND> = None;
            unsafe { EnumWindows(Some(cb_title), &mut t as *mut _ as LPARAM) };
            found = t;
        }
        if let Some(h) = found {
            let style = unsafe { GetWindowLongW(h, GWL_STYLE) as u32 };
            if style & WS_CAPTION != 0 {
                unsafe {
                    // 只去掉标题栏，保留 WS_THICKFRAME —— 这样系统仍然处理边缘缩放，
                    // 网页只需要补上边那条（见 titlebar.js 的 tb-edge）
                    SetWindowLongW(h, GWL_STYLE, (style & !WS_CAPTION) as i32);
                    SetWindowPos(h, std::ptr::null_mut(), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
                }
                tracing::info!("chrome title bar removed: {h:?}");
            }
            if APP_HWND.swap(h as isize, Ordering::Relaxed) != h as isize {
                tracing::info!("chrome window adopted: {h:?}");
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

/// 窗口控制（网页的标题栏通过 /api/app/window 调进来）
#[cfg(windows)]
fn win_command(cmd: &str) -> Option<serde_json::Value> {
    use serde_json::json;
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    let raw = APP_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return Some(json!({"ok": false}));
    }
    let h = raw as HWND;
    unsafe {
        match cmd {
            "min" => {
                ShowWindow(h, SW_MINIMIZE);
                Some(json!({"ok": true}))
            }
            "max" => {
                if IsZoomed(h) != 0 {
                    ShowWindow(h, SW_RESTORE);
                } else {
                    ShowWindow(h, SW_MAXIMIZE);
                }
                Some(json!({"ok": true, "max": IsZoomed(h) != 0}))
            }
            "close" => {
                PostMessageW(h, WM_CLOSE, 0, 0);
                Some(json!({"ok": true}))
            }
            "drag" => {
                ReleaseCapture();
                SendMessageW(h, WM_NCLBUTTONDOWN, HTCAPTION as usize, 0);
                Some(json!({"ok": true}))
            }
            "state" => Some(json!({
                "ok": true,
                "max": IsZoomed(h) != 0,
                "focus": GetForegroundWindow() == h,
            })),
            c if c.starts_with("resize:") => {
                let hit = match &c["resize:".len()..] {
                    "n" => HTTOP,
                    "s" => HTBOTTOM,
                    "e" => HTRIGHT,
                    "w" => HTLEFT,
                    "nw" => HTTOPLEFT,
                    "ne" => HTTOPRIGHT,
                    "sw" => HTBOTTOMLEFT,
                    "se" => HTBOTTOMRIGHT,
                    _ => return None,
                };
                ReleaseCapture();
                SendMessageW(h, WM_NCLBUTTONDOWN, hit as usize, 0);
                Some(json!({"ok": true}))
            }
            _ => None,
        }
    }
}

/// 找 Chrome（其次 Edge）。
fn find_chromium() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    {
        let mut cands = Vec::new();
        for base in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            let Some(dir) = std::env::var_os(base) else { continue };
            let dir = std::path::PathBuf::from(dir);
            cands.push(dir.join(r"Google\Chrome\Application\chrome.exe"));
            cands.push(dir.join(r"Microsoft\Edge\Application\msedge.exe"));
        }
        for c in cands {
            if c.is_file() {
                return Some(c);
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        for p in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ] {
            let pb = std::path::PathBuf::from(p);
            if pb.is_file() {
                return Some(pb);
            }
        }
        None
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let path = std::env::var_os("PATH")?;
        for name in ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "microsoft-edge"] {
            for dir in std::env::split_paths(&path) {
                let p = dir.join(name);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }
}

/// 用 Chrome / Edge 的 `--app` 模式开一个没有地址栏的窗口，等它关掉再退出。
///
/// 好处：iOS 投屏的 HEVC 能解（WebView2 不能），界面和浏览器里完全一样。
/// 代价：窗口是浏览器的，所以没有托盘图标，也没有自绘标题栏——需要这些就用 `--webview`。
fn run_chrome_shell(browser: &std::path::Path, url: &str, data_dir: &std::path::Path) -> i32 {
    let profile = data_dir.join("chrome-app");
    let _ = std::fs::create_dir_all(&profile);
    let mut cmd = std::process::Command::new(browser);
    cmd.arg(format!("--app={url}"))
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--window-size=1280,880")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        // 面板里的网站和单独窗口里的同一网站共用登录状态
        .arg("--disable-features=ThirdPartyStoragePartitioning,PartitionedCookies");
    // 调试构建开一个 CDP 端口，方便排查（发布版不带）
    if cfg!(debug_assertions) {
        cmd.arg("--remote-debugging-port=9333");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    tracing::info!("opening {} --app={url}", browser.display());
    match cmd.spawn() {
        Ok(mut child) => {
            // 去掉系统标题栏（网页会用自绘标题栏）
            #[cfg(windows)]
            {
                let pid = child.id();
                if pid != 0 {
                    std::thread::spawn(move || adopt_window(pid));
                }
            }
            let status = child.wait();
            tracing::info!("browser window closed: {status:?}");
            0
        }
        Err(e) => {
            tracing::error!("cannot start {}: {e}", browser.display());
            eprintln!("{}", tr!("无法启动浏览器：{e}", "Cannot start the browser: {e}", e = e));
            1
        }
    }
}

/// 启动内置服务；端口被另一个 DroidBridge 占用时：它是桌面版就让它显示窗口（返回 None），
/// 否则直接连接它；被其他程序占用时改用随机端口。
async fn launch(cfg: Config, args: Vec<String>) -> Result<Option<String>, String> {
    let port = cfg.port;
    let token = cfg.token.clone();
    match droidbridge::start(cfg).await {
        Ok(s) => {
            tracing::info!("server started: http://127.0.0.1:{}", s.port);
            Ok(Some(format!("http://127.0.0.1:{}/?app=desktop&lang={}", s.port, droidbridge::i18n::code())))
        }
        Err(StartError::AddrInUse(_)) => {
            let addr = format!("127.0.0.1:{port}");
            if droidbridge::probe(&addr).await {
                // 已在运行的桌面版（可能缩在托盘里）：让它显示窗口，本进程退出。
                // Windows 只允许前台进程把别的窗口切到前面：先把这个权限让给它
                #[cfg(windows)]
                unsafe {
                    use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};
                    AllowSetForegroundWindow(ASFW_ANY);
                }
                if droidbridge::request_show(&addr, token.as_deref()).await {
                    tracing::info!("DroidBridge is already running on port {port}; showed its window");
                    return Ok(None);
                }
                tracing::info!("DroidBridge is already running on port {port}; connecting to it");
                return Ok(Some(format!("http://127.0.0.1:{port}/?app=desktop&lang={}", droidbridge::i18n::code())));
            }
            tracing::warn!("port {port} is used by another program; using a random port (other computers cannot add this one)");
            let mut cfg = Config::from_args(args).ok().flatten().ok_or_else(|| tr!("参数错误", "Invalid arguments"))?;
            cfg.port = 0;
            cfg.https_port = 0;
            let s = droidbridge::start(cfg).await.map_err(|e| e.to_string())?;
            Ok(Some(format!("http://127.0.0.1:{}/?app=desktop&lang={}", s.port, droidbridge::i18n::code())))
        }
        Err(e) => Err(e.to_string()),
    }
}

/// 网页标题栏发来的窗口操作（window.ipc.postMessage）
#[derive(Debug)]
enum WinCmd {
    Drag,
    Minimize,
    ToggleMaximize,
    /// 标题栏的关闭按钮（按“关闭窗口时”的设置处理）
    Close,
    /// 关闭确认对话框的选择：最小化到托盘 / 退出，是否记住
    CloseChoice(ClosePref, bool),
    /// 设置里修改“关闭窗口时”
    SetClosePref(ClosePref),
    Resize(ResizeDirection),
    /// 显示窗口（托盘、再次启动程序）
    Show,
    /// 有新的连接请求：显示窗口并提醒用户
    Attention,
    Quit,
    Tray(tray_icon::TrayIconEvent),
    /// 插件请求打开网页：应用内窗口，按 name 复用（关闭只是隐藏，再次打开立即显示）
    OpenWin { url: String, name: String, title: String },
    /// iOS 投屏改用系统浏览器打开（WebView2 没有 HEVC 解码，Chrome / Edge 才有）
    OpenIos { url: String },
    /// 网页请求选择文件夹（插件的 db.ui.pickDir）
    PickDir { id: u64, start: String, title: String },
    /// 选择结果回到事件循环：path 为 None 表示取消；ok 为假表示平台不支持
    PickedDir { id: u64, path: Option<String>, ok: bool },
    /// 网页告诉窗口哪些网站的弹窗留在应用内打开（插件声明可嵌入的网站）
    InApp(Vec<String>),
}

/// 关闭窗口时：最小化到托盘 / 退出 / 每次询问
#[derive(Debug, Clone, Copy, PartialEq)]
enum ClosePref {
    Tray,
    Quit,
    Ask,
}

impl ClosePref {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "tray" => Self::Tray,
            "quit" => Self::Quit,
            "ask" => Self::Ask,
            _ => return None,
        })
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Tray => "tray",
            Self::Quit => "quit",
            Self::Ask => "ask",
        }
    }
    /// 读取 data/desktop.json；没有时为“每次询问”（第一次关闭时弹出选择）
    fn load(data_dir: &std::path::Path) -> Self {
        std::fs::read(data_dir.join("desktop.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v.get("close").and_then(|c| c.as_str()).and_then(Self::parse))
            .unwrap_or(Self::Ask)
    }
    fn save(self, data_dir: &std::path::Path) {
        let v = serde_json::json!({ "close": self.as_str() });
        if let Err(e) = std::fs::write(data_dir.join("desktop.json"), v.to_string()) {
            tracing::warn!("save desktop.json: {e}");
        }
    }
}

impl WinCmd {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "drag" => Self::Drag,
            "attention" => Self::Attention,
            "min" => Self::Minimize,
            "max" => Self::ToggleMaximize,
            "close" => Self::Close,
            _ if s.starts_with("close:") => {
                let mut it = s["close:".len()..].split(':');
                let pref = ClosePref::parse(it.next()?)?;
                Self::CloseChoice(pref, it.next() == Some("save"))
            }
            _ if s.starts_with("closepref:") => Self::SetClosePref(ClosePref::parse(&s["closepref:".len()..])?),
            _ if s.starts_with("pickdir:") => {
                let v: serde_json::Value = serde_json::from_str(&s["pickdir:".len()..]).ok()?;
                let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
                Self::PickDir { id: v.get("id")?.as_u64()?, start: text("start"), title: text("title") }
            }
            _ if s.starts_with("inapp:") => {
                let v: Vec<String> = serde_json::from_str(&s["inapp:".len()..]).ok()?;
                Self::InApp(v.iter().filter_map(|o| origin_of(o)).collect())
            }
            _ if s.starts_with("openios:") => {
                let url = s["openios:".len()..].to_string();
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return None;
                }
                Self::OpenIos { url }
            }
            _ if s.starts_with("openwin:") => {
                let v: serde_json::Value = serde_json::from_str(&s["openwin:".len()..]).ok()?;
                let url = v.get("url")?.as_str()?.to_string();
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return None;
                }
                let name = v.get("name").and_then(|n| n.as_str()).filter(|n| !n.is_empty()).unwrap_or(&url).to_string();
                let title = v.get("title").and_then(|n| n.as_str()).unwrap_or("").to_string();
                Self::OpenWin { url, name, title }
            }
            _ => Self::Resize(match s.strip_prefix("resize:")? {
                "n" => ResizeDirection::North,
                "s" => ResizeDirection::South,
                "e" => ResizeDirection::East,
                "w" => ResizeDirection::West,
                "ne" => ResizeDirection::NorthEast,
                "nw" => ResizeDirection::NorthWest,
                "se" => ResizeDirection::SouthEast,
                "sw" => ResizeDirection::SouthWest,
                _ => return None,
            }),
        })
    }
}

/// 网页据此决定标题栏样式：mac 保留系统红绿灯按钮，其他平台由网页绘制最小化 / 最大化 / 关闭
const CHROME: &str = if cfg!(target_os = "macos") { "mac" } else if cfg!(windows) { "win" } else { "linux" };

fn run_window(target: Result<String, String>, data_dir: &std::path::Path) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<WinCmd>::with_user_event().build();
    let mut close_pref = ClosePref::load(data_dir);
    let data_dir = data_dir.to_path_buf();
    // 托盘事件、再次启动程序时的“显示窗口”请求，都转到事件循环里处理
    {
        let proxy = event_loop.create_proxy();
        tray_icon::TrayIconEvent::set_event_handler(Some(move |e| {
            let _ = proxy.send_event(WinCmd::Tray(e));
        }));
        let proxy = event_loop.create_proxy();
        tray_icon::menu::MenuEvent::set_event_handler(Some(move |e: tray_icon::menu::MenuEvent| {
            let cmd = match e.id.0.as_str() {
                "show" => WinCmd::Show,
                "quit" => WinCmd::Quit,
                _ => return,
            };
            let _ = proxy.send_event(cmd);
        }));
        let proxy = std::sync::Mutex::new(event_loop.create_proxy());
        droidbridge::set_show_hook(move || {
            let _ = proxy.lock().unwrap().send_event(WinCmd::Show);
        });
    }
    #[cfg(target_os = "macos")]
    let _menu = mac_menu();

    // 正常启动时使用网页绘制的标题栏；启动失败的错误页保留系统标题栏，方便关闭窗口
    let custom = target.is_ok();
    let builder = WindowBuilder::new()
        .with_title("DroidBridge")
        .with_inner_size(LogicalSize::new(1280.0, 820.0))
        .with_min_inner_size(LogicalSize::new(640.0, 480.0))
        .with_window_icon(app_icon());
    #[cfg(target_os = "macos")]
    let builder = {
        use tao::platform::macos::WindowBuilderExtMacOS;
        builder
            .with_titlebar_transparent(custom)
            .with_title_hidden(custom)
            .with_fullsize_content_view(custom)
    };
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_decorations(!custom);
    #[cfg(windows)]
    let builder = {
        use tao::platform::windows::WindowBuilderExtWindows;
        builder.with_undecorated_shadow(true)
    };
    let window = builder.build(&event_loop).map_err(|e| e.to_string())?;

    let proxy = event_loop.create_proxy();
    let mut ctx = WebContext::new(Some(data_dir.join("webview")));
    // 插件嵌入网站的弹窗（如 window.open 打开的调试窗口）留在应用内：和面板共用登录
    let inapp: InAppOrigins = Default::default();
    let popup_proxy = event_loop.create_proxy();
    let pick_proxy = event_loop.create_proxy();
    // 托盘：Linux 缺少 AppIndicator 库、或创建失败时，关闭窗口就直接退出
    let tray_ok = tray_supported();
    let builder = WebViewBuilder::new_with_web_context(&mut ctx)
        .with_background_color(webview_bg(&window))
        .with_new_window_req_handler(popup_handler(inapp.clone(), popup_proxy.clone()));
    let builder = if custom {
        builder
            .with_initialization_script(format!(
                "window.__DB_CHROME={CHROME:?};window.__DB_TRAY={tray_ok};window.__DB_CLOSE={:?};",
                close_pref.as_str()
            ))
            .with_ipc_handler(move |req| {
                if let Some(cmd) = WinCmd::parse(req.body()) {
                    let _ = proxy.send_event(cmd);
                }
            })
    } else {
        builder
    };
    #[cfg(windows)]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        builder.with_browser_accelerator_keys(false).with_additional_browser_args(&browser_args())
    };
    let builder = match &target {
        Ok(url) => builder.with_url(url.as_str()),
        Err(e) => builder.with_html(error_page(e)),
    };

    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().ok_or("no GTK container")?;
        builder.build_gtk(vbox)
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window);
    let webview = webview.map_err(|e| {
        if cfg!(windows) {
            tr!(
                "无法创建 WebView2 窗口：{e}。请安装 Microsoft Edge WebView2 运行时（Win10/11 一般已自带）",
                "Cannot create the WebView2 window: {e}. Please install the Microsoft Edge WebView2 Runtime"
            )
        } else if cfg!(target_os = "linux") {
            tr!(
                "无法创建窗口：{e}。请安装 WebKitGTK（如 libwebkit2gtk-4.1-0）",
                "Cannot create the window: {e}. Please install WebKitGTK (e.g. libwebkit2gtk-4.1-0)"
            )
        } else {
            tr!("无法创建窗口：{e}", "Cannot create the window: {e}")
        }
    })?;

    let mut last_state = (false, true);
    let mut tray: Option<tray_icon::TrayIcon> = None;
    let mut tray_ok = tray_ok;
    let main_id = window.id();
    // 插件打开的应用内窗口：name -> (窗口, WebView, 当前地址)
    let mut subs: std::collections::HashMap<String, (tao::window::Window, wry::WebView, String)> = std::collections::HashMap::new();
    event_loop.run(move |event, target, control_flow| {
        let _keep = &webview;
        *control_flow = ControlFlow::Wait;
        let show = |window: &tao::window::Window| {
            window.set_visible(true);
            window.set_minimized(false);
            window.set_focus();
        };
        match event {
            // 托盘要在事件循环启动后创建（macOS 的要求）
            Event::NewEvents(tao::event::StartCause::Init) if tray_ok => match build_tray() {
                Ok(t) => tray = Some(t),
                Err(e) => {
                    tracing::warn!("tray icon unavailable: {e}");
                    tray_ok = false;
                    let _ = webview.evaluate_script("window.__DB_TRAY=false");
                }
            },
            // 插件窗口：关闭只是隐藏，页面和连接保留
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } if window_id != main_id => {
                if let Some((w, _, _)) = subs.values().find(|(w, _, _)| w.id() == window_id) {
                    w.set_visible(false);
                }
            }
            Event::UserEvent(WinCmd::PickDir { id, start, title }) => {
                #[cfg(windows)]
                let owner = {
                    use tao::platform::windows::WindowExtWindows;
                    window.hwnd()
                };
                #[cfg(not(windows))]
                let owner = 0isize;
                let proxy = pick_proxy.clone();
                std::thread::spawn(move || {
                    let (path, ok) = match pick_folder(owner, &start, &title) {
                        Ok(p) => (p, true),
                        Err(()) => (None, false),
                    };
                    let _ = proxy.send_event(WinCmd::PickedDir { id, path, ok });
                });
            }
            Event::UserEvent(WinCmd::PickedDir { id, path, ok }) => {
                let path = serde_json::to_string(&path).unwrap_or_else(|_| "null".into());
                let _ = webview.evaluate_script(&format!("window.__dbPickedDir&&window.__dbPickedDir({id},{path},{ok})"));
            }
            Event::UserEvent(WinCmd::InApp(list)) => {
                *inapp.lock().unwrap() = list.into_iter().collect();
            }
            Event::UserEvent(WinCmd::OpenIos { url }) => open_ios_browser(&url),
            Event::UserEvent(WinCmd::OpenWin { url, name, title }) => {
                if let Some((w, wv, cur)) = subs.get_mut(&name) {
                    if *cur != url {
                        let _ = wv.load_url(&url);
                        *cur = url;
                    }
                    if !title.is_empty() {
                        w.set_title(&title);
                    }
                    show(w);
                } else {
                    match open_sub_window(target, &mut ctx, &url, &title, popup_handler(inapp.clone(), popup_proxy.clone())) {
                        Ok((w, wv)) => {
                            subs.insert(name, (w, wv, url));
                        }
                        Err(e) => {
                            tracing::warn!("open window failed: {e}");
                            open_external(&url);
                        }
                    }
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } if window_id == main_id => {
                main_close(&mut *control_flow, custom, tray_ok, close_pref, &window, &webview, &show);
            }
            Event::UserEvent(WinCmd::Close) => {
                main_close(&mut *control_flow, custom, tray_ok, close_pref, &window, &webview, &show);
            }
            Event::UserEvent(WinCmd::CloseChoice(pref, save)) => {
                if save {
                    close_pref = pref;
                    pref.save(&data_dir);
                }
                if pref == ClosePref::Quit {
                    *control_flow = ControlFlow::Exit;
                } else {
                    window.set_visible(false);
                }
            }
            Event::UserEvent(WinCmd::SetClosePref(pref)) => {
                close_pref = pref;
                pref.save(&data_dir);
            }
            Event::UserEvent(WinCmd::Show) => show(&window),
            // 新的连接请求：窗口从托盘 / 最小化状态出来，并闪烁任务栏提醒
            Event::UserEvent(WinCmd::Attention) => {
                show(&window);
                window.request_user_attention(Some(UserAttentionType::Informational));
            }
            Event::UserEvent(WinCmd::Quit) => *control_flow = ControlFlow::Exit,
            // 托盘：左键单击 / 双击显示窗口，右键弹出菜单（macOS 单击即弹出菜单）
            Event::UserEvent(WinCmd::Tray(e)) => {
                use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
                match e {
                    TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } if !cfg!(target_os = "macos") => show(&window),
                    TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => show(&window),
                    _ => {}
                }
            }
            // macOS：点 Dock 图标时重新显示窗口
            Event::Reopen { .. } => show(&window),
            Event::LoopDestroyed => {
                tray.take();
            }
            Event::UserEvent(WinCmd::Drag) => {
                let _ = window.drag_window();
            }
            Event::UserEvent(WinCmd::Minimize) => window.set_minimized(true),
            Event::UserEvent(WinCmd::ToggleMaximize) => window.set_maximized(!window.is_maximized()),
            Event::UserEvent(WinCmd::Resize(dir)) => {
                if !window.is_maximized() {
                    let _ = window.drag_resize_window(dir);
                }
            }
            // 把最大化 / 焦点状态告诉网页：切换“还原”图标、标题栏变暗
            Event::WindowEvent { window_id, event: WindowEvent::Resized(_) | WindowEvent::Focused(_), .. } if custom && window_id == main_id => {
                let state = (window.is_maximized(), window.is_focused());
                if state != last_state {
                    last_state = state;
                    let _ = webview.evaluate_script(&format!(
                        "window.__dbWinState&&window.__dbWinState({{max:{},focus:{}}})",
                        state.0, state.1
                    ));
                }
            }
            // 系统的深浅色变了：托盘图标换成适合当前任务栏颜色的
            Event::WindowEvent { window_id, event: WindowEvent::ThemeChanged(theme), .. } if window_id == main_id => {
                let _ = theme;
                // macOS 的托盘是模板图标，系统自己着色
                #[cfg(not(target_os = "macos"))]
                if let Some(t) = &tray {
                    match tray_icon_image() {
                        Ok(icon) => {
                            let _ = t.set_icon(Some(icon));
                        }
                        Err(e) => tracing::debug!("tray icon unavailable: {e}"),
                    }
                }
                // 网页的主题跟着系统的深浅色走；这里再主动同步一次，不依赖 WebView2 自己有没有跟上
                #[cfg(windows)]
                {
                    use wry::WebViewExtWindows;
                    let _ = webview.set_theme(match theme {
                        tao::window::Theme::Light => wry::Theme::Light,
                        _ => wry::Theme::Dark,
                    });
                }
            }
            _ => {}
        }
    });
}

/// 主窗口关闭：启动失败的错误页、没有托盘时直接退出；否则按“关闭窗口时”的设置处理
fn main_close(
    control_flow: &mut ControlFlow,
    custom: bool,
    tray_ok: bool,
    close_pref: ClosePref,
    window: &tao::window::Window,
    webview: &wry::WebView,
    show: &dyn Fn(&tao::window::Window),
) {
    let pref = if !custom || !tray_ok { ClosePref::Quit } else { close_pref };
    match pref {
        ClosePref::Quit => *control_flow = ControlFlow::Exit,
        ClosePref::Tray => window.set_visible(false),
        ClosePref::Ask => {
            show(window);
            let _ = webview.evaluate_script("window.__dbAskClose&&window.__dbAskClose()");
        }
    }
}

type InAppOrigins = std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

/// 网页加载前窗口的底色：跟随系统的深浅色，浅色系统下启动时不会先暗一下
fn webview_bg(window: &tao::window::Window) -> (u8, u8, u8, u8) {
    if window.theme() == tao::window::Theme::Light {
        (246, 247, 249, 255)
    } else {
        (15, 17, 21, 255)
    }
}

/// WebView2 启动参数（所有窗口必须相同）：wry 的默认值，再关掉第三方存储分区——
/// 否则嵌在面板里的网站和单独窗口里的同一网站各存一份登录，打开窗口就要重新登录
#[cfg(windows)]
const BROWSER_ARGS: &str = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,ThirdPartyStoragePartitioning,PartitionedCookies";

/// 在 `BROWSER_ARGS` 之上补两条：
/// - `PlatformHEVCDecoderSupport`：iOS 投屏是 HEVC。WebView2 默认不开这个平台解码器开关，
///   而同一台机器上的 Chrome / Edge 是开的——不开的话 `VideoDecoder.isConfigSupported`
///   对 HEVC 一律返回 false，画面只有黑屏。
/// - 调试构建额外开一个 CDP 端口，方便用 Chrome DevTools 连进 WebView2 排查（发布版不带）。
#[cfg(windows)]
fn browser_args() -> String {
    let mut s = format!("{BROWSER_ARGS} --enable-features=PlatformHEVCDecoderSupport");
    if cfg!(debug_assertions) {
        s.push_str(" --remote-debugging-port=9333");
    }
    s
}

/// `scheme://host[:port]`（小写）；不是 http(s) 返回 None
fn origin_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let host = rest.split(['/', '?', '#']).next()?.to_ascii_lowercase();
    if host.is_empty() || host.contains('@') {
        return None;
    }
    Some(format!("{scheme}://{host}"))
}

/// window.open / target=_blank：插件声明的网站在应用内窗口打开（按地址复用），其他交给系统浏览器
fn popup_handler(
    inapp: InAppOrigins,
    proxy: tao::event_loop::EventLoopProxy<WinCmd>,
) -> impl Fn(String, wry::NewWindowFeatures) -> NewWindowResponse + 'static {
    move |url, _| {
        let keep = origin_of(&url).is_some_and(|o| inapp.lock().unwrap().contains(&o));
        if keep {
            let _ = proxy.send_event(WinCmd::OpenWin { name: format!("popup:{url}"), url, title: String::new() });
        } else {
            open_external(&url);
        }
        NewWindowResponse::Deny
    }
}

/// 插件打开的应用内窗口：系统标题栏，和主窗口共用 WebView 存储（登录状态等），没有 IPC
fn open_sub_window(
    target: &tao::event_loop::EventLoopWindowTarget<WinCmd>,
    ctx: &mut WebContext,
    url: &str,
    title: &str,
    on_popup: impl Fn(String, wry::NewWindowFeatures) -> NewWindowResponse + 'static,
) -> Result<(tao::window::Window, wry::WebView), String> {
    let window = WindowBuilder::new()
        .with_title(if title.is_empty() { "DroidBridge" } else { title })
        .with_inner_size(LogicalSize::new(1180.0, 800.0))
        .with_min_inner_size(LogicalSize::new(420.0, 320.0))
        .with_window_icon(app_icon())
        .build(target)
        .map_err(|e| e.to_string())?;
    let builder = WebViewBuilder::new_with_web_context(ctx)
        .with_background_color(webview_bg(&window))
        .with_url(url)
        .with_new_window_req_handler(on_popup);
    #[cfg(windows)]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        builder.with_additional_browser_args(&browser_args())
    };
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().ok_or("no GTK container")?;
        builder.build_gtk(vbox)
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window);
    let webview = webview.map_err(|e| e.to_string())?;
    Ok((window, webview))
}

/// macOS 菜单栏：没有“编辑”菜单时，WebView 中的复制 / 粘贴快捷键不可用
#[cfg(target_os = "macos")]
fn mac_menu() -> Option<muda::Menu> {
    use muda::{Menu, PredefinedMenuItem as P, Submenu};
    let app = Submenu::with_items(
        "DroidBridge",
        true,
        &[&P::about(None, None), &P::separator(), &P::services(None), &P::separator(), &P::hide(None), &P::hide_others(None), &P::separator(), &P::quit(None)],
    )
    .ok()?;
    let edit = Submenu::with_items(
        tr!("编辑", "Edit"),
        true,
        &[&P::undo(None), &P::redo(None), &P::separator(), &P::cut(None), &P::copy(None), &P::paste(None), &P::select_all(None)],
    )
    .ok()?;
    let win = Submenu::with_items(
        tr!("窗口", "Window"),
        true,
        &[&P::minimize(None), &P::maximize(None), &P::fullscreen(None), &P::separator(), &P::close_window(None)],
    )
    .ok()?;
    let menu = Menu::with_items(&[&app, &edit, &win]).ok()?;
    menu.init_for_nsapp();
    Some(menu)
}

/// 系统文件夹选择框（阻塞，放在后台线程调用）。Ok(None) 为取消，Err 为平台不支持
#[cfg(windows)]
fn pick_folder(owner: isize, start: &str, title: &str) -> Result<Option<String>, ()> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, IBindCtx};
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH};
    unsafe {
        let inited = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let r = (|| -> Result<Option<String>, ()> {
            let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(|_| ())?;
            let opts = dlg.GetOptions().map_err(|_| ())?;
            dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).map_err(|_| ())?;
            if !title.is_empty() {
                let _ = dlg.SetTitle(&HSTRING::from(title));
            }
            let start = start.replace('/', "\\");
            if !start.is_empty() {
                if let Ok(item) = SHCreateItemFromParsingName::<_, Option<&IBindCtx>, IShellItem>(&HSTRING::from(start.as_str()), None) {
                    let _ = dlg.SetFolder(&item);
                }
            }
            if dlg.Show(Some(HWND(owner as *mut core::ffi::c_void))).is_err() {
                return Ok(None);
            }
            let item = dlg.GetResult().map_err(|_| ())?;
            let name = item.GetDisplayName(SIGDN_FILESYSPATH).map_err(|_| ())?;
            let path = name.to_string().ok();
            CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
            Ok(path)
        })();
        if inited {
            CoUninitialize();
        }
        r
    }
}

#[cfg(target_os = "macos")]
fn pick_folder(_owner: isize, start: &str, title: &str) -> Result<Option<String>, ()> {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut script = format!("POSIX path of (choose folder with prompt \"{}\"", esc(title));
    if !start.is_empty() {
        script.push_str(&format!(" default location (POSIX file \"{}\")", esc(start)));
    }
    script.push(')');
    let out = std::process::Command::new("osascript").args(["-e", &script]).output().map_err(|_| ())?;
    let p = String::from_utf8_lossy(&out.stdout).trim().trim_end_matches('/').to_string();
    Ok(if out.status.success() && !p.is_empty() { Some(p) } else { None })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn pick_folder(_owner: isize, start: &str, title: &str) -> Result<Option<String>, ()> {
    let mut cmd = std::process::Command::new("zenity");
    cmd.args(["--file-selection", "--directory", "--title", title]);
    if !start.is_empty() {
        cmd.arg(format!("--filename={}/", start.trim_end_matches('/')));
    }
    let out = cmd.output().map_err(|_| ())?;
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(if out.status.success() && !p.is_empty() { Some(p) } else { None })
}

/// iOS 投屏的画面是 HEVC。Windows 上的 WebView2 解不了 HEVC（同一台机器的 Chrome 可以），
/// 所以把 iOS 投屏交给真正的浏览器：按 Chrome → Edge → 系统默认浏览器的顺序打开。
/// 服务端是同一个进程，因此浏览器里的会话和窗口里完全共享。
fn open_ios_browser(url: &str) {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return;
    }
    if let Some(browser) = find_chromium() {
        let mut cmd = std::process::Command::new(&browser);
        cmd.arg(url);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        if cmd.spawn().is_ok() {
            return;
        }
    }
    open_external(url);
}

fn open_external(url: &str) {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .creation_flags(0x0800_0000)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

fn error_page(msg: &str) -> String {
    let esc = msg.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let title = tr!("DroidBridge 无法启动", "DroidBridge failed to start");
    format!(
        r#"<!doctype html><meta charset="utf-8"><body style="margin:0;height:100vh;display:grid;place-items:center;background:#0f1115;color:#e6e8ec;font:14px -apple-system,'Segoe UI','Microsoft YaHei',sans-serif">
<div style="max-width:520px;padding:24px"><div style="font-size:16px;font-weight:600;margin-bottom:8px">{title}</div>
<pre style="white-space:pre-wrap;color:#8b93a3;font:13px/1.6 Consolas,Menlo,monospace">{esc}</pre></div></body>"#
    )
}

fn init_log(data_dir: &std::path::Path) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,hyper=warn".into());
    match std::fs::File::create(data_dir.join("desktop.log")) {
        Ok(f) => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(f))
            .init(),
        Err(_) => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }
}

/// 托盘图标与菜单：打开 / 退出
fn build_tray() -> Result<tray_icon::TrayIcon, String> {
    use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
    let menu = Menu::new();
    menu.append_items(&[
        &MenuItem::with_id("show", tr!("打开 DroidBridge", "Open DroidBridge"), true, None),
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id("quit", tr!("退出", "Quit"), true, None),
    ])
    .map_err(|e| e.to_string())?;
    let icon = tray_icon_image()?;
    let builder = tray_icon::TrayIconBuilder::new().with_id("droidbridge");
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(icon);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_icon(icon);
    builder
        .with_tooltip("DroidBridge")
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(cfg!(target_os = "macos"))
        .build()
        .map_err(|e| e.to_string())
}

/// 托盘图标用的图案
fn tray_icon_image() -> Result<tray_icon::Icon, String> {
    // macOS 菜单栏用只有线条的模板图标（系统按明暗模式着色）；其他平台用应用图标，
    // 深色任务栏 / 面板上用反色版本，免得黑色方块和任务栏混在一起
    let (rgba, n) = if cfg!(target_os = "macos") {
        droidbridge::icon::tray_rgba(44, false)
    } else if taskbar_is_light() {
        droidbridge::icon::rgba(32)
    } else {
        droidbridge::icon::rgba_inverted(32)
    };
    tray_icon::Icon::from_rgba(rgba, n, n).map_err(|e| e.to_string())
}

/// 任务栏是否为浅色（Windows 读取系统主题设置；Linux 面板多为深色）
fn taskbar_is_light() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
        let key: Vec<u16> = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize".encode_utf16().chain([0]).collect();
        let name: Vec<u16> = "SystemUsesLightTheme".encode_utf16().chain([0]).collect();
        let mut data: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let r = unsafe {
            RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut data as *mut u32).cast(), &mut size)
        };
        r == 0 && data == 1
    }
    #[cfg(not(windows))]
    false
}

/// 能否显示托盘图标：Linux 需要系统里有 AppIndicator 库
fn tray_supported() -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    let libs = ["libayatana-appindicator3.so.1", "libappindicator3.so.1"];
    let dirs = ["/usr/lib", "/usr/lib64", "/usr/lib/x86_64-linux-gnu", "/usr/lib/aarch64-linux-gnu", "/usr/local/lib"];
    libs.iter().any(|l| dirs.iter().any(|d| std::path::Path::new(d).join(l).exists()))
}

/// 程序化绘制窗口图标
fn app_icon() -> Option<Icon> {
    let (rgba, n) = droidbridge::icon::rgba(64);
    Icon::from_rgba(rgba, n, n).ok()
}

#[cfg(test)]
mod tests {
    use super::WinCmd;

    #[test]
    fn parses_open_window_requests() {
        match WinCmd::parse(r#"openwin:{"url":"http://a/b?c=1","name":"tool:x","title":"T"}"#) {
            Some(WinCmd::OpenWin { url, name, title }) => {
                assert_eq!(url, "http://a/b?c=1");
                assert_eq!(name, "tool:x");
                assert_eq!(title, "T");
            }
            other => panic!("{other:?}"),
        }
        // 没有 name 时用地址作为窗口名
        assert!(matches!(WinCmd::parse(r#"openwin:{"url":"https://x"}"#), Some(WinCmd::OpenWin { name, .. }) if name == "https://x"));
        // 只接受 http(s)
        assert!(WinCmd::parse(r#"openwin:{"url":"file:///c:/x"}"#).is_none());
        assert!(WinCmd::parse(r#"openwin:{"url":"javascript:alert(1)"}"#).is_none());
        assert!(WinCmd::parse("openwin:not json").is_none());
        // iOS 交给浏览器：只接受 http(s)
        match WinCmd::parse("openios:http://127.0.0.1:8730/#ios=local%7C0000") {
            Some(WinCmd::OpenIos { url }) => assert!(url.contains("#ios=")),
            other => panic!("{other:?}"),
        }
        assert!(WinCmd::parse("openios:file:///c:/x").is_none());
        match WinCmd::parse(r#"pickdir:{"id":3,"start":"D:/x","title":"T"}"#) {
            Some(WinCmd::PickDir { id, start, title }) => assert_eq!((id, start.as_str(), title.as_str()), (3, "D:/x", "T")),
            other => panic!("{other:?}"),
        }
        assert!(WinCmd::parse(r#"pickdir:{"start":"D:/x"}"#).is_none());
        // 应用内打开的网站：只留 http(s) origin
        match WinCmd::parse(r#"inapp:["http://Host:5173/a?b","file:///x","https://h"]"#) {
            Some(WinCmd::InApp(v)) => assert_eq!(v, vec!["http://host:5173".to_string(), "https://h".to_string()]),
            other => panic!("{other:?}"),
        }
    }
}
