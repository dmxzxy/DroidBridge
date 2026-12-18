# iPhone 和 iPad 的 USB 投屏与操作

实验功能，面向 iOS / iPadOS 18 及以上设备。桌面版和服务版共用 [idevice 0.1.68](https://docs.rs/idevice/0.1.68/idevice/) 的 Rust 后端。无需开发者账号、签名证书、安装测试应用或在电脑上运行 Xcode。能否投屏和触控取决于设备、系统与开发者镜像实际提供的服务。尚未完成真机端到端验收。

## 连接和初始化

1. Windows 需要 Apple Mobile Device USB 驱动和服务，Linux 需要 usbmuxd 及 USB 权限，macOS 使用系统服务。使用数据线连接，解锁并[信任电脑](https://support.apple.com/zh-cn/109054)。侧栏每两秒更新一次。系统低于 18 的设备不显示。
2. 打开设备菜单的「iPhone 初始化」。点「在手机设置中显示入口」，在手机的「设置 → 隐私与安全性 → 开发者模式」中手动开启，按[Apple 指引](https://developer.apple.com/documentation/xcode/enabling-developer-mode-on-a-device)重启并确认。向导只请求显示入口。
3. 解锁后点「检测服务」。如需准备镜像，请先关闭该设备的投屏和其他调试工具，等待空闲 MCP 会话释放，再点「准备并挂载 DDI」。首次由 USB 节点下载镜像，逐文件校验后缓存。个性化可能需向 Apple TSS 发送设备芯片标识及随机数等签名参数。替换不同或未知版本会先卸载旧镜像，后续挂载失败时需重新操作。
4. 看到 HEVC 或截图帧服务后点「开始投屏」。如果尚未发现服务，等待几秒再检测。重启、更新系统或切换开发工具后也应重新检测。看到设备名称只表示 USB 发现成功。

## 镜像来源和离线导入

项目不分发 Apple 镜像。下载源为第三方项目 [DeveloperDiskImage 的固定提交](https://github.com/doronz88/DeveloperDiskImage/tree/a9ae4c1c47105d195d860badf04c0e2a835b99d8/PersonalizedImages)，版本为 27B52。镜像类型选择参考 [pymobiledevice3 的挂载实现](https://github.com/doronz88/pymobiledevice3/blob/master/pymobiledevice3/services/mobile_image_mounter.py)。所有来源均须匹配 [固定的大小和 SHA-256](../src/ios/ddi.rs)。

| 系统 | 缓存子目录 | ZIP 中应包含的文件 |
| --- | --- | --- |
| 18 至 26 | `Xcode_iOS_DDI_Personalized` | `BuildManifest.plist`、`Image.dmg`、`Image.dmg.trustcache` |
| 27 及以上 | `Xcode_iOS_DDI_Cryptex` | 以上三个同名文件，另含 `Image.dmg.cryptex_info` 和 `Image.dmg.root_hash` |

两种包的同名文件不能混用。可在「选择本地 ZIP」中上传一个对应目录的压缩包（最多 24 MiB），或直接把文件放到连接手机的节点的 `<数据目录>/ios-ddi/27B52/<缓存子目录>/`。数据目录可通过 `--data` 指定。缓存被修改时会拒绝挂载，可用正确的 ZIP 修复。导入本地包只能省去镜像下载，不能保证离线个性化。

## 运行方式和限制

- 控制通道与画面通道解耦，均无需开发者证书或安装测试应用：
  - **画面来源（按版本与主机自动选择）**：
    - **iOS 27 及以上**：优先使用 CoreDevice `DisplayService` 原生 HEVC 视频流（全平台支持，已带逐帧确认和 RCTL 流控），不可用时在 macOS 回退到 CoreMediaIO，再回退到截图帧；
    - **iOS 18 至 26 @ macOS 节点**：优先使用 macOS 原生 CoreMediaIO + VideoToolbox 硬件编码 **H.264 视频流**（最高 60 FPS，需在「系统设置 → 隐私与安全性 → 相机」中允许 DroidBridge 或运行它的终端访问相机）；Windows 等远程客户端通过该 macOS 节点观看同样享受高帧率；
    - **iOS 18 至 26 @ Windows / Linux 节点**：当前先回退到 CoreDevice `ScreenCaptureService` 截图帧（约 2 FPS，受限于系统单帧截图耗时；后续单独补全 Windows/Linux 高帧率采集）。
  - 可通过环境变量 `DROIDBRIDGE_IOS_VIDEO=auto|display|cmio|images` 强制指定画面源。浏览器解码 HEVC 需要系统支持和 WebCodecs，H.264 几乎全浏览器可用；局域网推荐 HTTPS。浏览器不支持 HEVC（或解码失败）时，服务端会把 HEVC 流转成 H.264 后再发给浏览器，也可用环境变量 `DROIDBRIDGE_IOS_HEVC_TRANSCODE=1` 强制转码。
- Universal HID 用于触控和虚拟键盘，浏览器支持最多五个触点。仅有画面服务时可以观看。主页、音量和锁屏键另需 Indigo HID。文字输入会替换手机剪贴板并发送 Command+V，需要 Pasteboard 和键盘服务。画面方向不对时，可手动旋转，点击坐标会跟随变换。
- MCP 使用 `list_devices` 返回的 `ios:<UDID>` 或 `<节点>/ios:<UDID>`。支持 `screenshot`、坐标 `tap`、`swipe`、`type_text`、`press_key` 与 `wait`。MCP 截图依赖截图服务。现有鉴权和中转机制适用，初始化接口要求管理权限。暂不支持 iOS 元素树、应用管理、文件管理、日志和声音转发。
- 在节点启动前设置 `DROIDBRIDGE_IOS_MODE=off` 可关闭发现。无需单独开启端口。

## 验证

只读探针打印开发者模式、镜像状态、RSD 服务列表，并在有 HID 时查询设备表面。连接多台设备时添加 `--serial UDID`。可选参数 `--reveal` 请求显示入口，`--mount` 执行挂载，`--frames` 连拍十帧截图并打印实际格式和耗时，`--cmio` 在 macOS 上实测 60 帧 CoreMediaIO H.264 帧率。显式添加 `--tap X Y` 会在手机上实际点击一次，坐标范围是 0 到 1，先将手机停在可以安全点按的页面。探针不会先启动 DisplayService。

```powershell
cargo run --locked --example ios_probe
cargo run --locked --example ios_probe -- --data ./data --mount --frames
```

在有 Playwright、Chrome 和 HEVC 解码支持的环境中运行模拟测试。浏览器测试模拟 USB 与 Lockdown，拦截初始化和投屏响应，验证向导、截图显示、触控消息及合成 HEVC 帧的解码与旋转。它无法验证真机挂载、服务授权和触控效果。

```powershell
cargo test --locked --lib ios::
cargo build --locked --bin droidbridge --example fake_adb
$env:BENCH_PROFILE = 'debug'
node tools/test-ios.js
```

