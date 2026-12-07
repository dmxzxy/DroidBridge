# iOS 远程控制子系统 — 设计

> 目标：在**不改动任何现有 Android 远程控制代码**的前提下，为 DroidBridge 增加 iOS 设备的
> 发现、投屏、触控/键鼠、硬件按键、截图录屏与 AI 工具，并能被局域网内其他 DroidBridge
> 节点远程访问。
>
> 参考实现：`E:\aiWorkSpace\ios远程\Pane`（Windows 版 iPhone 投屏，基于 `pymobiledevice3`）。

## 1. 为什么这样分层

iOS 的投屏/控制链路和 Android 完全不同，且没有可用的 Rust 实现：

| | Android | iOS |
|---|---|---|
| 传输 | `adb`(USB/tcpip) | usbmuxd(USB, 127.0.0.1:27015) / Bonjour RemotePairing(Wi-Fi) |
| 会话隧道 | `adb forward` + `localabstract` | RSD / CoreDeviceProxy 用户态隧道（TLS + X25519 配对） |
| 画面 | H.264（MediaCodec） | **HEVC**（UDP RTP + RTCP/PLI） |
| 输入 | scrcpy 二进制控制协议 | HID over DTX（0–65535 归一化坐标） |
| 前置条件 | 打开 USB 调试 | 信任本机 + **开发者模式** + 挂载开发者镜像(DDI) |

重写这套协议栈代价极高且随 iOS 版本漂移。因此：

- **协议栈交给进程外的 Python 边车**（复用 `pymobiledevice3`，与 Pane 同源）；
- **Rust 侧只做三件事**：监督边车、把画面/输入归一化成 DroidBridge 自己的协议、接入现有的
  鉴权与远程节点代理；
- **backend 抽象成 trait**，将来可以换成纯 Rust 实现（`IosBackend`）。

```
 浏览器 / 桌面 WebView                    DroidBridge 节点 (Rust)                iOS 边车 (Python)
┌────────────────────┐   WS /api/ios/*  ┌──────────────────────────┐  NDJSON  ┌────────────────────┐
│ web/js/ios.js      │ ───────────────▶ │ src/ios/                 │ ───────▶ │ tools/ios/bridge.py│
│  HEVC→canvas       │                  │  routes  session backend │ stdin    │  pymobiledevice3   │
│  触控/HID          │ ◀─────────────── │  sidecar client          │ ◀─────── │  ScreenStreamServer│
└────────────────────┘                  └───────────┬──────────────┘  stdout  └─────────┬──────────┘
                                                    │ HTTP 127.0.0.1:<port>             │
                                                    └──── /codec /stream.bin /touch ────┘
                                                          /key /button /pli /restart
```

**为什么视频/输入要绕开 Python 的 HTTP 直连**：`/stream.bin` 是 60fps 的高频路径，多经过一层
就够了；边车只负责「拉起/销毁 ScreenStreamServer 并告诉我端口」，画面与输入由 Rust 直接连到
那个端口，避免额外的转发与解析开销。

## 2. 与现有工程的接缝（只加不改）

| 位置 | 改动 | 说明 |
|---|---|---|
| `src/lib.rs` | `pub mod ios;` + `router()` 里 `.merge(ios::routes())` + `ASSETS` 两条 | 放在 `.layer(auth)` **之前**，因此 iOS 接口自动继承跨站拦截、配对、令牌、`manage` 权限 |
| `src/lib.rs` `start()` | 一行 `ios::init(&state)` | 幂等；负责在后台启动边车（懒启动，首个 iOS 请求时才真正拉起） |
| `web/index.html` | 一个 `<link>`、一个 `<div id="iosLists">`、一个 `<script>` | `renderSide()` 只 `replaceChildren` 自己的 `#lists`，兄弟节点不受影响 |
| `web/js/i18n.js` | 追加 EN 词条 | 中文为键 |
| `src/remote.rs` `SOURCES` | 追加 `src/ios/*` 与 `web/ios.css`、`web/js/ios.js` | `sources_cover_all_project_files` 测试要求 |
| `src/mcp.rs` | 3 行：工具表追加 `ios::agent::tools()`，dispatch 落到 `ios::agent::call` | AI 工具的汇总点 |

**不新增 `AppState` 字段**：iOS 状态用模块内 `OnceLock<Ios>`。删掉 `src/ios/` + 上述几行即完全回退。

## 3. 模块划分

```
src/ios/
  mod.rs       对外入口：routes() / init() / 共享类型；模块级 OnceLock
  backend.rs   trait IosBackend（list/start/stop/pair/screenshot）+ IosDevice/IosSession 数据结构
  sidecar.rs   SidecarBackend：Python 定位、venv 安装、子进程生命周期、NDJSON 收发、崩溃重启
  client.rs    极简 HTTP/1.1 客户端：JSON 请求 + chunked 流式读取（连 ScreenStreamServer）
  session.rs   每设备共享会话：多观看者、控制权仲裁、帧重封装、丢帧与关键帧请求
  routes.rs    axum handler（/api/ios/*、/ws/ios/stream）
  agent.rs     iOS 的 AI/MCP 工具（截图、点按、滑动、按键、输入文本）
tools/ios/bridge.py   边车（NDJSON 控制通道）
web/js/ios.js         前端（侧栏分区、投屏、输入、录屏）
web/ios.css
```

### 3.1 `IosBackend`

```rust
enum IosBackend {            // 用例替代 dyn：trait 方法非对象安全，且只有两种实现
    Sidecar(SidecarBackend),
    // Native(NativeBackend),  ← 纯 Rust 后路，占位
}
```

方法（异步）：`list()`、`start(udid, transport)`、`stop(session)`、`pair_wifi(udid)`、
`screenshot(session)`、`status()`。`session.rs` 只依赖 backend，不关心是边车还是原生。

## 4. 会话模型（与 Android 对齐）

- **一台 iPhone 一个共享会话**：`IosSession` 持有 backend 会话 id、ScreenStreamServer 端口、
  观看者列表、控制权仲裁（直接复用 `crate::scrcpy::Arbiter`，纯逻辑、无 Android 状态）。
- **多观看者**：Python 侧 `ScreenStreamServer` 已经按订阅者 fan-out（每订阅者一个 64 深度队列，
  掉队清队列 + 请求 IDR）。Rust 侧每个观看者再各有一条有界 WS 队列，慢了只丢 delta 帧。
- **控制权**：先动者得、停手 3 秒释放，抢占时给前一人补发 `release`，语义与 Android 一致。
- **最后一人离开**：立即停掉后端会话（与 Android 一致），避免 iPhone 上一直挂着 displayservice
  和开发者镜像。下次打开会重新走一次隧道（DDI 已挂载，通常 1–3 秒）。

## 5. 画面协议（复用 Android 的信封）

二进制帧保持 `[flags u8][pts u64 BE][payload]`：

- `flags bit0` = 配置包（这里不用，HEVC 的 VPS/SPS/PPS 通过 `{"type":"codec"}` 一次性下发）
- `flags bit1` = 关键帧（源帧 type 0 或 2）
- `flags bit2` = 音频（本期不支持）

客户端拿到 `codec` + `description`(base64 hvcC) 后 `VideoDecoder.configure`，
之后每帧 `EncodedVideoChunk({type: key|delta, timestamp, data})`。

> HEVC 参数集是**带外**（hvcC）的，`description` 必须在第一帧之前到达；WS 的有序性保证
> 先发 `codec` 文本帧即安全。

## 6. 输入协议（文本帧，与触控同一条 WS）

| 消息 | 语义 |
|---|---|
| `{"t":"touch","action":0\|1\|2,"x":0..65535,"y":0..65535}` | 0=按下 1=抬起 2=移动 |
| `{"t":"key","usages":[4,5]}` | 当前**按下集合**的 HID usage（空数组=全部松开） |
| `{"t":"button","name":"home\|lock\|volume-up\|volume-down\|mute\|siri","state":"press\|down\|up"}` | 硬件按键 |
| `{"t":"rotate"}` / `{"t":"reset_video"}` / `{"t":"restart"}` | 旋转 / 请求关键帧 / 重启串流 |

走 WS 而不是 HTTP-per-event，是因为 Pane 用 HTTP 时必须自己排队避免乱序（`pumpTouches`）；
WS 天然有序。

iOS 特有、必须保留的两个前端启发式（Pane 的经验）：

1. **底部边缘上滑 → Home**：注入太慢，iOS 不认这种 flick。所以本地拦截「从底边开始的拖动」，
   按手势停顿判断单击 Home 还是双击进多任务。
2. **Ctrl+C/V/X/A/Z → ⌘**：其余 Ctrl 组合留给浏览器。

## 7. 生命周期与错误

边车状态机：`Absent → Installing → Starting → Ready → Failed`。

- 首次 iOS 请求触发懒启动；启动失败不阻塞 Android 功能，`/api/ios/status` 如实报告原因。
- 边车崩溃按 1/2/4 秒重启，60 秒内 3 次失败标记 `Failed`（与插件宿主同款策略）。
- 错误文案直接对齐 Pane 的 `_plain()`：把 `DeveloperModeIsNotEnabled` / `InvalidHostID` /
  `UserspaceTunnelUnavailable` 等翻译成「去打开开发者模式 / 去点信任 / 需要 iOS 17.4+」，
  这是 iOS 接入 90% 的失败来源。

## 8. 三平台

| | usbmuxd | Python | 备注 |
|---|---|---|---|
| Windows | Apple Devices 的 `Apple Mobile Device Service`（127.0.0.1:27015） | `python`/`py -3` | 主力平台，Pane 已验证 |
| macOS | 系统自带 `/var/run/usbmuxd` | `python3` | |
| Linux | 需 `usbmuxd` 守护进程（libusbmuxd/udev 规则） | `python3` | 需要在 status 里明确提示缺哪个 |

边车发现顺序：`DROIDBRIDGE_IOS_BRIDGE`（直接给可执行文件/脚本）→ `<data>/ios/venv` 里的解释器 →
`python3` / `python` / `py -3`（校验 `import pymobiledevice3`）。缺失时可 `POST /api/ios/setup`
自动创建 venv 并 `pip install pymobiledevice3`（本机管理权限）。

## 9. 测试

- **单元**：帧重封装、chunked 解码、设备 JSON 解析、仲裁与丢帧状态机。
- **端到端**：`tests/ios_bridge.rs` 起一个**假边车**（在进程内用 `tokio::net::TcpListener` 说
  NDJSON 与 `/stream.bin`），验证「列表 → 启动 → 收帧 → 输入 → 关闭」整条链路，不需要真机。
- 前端：`node tools/check-ui.js`（语法、全局重名、i18n 覆盖）。

## 9. 设备日志（syslog）

Android 的对应物是 logcat。iOS 走 lockdown 的 `com.apple.syslog_relay`，边车用
`pymobiledevice3.services.syslog.SyslogService.watch()` 读，**每 20 行或 200ms 攒一批**
用 NDJSON 事件发上来（`{"ev":"syslog","udid":…,"lines":[…]}`），主进程用
`broadcast` 转给 `/ws/ios/logs`，前端沿用 Android 那套 `.lpanel` 样式停靠在画面右侧。

- 多个人同时看同一台设备的日志时只会有**一个** syslog 订阅（`log_start`/`log_stop` 按引用计数）；
- 前端再做一层 80ms 合并，缓冲上限 3000 行、DOM 上限 1200 行，暂停时只在内存里累积；
- 与 Android 的差异：iOS 的日志行没有统一的 level 字段，所以面板只有关键字过滤（支持
  `-排除`），没有级别下拉框。

### 9.1 只看当前应用（对齐 Android 的 ⊙）

iOS 没有公开的“当前前台应用”接口（`AccessibilityAudit` 能读，但它会真的移动设备上的
辅助功能焦点，侵入性太强，没用）。这里用两层、互不依赖的信号：

1. **前台切换提示**：`SpringBoard` / `FrontBoard` 打的 `frontmost…` / `foreground…` 行，
   从中取包名（措辞随版本变化，正则只要求关键字后面出现包名形状的 token）；
2. **最近在打日志的应用进程**：行里的 `<可执行名>[<pid>]` 命中已安装应用表时，就认为它
   是当前应用——实际用起来和前台应用几乎一致（前台应用才持续输出）。

已安装应用表由 `installation_proxy`（`get_apps(application_type="User")`）一次拉取并缓存，
用来把**可执行名**（Safari 是 `MobileSafari`、设置是 `Preferences`）反查成**包名 + 显示名**；
拿不到表时退化成只按进程名过滤。

前端：下拉框列出已安装应用；`⊙` 跟随当前应用（应用切换时自动改过滤），再点一次取消。
过滤用 `可执行名(...)[pid]` 的锚定正则，避免误中正文里出现的同名字样。

## 10. 已知限制

| 限制 | 原因 | 影响面 |
|---|---|---|
| **一台电脑同时只能投一台 iPhone** | `pymobiledevice3` 的用户态隧道是进程级的（PyTCP 全局栈，一个进程一条隧道），第二台会明确报“同一时间只支持一台 iPhone 投屏” | 只影响 iOS；安卓与远程电脑不受影响 |
| 没有 `read_screen`（元素树） | `AXAudit` 只给审计信息，没有元素坐标；带坐标的树要 WebDriverAgent | AI 走「截图 → 看图 → 点按」 |
| 画面是 HEVC | 设备只给 HEVC；Chrome/Edge/Safari 支持，Linux 上的 Chromium 可能没有解码器 | 界面会提示浏览器不支持 |
| **Windows 需要系统 HEVC 解码器** | Chromium/WebView2 在 Windows 上解 HEVC 走 Media Foundation，依赖商店的「HEVC 视频扩展」；没装时 `VideoDecoder.isConfigSupported` 对所有 HEVC 写法都返回 false | 界面提示安装并给出商店入口；这是 Windows 客户端唯一的外部前置条件 |
| 没有音频 | `ScreenStreamServer` 有 `/audio.bin`，但 Windows 解不了 AAC-ELD，需要先做软解 | — |
| 远程节点上的 iPhone 不进 AI 工具 | 输入要走会话的仲裁通道，跨节点还需额外接口 | 界面投屏的远程代理正常 |
| 每次启动都要重走隧道 | 最后一人离开即停会话（与 Android 一致） | DDI 已挂载，通常 1–3 秒 |

## 11. 后续

- 纯 Rust backend（RSD 隧道 + RTP/RTCP + DTX HID）；
- iOS 音频转发（ScreenStreamServer 有 `/audio.bin`，Windows 上 AAC-ELD 解码另需处理）；
- `read_screen`：`AXAudit` 只给审计信息、没有元素坐标，要拿到带坐标的元素树需要
  WebDriverAgent。本期 AI 走「截图 + 看图估坐标 + 点按」（`ios_screenshot` → `ios_tap`），
  坐标空间与 Android 的 `screenshot → tap` 一致；
- 远程节点上的 iPhone 暂不参与 AI 工具（`ios_list_devices` 只列本机）：输入要走会话的
  仲裁通道，跨节点还需要 `/api/ios/input` 这类接口；界面投屏的远程代理不受影响；
- iOS 上的文件管理/应用管理（libimobiledevice 的 `afc`/`installation_proxy`）。
