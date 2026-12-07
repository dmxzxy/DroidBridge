//! 端到端测试用的假 hdc（只用标准库，没有新依赖）：被当成 `hdc` 可执行文件使用，
//! 配合 tests/harmony_mirror.rs 里的假鸿蒙画面服务和控制通道，在没有真机的情况下跑通鸿蒙投屏的完整链路。
//!
//! 按参数的行为：
//!   - 每次调用都把完整参数写一行到 `$FAKE_HDC_LOG`（若设置）；
//!   - `list targets -v`：打印设备 `$FAKE_HDC_KEY`（默认 HOSFAKE1），`FAKE_HDC_EMPTY=1` 时只打印 `[Empty]`；
//!   - `-t <设备> shell <命令>`：模拟设备端对几条命令的回应。启动采集服务、控制通道的命令会在状态目录
//!     `$FAKE_HDC_STATE` 里留下标记，`ps -ef`、`kill -9` 据此回答；采集库只有列在 `$FAKE_HDC_LOADABLE` 里
//!     （多个用逗号分隔，默认只有第一个版本）才能加载，列在 `$FAKE_HDC_NO_VIDEO` 里的能加载却出不了画面；
//!     画面服务的监听 socket 列在
//!     `cat /proc/net/unix` 里；控制通道开始监听的位置取决于扩展的版本：默认（随包附带的 1.1.12 版）是
//!     `/proc/net/tcp` 里的本机 8012 端口，`FAKE_HDC_INPUT_CHANNEL=socket` 时（2.0 及以上的版本）是
//!     `/proc/net/unix` 里的抽象 socket；`FAKE_HDC_INPUT_DELAY_MS` 让它启动后过这么多毫秒才开始监听；
//!     `hilog` 先输出一行日志然后一直不退出；“文档”目录里有几个文件（见 `FILES`），
//!     `stat -c %s <路径>` 给出大小，`head -c <字节数> <路径> | base64` 给出开头的内容
//!     （设置了 `$FAKE_HDC_NO_HEAD` 时回答 head 不存在）；
//!   - `file send` 检查本机文件存在；`file recv` 在本机写入该文件的完整内容；
//!   - 安装 APK（见 `install_cmd`）：`bm dump -n` 回答手机上有没有卓易通；`aa start`、`uitest dumpLayout`、`uitest uiInput click`
//!     模拟“文件”应用和应用市场的安装确认页，当前页面记在状态目录的 `ui` 文件里。放进“下载”的文件存在状态目录的
//!     `dev/storage/media/100/local/files/` 下，`ls`、`stat -c %s`、`rm -f` 作用于它们，`file recv` 取回它们。
//!     各项开关（环境变量）：`FAKE_HDC_UI_MS` 是“正在安装”页面停留的时间（毫秒，默认 3000）；`FAKE_HDC_NO_CONTAINER` 时手机上没有卓易通；
//!     `FAKE_HDC_UI_LANG=en` 时界面是英文；`FAKE_HDC_APP_NAME` 是安装确认页上显示的应用名称（默认“计算器”）；
//!     `FAKE_HDC_NO_DOWNLOADS` 时“下载”的文字认不出来；`FAKE_HDC_NO_FILE` 时“下载”的列表里一直没有文件；
//!     `FAKE_HDC_INDEX_DELAY_MS` 让文件放进去这么久之后才出现在列表里；`FAKE_HDC_UI_LOCKED` 时屏幕锁定着、点击都不生效；
//!     `FAKE_HDC_FOREIGN_PROMPT` 时先由别的应用弹出一个按钮文字相同的对话框；`FAKE_HDC_INSTALL_FAILS`、`FAKE_HDC_RESULT_UNKNOWN`、
//!     `FAKE_HDC_CANCEL_INSTALL` 让安装分别以失败、认不出的结果、安装页面直接关掉告终；`FAKE_HDC_DUMP_FAILS=always|card` 让界面读不到；
//!     `FAKE_HDC_PAUSE_ON=start|file|confirm` 让假设备在那一步之后向服务器（`FAKE_HDC_SERVER_PORT`）发出暂停 AI 的请求；
//!   - `-t <设备> fport tcp:<端口> <设备端地址>`：请测试进程（`$FAKE_HDC_CONTROL` 端口上的一个小服务）在本机该端口
//!     起一个转发，接到测试里的假服务（画面服务、不出画面的画面服务、控制通道）；`fport ls` 列出、`fport rm` 撤销。
//!
//! 构建：`cargo build --example fake_hdc`。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

/// 采集服务和控制通道的假进程号
const CAST_PID: &str = "4100";
const INPUT_PID: &str = "4200";
/// 假设备“文档”目录里的文件：名称、大小（字节）
const FILES: [(&str, u64); 4] = [("hello.txt", 18), ("large.txt", 3 << 20), ("photo.jpg", 1024), ("wallpaper.jpg", 50 << 20)];
/// 能在“设备”上加载的采集库：`$FAKE_HDC_LOADABLE`，多个用逗号分隔；默认只有第一个版本
fn loadable_libs() -> Vec<String> {
    std::env::var("FAKE_HDC_LOADABLE").unwrap_or_else(|_| "libscreen_casting_6.6-20260418.z.so".to_string()).split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// 能加载、却出不了画面的采集库：`$FAKE_HDC_NO_VIDEO`，多个用逗号分隔（有的版本在这台设备的系统上编码器起不来）
fn silent_libs() -> Vec<String> {
    std::env::var("FAKE_HDC_NO_VIDEO").unwrap_or_default().split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// 启动命令里 `--extension-name` 后面的采集库名
fn cast_lib_of(cmd: &str) -> Option<&str> {
    cmd.split_whitespace().skip_while(|w| *w != "--extension-name").nth(1)
}

/// 正在“设备”上运行的采集库（状态目录里 cast 标记的内容）
fn cast_lib(state: &Option<PathBuf>) -> Option<String> {
    let name = state.as_ref().and_then(|d| std::fs::read_to_string(d.join("cast")).ok())?;
    (!name.trim().is_empty()).then(|| name.trim().to_string())
}

/// 名字是 `name` 的文件
fn file_of(path: &str) -> Option<&'static (&'static str, u64)> {
    FILES.iter().find(|(name, _)| path.ends_with(name))
}

/// 文件从第 `skip` 个字节开始的 `len` 个字节。hello.txt 的内容是固定的一行；其余文件的第 i 个字节是 (i % 251)，
/// 0x00、换行、回车都会出现
fn content(name: &str, skip: usize, len: usize) -> Vec<u8> {
    if name == "hello.txt" {
        return b"hello from device\n".iter().skip(skip).take(len).copied().collect();
    }
    (skip..skip + len).map(|i| (i % 251) as u8).collect()
}

/// base64 编码，每 76 个字符换一行（和设备上的 base64 一样）
fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut flat = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let mut unit: String = [18, 12, 6, 0].iter().map(|s| ABC[(n >> s) as usize & 63] as char).collect();
        // 不足 3 个字节的最后一组：少一个字节补一个 =，少两个补两个
        let pad = match chunk.len() {
            1 => 2,
            2 => 1,
            _ => 0,
        };
        unit.truncate(4 - pad);
        unit.extend(std::iter::repeat('=').take(pad));
        flat.push_str(&unit);
    }
    let mut out = String::new();
    for (i, c) in flat.chars().enumerate() {
        if i > 0 && i % 76 == 0 {
            out.push('\n');
        }
        out.push(c);
    }
    out.push('\n');
    out
}

fn log(args: &[String]) {
    let Ok(path) = std::env::var("FAKE_HDC_LOG") else { return };
    if path.is_empty() {
        return;
    }
    let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&path) else { return };
    let _ = f.write_all(format!("{}\n", args.join(" ")).as_bytes());
}

fn state() -> Option<PathBuf> {
    let dir = std::env::var_os("FAKE_HDC_STATE").map(PathBuf::from)?;
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn now_ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

/// 控制通道是不是 2.0 及以上版本的扩展：它监听抽象 socket，而不是 8012 端口
fn input_is_socket() -> bool {
    std::env::var("FAKE_HDC_INPUT_CHANNEL").is_ok_and(|v| v == "socket")
}

/// 控制通道启动后是否已经开始监听
fn input_listening(state: &Option<PathBuf>) -> bool {
    let started = state.as_ref().and_then(|d| std::fs::read_to_string(d.join("input")).ok()).and_then(|s| s.trim().parse::<u128>().ok());
    let delay: u128 = std::env::var("FAKE_HDC_INPUT_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    started.is_some_and(|t| now_ms().saturating_sub(t) >= delay)
}

fn shell(cmd: &str) -> String {
    let state = state();
    // 标记里记下启动的时间
    let mark = |name: &str| {
        if let Some(dir) = &state {
            let _ = std::fs::write(dir.join(name), now_ms().to_string());
        }
    };
    if cmd.contains("param get const.product.name") {
        return "HUAWEI Mate Fake\n".to_string();
    }
    if cmd.trim() == "hilog" {
        // 和真的 hilog 一样：输出日志后一直不退出，直到被结束
        print!("12-03 20:27:04.174   557   557 I I02C01/hmos_cust_carrier_mount/CustCarrierMount: MountCarrierToShared start\n");
        let _ = std::io::stdout().flush();
        loop {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    if cmd.contains("stat -c '%F|%s|%Y|%n'") {
        let mut out = String::new();
        for (name, size) in FILES {
            out.push_str(&format!("regular file|{size}|1796310318|{name}\n"));
        }
        out.push_str("@@df\nFilesystem 1K-blocks Used Available Use% Mounted on\n/dev/fake 1000 100 900 10% /data\n");
        return out;
    }
    if let Some(rest) = cmd.strip_prefix("stat -c %s ") {
        // 文件大小；路径外面带着单引号
        let path = rest.trim().trim_matches('\'');
        return match file_of(path) {
            Some((_, size)) => format!("{size}\n"),
            // 不在预置文件里的路径（例如放进“下载”的 APK）由安装模拟回答
            None => install_cmd(cmd, &state).unwrap_or_else(|| format!("stat: '{path}': No such file or directory\n")),
        };
    }
    if let Some(rest) = cmd.strip_prefix("head -c ") {
        // 只取文件开头：head -c <字节数> <路径> | base64
        if std::env::var_os("FAKE_HDC_NO_HEAD").is_some() {
            return "/bin/sh: head: inaccessible or not found\n".to_string();
        }
        let mut words = rest.split_whitespace();
        let (Some(n), Some(path)) = (words.next(), words.next()) else { return String::new() };
        let path = path.trim_matches('\'');
        return match file_of(path) {
            Some((name, size)) => base64(&content(name, 0, (*size as usize).min(n.parse().unwrap_or(0)))),
            None => format!("head: {path}: No such file or directory\n"),
        };
    }
    if cmd.contains("uitest start-daemon singleness --extension-name") {
        // 加载得了的采集库才会留下监听 socket：标记里记下它的名字
        let loadable = cast_lib_of(cmd).filter(|lib| loadable_libs().iter().any(|l| l == lib));
        if let (Some(dir), Some(lib)) = (&state, loadable) {
            let _ = std::fs::write(dir.join("cast"), lib);
        }
        return String::new();
    }
    if cmd.contains("uitest start-daemon singleness") {
        mark("input");
        return String::new();
    }
    if cmd.contains("grep -c scrcpy_grpc_socket") {
        // 采集服务没起来时它的进程也已经退出：两个数字都是 0
        return if state.as_ref().is_some_and(|d| d.join("cast").exists()) { "1
1
".to_string() } else { "0
0
".to_string() };
    }
    if cmd.contains("/proc/net/tcp") || cmd.contains("/proc/net/unix") {
        // 和真机一样按文件内容逐个输出，可以一次 cat 多个文件
        let mut out = String::new();
        if cmd.contains("/proc/net/tcp") {
            out.push_str("  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n");
            if input_listening(&state) && !input_is_socket() {
                out.push_str("   0: 0100007F:1F4C 00000000:0000 0A 00000000:00000000 00:00000000 00000000  2000        0 252401 1 0000000000000000 100 0 0 10 0\n");
            }
        }
        if cmd.contains("/proc/net/unix") {
            out.push_str("Num RefCount Proto  Flags Type State Inode Path\n");
            if state.as_ref().is_some_and(|d| d.join("cast").exists()) {
                out.push_str("0: 00000002 0 10000 1 1 196011 @scrcpy_grpc_socket\n");
            }
            if input_listening(&state) && input_is_socket() {
                out.push_str("0: 00000002 0 10000 1 1 252401 @uitest_socket\n");
            }
        }
        return out;
    }
    if cmd.contains("ps -ef") {
        let mut out = String::from("UID PID PPID C STIME TTY TIME CMD\n");
        if let Some(lib) = cast_lib(&state) {
            out.push_str(&format!("shell {CAST_PID} 1 0 20:00:00 ? 00:00:00 uitest start-daemon singleness --extension-name {lib} -scale 1\n"));
        }
        if state.as_ref().is_some_and(|d| d.join("input").exists()) {
            out.push_str(&format!("shell {INPUT_PID} 1 0 20:00:00 ? 00:00:00 uitest start-daemon singleness\n"));
        }
        return out;
    }
    if let Some(pid) = cmd.trim().strip_prefix("kill -9 ") {
        for (name, fake) in [("cast", CAST_PID), ("input", INPUT_PID)] {
            if pid.trim() == fake {
                if let Some(dir) = &state {
                    let _ = std::fs::remove_file(dir.join(name));
                }
            }
        }
    }
    // 安装 APK 用到的命令放在最后：上面几条是文件管理测试用的同名命令
    if let Some(out) = install_cmd(cmd, &state) {
        return out;
    }
    String::new()
}

fn port_of(spec: &str) -> Option<u16> {
    spec.strip_prefix("tcp:")?.parse().ok()
}

// ---------------- 安装 APK：模拟“文件”应用和安装确认页面

/// 设备上的路径（命令里带着单引号）在状态目录里对应的文件；只认“文档”目录及其下的路径
fn dev_file(state: &Option<PathBuf>, arg: &str) -> Option<PathBuf> {
    let rest = arg.trim().trim_matches('\'').strip_prefix("/storage/media/100/local/files/")?;
    if rest.is_empty() || rest.split('/').any(|s| s == "..") {
        return None;
    }
    Some(state.clone()?.join("dev/storage/media/100/local/files").join(rest))
}

/// 环境变量开关
fn flag(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

/// 界面文字：中文、英文（`FAKE_HDC_UI_LANG=en`）
fn word(zh: &'static str, en: &'static str) -> &'static str {
    if std::env::var("FAKE_HDC_UI_LANG").is_ok_and(|v| v == "en") {
        en
    } else {
        zh
    }
}

/// 当前显示的页面，记在状态目录的 `ui` 文件里：home、browse（“文件”应用首页）、downloads（“下载”的列表）、
/// card（安装确认页）、foreign（别的应用弹出的、按钮文字相同的对话框）、installing、done、failed、unknown、home。
/// installing 页面经过 `FAKE_HDC_UI_MS` 毫秒后进入 done、failed、unknown 中的一页，或者直接关掉（FAKE_HDC_CANCEL_INSTALL）
fn page(state: &Option<PathBuf>) -> String {
    let read = || state.as_ref().and_then(|d| std::fs::read_to_string(d.join("ui")).ok()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "home".into());
    let ui = read();
    let mut words = ui.split_whitespace();
    let stay: u128 = std::env::var("FAKE_HDC_UI_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(3000);
    let next = match (words.next(), words.next().and_then(|t| t.parse::<u128>().ok()).filter(|t| now_ms().saturating_sub(*t) >= stay)) {
        (Some("installing"), Some(_)) => Some(if flag("FAKE_HDC_INSTALL_FAILS") {
            "failed"
        } else if flag("FAKE_HDC_RESULT_UNKNOWN") {
            "unknown"
        } else if flag("FAKE_HDC_CANCEL_INSTALL") {
            "home"
        } else {
            "done"
        }),
        _ => None,
    };
    match next {
        Some(next) => {
            set_page(state, next);
            next.to_string()
        }
        None => ui.split_whitespace().next().unwrap_or("home").to_string(),
    }
}

fn set_page(state: &Option<PathBuf>, name: &str) {
    if let Some(dir) = state {
        let _ = std::fs::write(dir.join("ui"), format!("{name} {}", now_ms()));
    }
}

/// “下载”的列表里看得到的 APK（文件名、修改时间），新的在前。新文件要过 `FAKE_HDC_INDEX_DELAY_MS` 毫秒才列出来；
/// `FAKE_HDC_NO_FILE` 时一直不列
fn listed_apks(state: &Option<PathBuf>) -> Vec<(String, u128)> {
    if flag("FAKE_HDC_NO_FILE") {
        return Vec::new();
    }
    let Some(dir) = dev_file(state, "/storage/media/100/local/files/Docs/Download") else { return Vec::new() };
    let delay: u128 = std::env::var("FAKE_HDC_INDEX_DELAY_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut list: Vec<(String, u128)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let mtime = e.metadata().ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
            (name.to_ascii_lowercase().ends_with(".apk") && now_ms().saturating_sub(mtime) >= delay).then_some((name, mtime))
        })
        .collect();
    list.sort_by(|a, b| b.1.cmp(&a.1));
    list
}

/// 界面树里的一个节点（和真机导出的格式一致）
fn node(bounds: &str, kind: &str, id: &str, text: &str, clickable: bool, bundle: &str, children: &[String]) -> String {
    format!(
        "{{\"attributes\":{{\"bounds\":\"{bounds}\",\"clickable\":\"{clickable}\",\"enabled\":\"true\",\"id\":\"{id}\",\"text\":\"{text}\",\"type\":\"{kind}\",\"bundleName\":\"{bundle}\"}},\"children\":[{}]}}",
        children.join(",")
    )
}

/// 一个应用的窗口：根节点带着应用的包名
fn window(bundle: &str, items: Vec<String>) -> Vec<String> {
    vec![node("[0,107][1216,2688]", "root", "", "", false, bundle, &items)]
}

/// 当前页面的界面树：状态栏的窗口加上前台应用的窗口
fn layout(state: &Option<PathBuf>) -> String {
    let text = |bounds: &str, text: &str| node(bounds, "Text", "", text, false, "", &[]);
    let named = |bounds: &str, id: &str, text: &str, kind: &str, clickable: bool| node(bounds, kind, id, text, clickable, "", &[]);
    let downloads = if flag("FAKE_HDC_NO_DOWNLOADS") { "Téléchargements" } else { word("下载", "Downloads") };
    let app = "com.huawei.appmarket";
    let items: Vec<String> = match page(state).as_str() {
        "browse" => window(
            "com.huawei.hmos.files",
            vec![
                text("[52,148][222,247]", word("浏览", "Browse")),
                node("[65,1908][1151,2090]", "Row", "", downloads, true, "", &[text("[247,1969][352,2030]", downloads)]),
                node("[65,2091][1151,2273]", "Row", "", word("华为分享", "Huawei Share"), true, "", &[]),
            ],
        ),
        "downloads" => {
            // 和真机一样：页面标题也叫“下载”，只是文字；旁边的“多选”才可以点击
            let mut items = vec![
                node("[0,148][1216,280]", "Row", "", "", false, "", &[text("[208,160][339,236]", downloads), named("[864,159][956,237]", "", word("多选", "Select"), "Text", true)]),
                text("[0,485][1190,590]", word("今天", "Today")),
            ];
            for (i, (name, _)) in listed_apks(state).iter().enumerate() {
                let top = 590 + i * 237;
                // 一行文件：行上带着文件的地址，行里的图标可以点击，文件名只是文字
                items.push(node(
                    &format!("[26,{top}][1190,{}]", top + 192),
                    "Row",
                    &format!("file://docs/storage/Users/currentUser/Download/{name}Icon"),
                    "",
                    false,
                    "",
                    &[
                        node(&format!("[52,{}][176,{}]", top + 34, top + 158), "Column", "", "", true, "", &[]),
                        text(&format!("[228,{}][616,{}]", top + 26, top + 88), name),
                    ],
                ));
            }
            window("com.huawei.hmos.files", items)
        }
        "card" => window(
            app,
            vec![
                named("[530,588][686,658]", "com.huawei.appmarket:id/head_app_name", &std::env::var("FAKE_HDC_APP_NAME").unwrap_or_else(|_| "计算器".into()), "android.widget.TextView", false),
                text("[556,932][764,1002]", word("安全提醒", "Security reminder")),
                named("[78,2246][1138,2376]", "com.huawei.appmarket:id/hidden_card_install_button_continue", word("继续安装", "Continue to install"), "android.widget.Button", true),
                named("[78,2428][1138,2558]", "com.huawei.appmarket:id/hidden_card_install_button_cancel", word("取消", "Cancel"), "android.widget.Button", true),
            ],
        ),
        // 别的应用弹出的对话框，按钮的文字和安装确认页一样
        "foreign" => window(
            "com.other.app",
            vec![text("[133,1190][1084,1277]", word("是否继续？", "Continue?")), named("[78,2246][1138,2376]", "", word("继续安装", "Continue to install"), "android.widget.Button", true)],
        ),
        "installing" => window(app, vec![named("[100,1000][1100,1100]", "com.huawei.appmarket:id/install_confirm_normal_loading_text", word("正在安装…", "Installing…"), "android.widget.TextView", false)]),
        "done" => window(
            app,
            vec![
                named("[34,1500][1182,1600]", "com.huawei.appmarket:id/install_confirm_normal_loading_text", word("安装成功", "Installed successfully"), "android.widget.TextView", false),
                named("[34,2260][1182,2362]", "com.huawei.appmarket:id/hidden_card_install_completed_button_completed", word("完成", "Done"), "android.widget.Button", true),
                named("[34,2440][1182,2545]", "com.huawei.appmarket:id/hidden_card_install_completed_button_open", word("打开", "Open"), "android.widget.Button", true),
            ],
        ),
        "failed" => window(
            app,
            vec![
                named("[34,1500][1182,1600]", "com.huawei.appmarket:id/install_confirm_normal_loading_text", word("安装失败", "Installation failed"), "android.widget.TextView", false),
                named("[34,2260][1182,2362]", "com.huawei.appmarket:id/hidden_card_install_completed_button_completed", word("完成", "Done"), "android.widget.Button", true),
            ],
        ),
        // 安装结束了，结果一栏的说法没见过
        "unknown" => window(
            app,
            vec![
                named("[34,1500][1182,1600]", "com.huawei.appmarket:id/install_confirm_normal_loading_text", "All set", "android.widget.TextView", false),
                named("[34,2260][1182,2362]", "com.huawei.appmarket:id/hidden_card_install_completed_button_completed", word("完成", "Done"), "android.widget.Button", true),
            ],
        ),
        _ => window("com.ohos.sceneboard", vec![text("[84,462][267,508]", word("游戏中心", "AppGallery"))]),
    };
    node("[0,0][1216,2688]", "root", "", "", false, "", &[node("[0,0][1216,107]", "WindowScene", "", "", false, "com.ohos.sceneboard", &[]), items.join(",")])
}

/// 点击 (x, y)。`FAKE_HDC_UI_LOCKED` 时屏幕锁定着，点击都被锁屏挡住
fn click(state: &Option<PathBuf>, x: i32, y: i32) {
    if flag("FAKE_HDC_UI_LOCKED") {
        return;
    }
    let inside = |x1: i32, y1: i32, x2: i32, y2: i32| x >= x1 && x <= x2 && y >= y1 && y <= y2;
    let go = |name: &str| set_page(state, name);
    match page(state).as_str() {
        // “下载”一行
        "browse" if inside(65, 1908, 1151, 2090) => go("downloads"),
        // 列表里一行的图标
        "downloads" if listed_apks(state).iter().enumerate().any(|(i, _)| {
            let top = 590 + i as i32 * 237;
            inside(52, top + 34, 176, top + 158)
        }) =>
        {
            go(if flag("FAKE_HDC_FOREIGN_PROMPT") { "foreign" } else { "card" });
            pause_server(state, "file");
        }
        // 安装确认页的“继续安装”
        "card" if inside(78, 2246, 1138, 2376) => {
            go("installing");
            pause_server(state, "confirm");
        }
        // 取消
        "card" if inside(78, 2428, 1138, 2558) => go("home"),
        _ => {}
    }
}

/// 测试让假设备在某一步之后暂停这台设备的 AI（`FAKE_HDC_PAUSE_ON=start|file|confirm`，
/// 服务器的端口在 `FAKE_HDC_SERVER_PORT`），用来检查自动安装会不会停下来
fn pause_server(state: &Option<PathBuf>, step: &str) {
    let (Some(dir), Ok(want), Ok(port)) = (&state, std::env::var("FAKE_HDC_PAUSE_ON"), std::env::var("FAKE_HDC_SERVER_PORT")) else { return };
    if want != step || dir.join("pause-sent").exists() {
        return;
    }
    let _ = std::fs::write(dir.join("pause-sent"), "1");
    let body = format!("{{\"serial\":\"{}\",\"paused\":true}}", std::env::var("FAKE_HDC_KEY").unwrap_or_else(|_| "HOSFAKE1".into()));
    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap_or(0))) else { return };
    let _ = s.write_all(format!("POST /api/agent/pause HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
    let _ = s.read(&mut [0u8; 1]);
}

/// 安装 APK 时用到的设备端命令；不是这些命令时为 None
fn install_cmd(cmd: &str, state: &Option<PathBuf>) -> Option<String> {
    if let Some(bundle) = cmd.strip_prefix("bm dump -n ") {
        return Some(if flag("FAKE_HDC_NO_CONTAINER") {
            "error: failed to get information and the parameters may be wrong.\n".to_string()
        } else {
            format!("{bundle}:\n{{\"appId\": \"{bundle}_BJznmGiej8BWGdnfFg\"}}\n")
        });
    }
    match cmd.trim() {
        "power-shell wakeup" => return Some(String::new()),
        "aa force-stop com.huawei.hmos.files" => {
            if matches!(page(state).as_str(), "browse" | "downloads") {
                set_page(state, "home");
            }
            return Some("force stop process successfully.\n".to_string());
        }
        "aa start -b com.huawei.hmos.files -a EntryAbility" => {
            set_page(state, "browse");
            let out = "start ability successfully.\n".to_string();
            pause_server(state, "start");
            return Some(out);
        }
        // 主页键
        "uinput -K -d 1 -i 80 -u 1" => {
            set_page(state, "home");
            return Some(String::new());
        }
        _ => {}
    }
    if cmd.contains("uitest dumpLayout") {
        // FAKE_HDC_DUMP_FAILS=always：一直读不到界面；=card：安装确认页出来之后读不到
        let fails = std::env::var("FAKE_HDC_DUMP_FAILS").unwrap_or_default();
        if fails == "always" || (fails == "card" && page(state) == "card") {
            return Some("uitest dumpLayout failed\n".to_string());
        }
        return Some(layout(state));
    }
    if let Some((x, y)) = cmd.strip_prefix("uitest uiInput click ").and_then(|rest| rest.split_once(' ')) {
        if let (Ok(x), Ok(y)) = (x.parse::<i32>(), y.parse::<i32>()) {
            click(state, x, y);
        }
        return Some(String::new());
    }
    if let Some(rest) = cmd.strip_prefix("stat -c '%s %Y' ") {
        return dev_file(state, rest).map(|p| match std::fs::metadata(&p) {
            Ok(m) => format!("{} {}
", m.len(), m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())),
            Err(_) => format!("stat: {rest}: No such file or directory
"),
        });
    }
    if let Some(rest) = cmd.strip_prefix("stat -c %s ") {
        return dev_file(state, rest).map(|p| match std::fs::metadata(&p) {
            Ok(m) => format!("{}\n", m.len()),
            Err(_) => format!("stat: {rest}: No such file or directory\n"),
        });
    }
    if let Some(rest) = cmd.strip_prefix("ls ") {
        return dev_file(state, rest).map(|p| match p.is_file() {
            true => format!("{}\n", p.file_name().unwrap().to_string_lossy()),
            false => format!("ls: {rest}: No such file or directory\n"),
        });
    }
    if let Some(rest) = cmd.strip_prefix("rm -f ") {
        return dev_file(state, rest).map(|p| {
            let _ = std::fs::remove_file(p);
            String::new()
        });
    }
    None
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    log(&args);

    if args.windows(3).any(|w| w[0] == "list" && w[1] == "targets") {
        if std::env::var("FAKE_HDC_EMPTY").is_ok() {
            println!("[Empty]");
        } else {
            let key = std::env::var("FAKE_HDC_KEY").unwrap_or_else(|_| "HOSFAKE1".to_string());
            println!("{key}\t\tUSB\tConnected\tlocalhost");
        }
        return;
    }
    if args.len() < 3 || args[0] != "-t" {
        return;
    }
    let rest = &args[2..];
    match rest {
        [cmd @ ..] if cmd[0] == "shell" => {
            // 设备端命令作为一个整体参数传入
            let out = shell(&cmd[1..].join(" "));
            let _ = std::io::stdout().write_all(out.as_bytes());
        }
        [cmd @ ..] if cmd[0] == "file" && cmd[1] == "send" => {
            // 推送的文件必须存在且有内容
            if !std::path::Path::new(&cmd[2]).is_file() || std::fs::metadata(&cmd[2]).map(|m| m.len() == 0).unwrap_or(true) {
                println!("[Fail]Error opening file");
            } else if let Some(to) = dev_file(&state(), &cmd[3]) {
                // 传到“文档”目录里的文件记在状态目录里
                if std::fs::create_dir_all(to.parent().unwrap()).is_ok() {
                    let _ = std::fs::copy(&cmd[2], to);
                }
            }
        }
        [cmd @ ..] if cmd[0] == "file" && cmd[1] == "recv" => {
            if let Some(from) = dev_file(&state(), &cmd[2]).filter(|p| p.is_file()) {
                let _ = std::fs::copy(from, &cmd[3]);
            } else {
                let (name, size) = file_of(&cmd[2]).copied().unwrap_or(("hello.txt", 18));
                let _ = std::fs::write(&cmd[3], content(name, 0, size as usize));
            }
        }
        [cmd @ ..] if cmd[0] == "fport" && cmd[1] == "ls" => {
            if let Some(dir) = state() {
                for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if let Some(local) = name.strip_prefix("fwd-").and_then(|n| n.strip_suffix(".pid")) {
                        let remote = std::fs::read_to_string(entry.path()).unwrap_or_default().lines().nth(1).unwrap_or("").to_string();
                        println!("{}\t\t{local} {remote}    [Forward]", std::env::var("FAKE_HDC_KEY").unwrap_or_else(|_| "HOSFAKE1".to_string()));
                    }
                }
            }
        }
        [cmd @ ..] if cmd[0] == "fport" && cmd[1] == "rm" => {
            if let Some(dir) = state() {
                let _ = std::fs::remove_file(dir.join(format!("fwd-{}.pid", cmd[2])));
                let _ = control(&format!("rm {}
", cmd[2].trim_start_matches("tcp:")));
            }
        }
        // fport tcp:<本机端口> <设备端地址>：请测试进程在本机该端口起转发（画面服务用 socket，控制通道用 tcp:8012 或抽象 socket）
        [_, local, remote] if rest.len() == 3 && local.starts_with("tcp:") => {
            let Some(listen) = port_of(local) else { return };
            // 加载了却出不了画面的采集库：接到不应答的画面服务上
            let silent = cast_lib(&state()).is_some_and(|lib| silent_libs().iter().any(|s| s == &lib));
            let kind = if !remote.contains("scrcpy_grpc_socket") {
                "input"
            } else if silent {
                "silent"
            } else {
                "video"
            };
            if control(&format!("add {listen} {kind}
")).is_some() {
                if let Some(dir) = state() {
                    let _ = std::fs::write(dir.join(format!("fwd-{local}.pid")), format!("0
{remote}
"));
                }
            }
        }
        _ => {}
    }
}

/// 把一行消息交给测试进程里的转发管理服务，读到 1 个字节表示对方已经处理完
fn control(msg: &str) -> Option<()> {
    let port: u16 = std::env::var("FAKE_HDC_CONTROL").ok()?.parse().ok()?;
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    s.write_all(msg.as_bytes()).ok()?;
    let mut ack = [0u8; 1];
    s.read_exact(&mut ack).ok()?;
    Some(())
}
