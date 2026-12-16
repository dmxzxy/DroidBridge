# iPhone 和 iPad 的 USB 投屏与操作

DroidBridge 使用 Rust [idevice 0.1.68](https://docs.rs/idevice/0.1.68/idevice/) 直接访问 USB 设备。桌面版和服务版内置相同的后端，无需 Python、FFmpeg、单独启动 devicehub_rs 或开放额外的监听端口。这个功能处于实验阶段。当前在 Windows 上用模拟设备和实际 Chrome 解码验证，尚无 iPhone 真机验收数据。

## 如何连接

1. Windows 需要可用的 Apple Mobile Device USB 驱动及服务，Linux 需要 usbmuxd 和 USB 权限，macOS 使用系统服务。插入支持数据传输的线缆，解锁手机并[确认信任电脑](https://support.apple.com/zh-cn/109054)。
2. 按下表完成设备准备，启动新版 DroidBridge。后台每两秒查询 USB 设备列表，只有新设备需要查询机型和系统版本。侧栏出现 iOS 版本标签后点设备行打开投屏。已经打开的窗口沿用原来的断线重连逻辑。
3. 在投屏中点击、按住拖动、使用主页键或文字输入框。CoreDevice 画面方向与手机不一致时点旋转按钮，客户端同步调整点击坐标。文字输入通过设备剪贴板和粘贴快捷键完成，会更换手机剪贴板内容。WDA 使用直接文字输入。
4. MCP 先调用 `list_devices`，使用返回的 `ios:<UDID>` 或 `<节点>/ios:<UDID>`。可用 `screenshot`、坐标 `tap`（可长按）、`swipe`、`type_text`、`press_key` 和 `wait`。支持主页、回车、退格，CoreDevice 还支持音量和锁屏。旋转后重新截图取坐标。未提供 iOS 元素树、应用管理、文件管理、日志、声音转发和多指手势。

| 选择条件 | 设备准备 | 画面与操作 |
| --- | --- | --- |
| iOS 27 及以上默认走 CoreDevice | 需要已配对的开发设备、[开发者模式](https://developer.apple.com/documentation/xcode/enabling-developer-mode-on-a-device)、匹配且已挂载的开发者磁盘映像（DDI）和可用的 DisplayService、HID 服务。部分系统版本或机型可能不提供这些服务。 | 进程内建立 USB 软件隧道，组装 RTP/HEVC 码流并通过现有 WebSocket 转发。浏览器或 WebView 通过 WebCodecs 解码 HEVC。支持连续触控。 |
| 低于 iOS 27 或强制 WDA | 必须已有匹配该版本、签名有效且正在运行的 WebDriverAgent，端口 8100。DroidBridge 不安装、不签名、不自动启动 WDA。 | 通过 USB 直接请求 WDA 截图，每台设备最多 10 次/秒，多个观看者共享。抬手后按起止位置执行点击、长按或拖动，实际响应取决于 XCTest。 |

旧版 iOS 没有统一的最低版本承诺。能否使用取决于设备上能否运行兼容的 WDA。[Appium 的非 Mac 主机方案](https://appium.github.io/appium-xcuitest-driver/latest/guides/non-macos-hosts/) 有自己的版本限制。这里通过 USB 直接访问 WDA，不依赖 Appium Server。首次[构建和签名 WDA](https://appium.github.io/appium-xcuitest-driver/latest/getting-started/device-setup/)可能仍需 Mac 和 Xcode。手机重启后应检查 DDI、信任或 WDA 是否仍有效。

## 选项与排障

- 默认自动发现。启动进程前设置 `DROIDBRIDGE_IOS_MODE=wda` 可以强制包括新版在内的设备使用 WDA，设置 `off` 停止发现。切换后重启服务。不要将 USB 复用服务或 WDA 端口暴露到局域网。
- 能看到设备只表示系统报告了机型和版本。投屏失败先检查配对和设备服务，再检查浏览器是否可用 HEVC。在局域网中使用 HTTPS。HEVC 解码能力受系统、驱动和浏览器影响，测试机上的 Chrome 与 Edge 表现不同。
- 当前只在连接设备的电脑上建立会话。通过其他电脑或浏览器观看、操控时复用 DroidBridge 的鉴权、共享和控制权机制。跨网传输时 CoreDevice 码率由设备决定，画质选项不调节 iOS 编码器。
- 当前实现参考 [idevice 工具的显示服务示例](https://github.com/jkcoxson/idevice/blob/master/tools/src/coredevice_stream.rs)。[devicehub_rs](https://github.com/jkcoxson/devicehub_rs) 有独立 GUI 和商业许可条件，本仓库没有打包该应用或采用其源代码。Rust 库按 MIT 授权。

## 验证范围

在仓库根目录构建服务和假 ADB，准备现有浏览器测试依赖 Playwright 与 Chrome，然后运行以下命令。测试用临时数据目录和回环端口，不需要实际手机。

```powershell
cargo build --locked --release --features desktop --bins
cargo build --locked --example fake_adb
cargo test --locked --lib ios::
node tools/test-ios.js
```

[浏览器测试](../tools/test-ios.js) 模拟 USB 复用服务、lockdown 和 WDA。用合成的 HEVC 关键帧单独检查浏览器解码与旋转。Rust 测试覆盖设备分流、HEVC 封包、时间戳回绕和触摸坐标。尚未验证真实的配对、隧道协商、编码、触控注入、设备旋转和锁屏恢复，也没有测试 macOS 或 Linux 主机。真机验收时应分别记录机型、系统、驱动、DDI 或 WDA 版本、首次出图、触控到画面响应和拔插恢复情况。

