# iOS 子系统协议契约

三份契约：**Rust ↔ 边车（NDJSON）**、**Rust ↔ ScreenStreamServer（HTTP）**、
**浏览器 ↔ Rust（WS + HTTP）**。三份都必须逐字实现，改动要同步本文件。

---

## 1. Rust ↔ 边车：NDJSON over stdin/stdout

Rust 侧最终形态（重新实现时照此对齐）：

```
<解释器> -u <bridge.py>
  env: DROIDBRIDGE_IOS_DATA=<data_dir>/ios
  cwd: <data_dir>
  stdin/stdout 管道；stderr 直接进主进程日志
```

**每行一个 UTF-8 JSON 对象，不得有其它输出。** 日志一律写 stderr。

### 1.1 握手

边车进程启动后**必须立刻**输出一行：

```json
{"ev":"ready","proto":1,"python":"3.12.10","pymobiledevice3":"11.28.0"}
```

`pymobiledevice3` 导入失败时也要输出 ready，但值为 `null` 并带 `"error"`：

```json
{"ev":"ready","proto":1,"python":"3.12.10","pymobiledevice3":null,"error":"No module named 'pymobiledevice3'"}
```

Rust 在 20 秒内读不到 ready 判定启动失败。

### 1.2 请求 / 响应

请求：`{"id":<int>,"m":"<method>", ...参数}`
成功：`{"id":<int>,"ok":true,"r":{...}}`
失败：`{"id":<int>,"ok":false,"e":"人类可读原因","code":"<机器码>"}`

`id` 由 Rust 自增；响应必须带同一个 `id`。方法之间可乱序完成（长任务不得阻塞短任务）。

失败 `code` 取值：`developer_mode` `not_paired` `not_found` `unsupported_ios` `usbmuxd`
`tunnel` `mount_failed` `no_screenshot` `internal`。Rust 直接把这些码映射成界面提示。

### 1.3 方法

#### `devices`
```json
→ {"m":"devices"}
← {"devices":[{
     "udid":"00008110-001A2C3E0E91801E",
     "name":"张三的 iPhone",
     "model":"iPhone 15 Pro",
     "product_type":"iPhone16,1",
     "ios_version":"18.2",
     "build":"22C150",
     "connection":"usb",            // usb | wifi
     "paired":true,
     "developer_mode":true,         // true/false/null(未知)
     "screen":{"width":1179,"height":2556}   // 未知时省略
   }]}
```
必须 ≤ 8 秒；usbmuxd 不可用时 `← {"ok":false,"code":"usbmuxd","e":"..."}`。
USB 与 Wi-Fi 各有一台时要能合并（同 udid 优先 usb）。

#### `start`
```json
→ {"m":"start","udid":"...","transport":"auto"}   // auto | usb | wifi
← {"session":"s1","udid":"...","port":54321,"transport":"usb"}
```
* 同一 `udid` 重复调用**幂等**：已运行则直接返回原 `session`/`port`。
* 首次调用可能要挂载开发者镜像，允许耗时到 **180 秒**；Rust 超时 240 秒。
* `port` 必须是**已经可以接受连接**的 ScreenStreamServer 端口（可以先返回 503，但要能连上）。
* `auto` 时按「USB 在线 → usb，否则 wifi 已配对 → wifi」选择。

#### `stop`
```json
→ {"m":"stop","session":"s1"}
← {"stopped":true}
```
停止该会话的 ScreenStreamServer 与隧道，不存在的 `session` 也返回 `stopped:true`（幂等）。

#### `status`
```json
→ {"m":"status"}
← {"usbmuxd":true,"sessions":[
     {"session":"s1","udid":"...","port":54321,"phase":"running","transport":"usb","error":null}
   ]}
```
`phase` ∈ `starting|running|error`。

#### `pair_wifi`
```json
→ {"m":"pair_wifi","udid":"..."}
← {"paired":true}
```
需要 USB 在线（一次性写入 RemotePairing 记录）。

#### `screenshot`
```json
→ {"m":"screenshot","session":"s1"}
← {"png":"<base64>"}
```
尽力而为：优先 CoreDevice/DVT 截图，退回 `screenshotr`。都不可用时
`← {"ok":false,"code":"no_screenshot","e":"..."}`。

#### `shutdown`
```json
→ {"m":"shutdown"}
← {"bye":true}
```
随后进程退出（0）。

### 1.4 事件

任何时候都可以发（带 `ev`、不带 `id`）：

```json
{"ev":"log","level":"info","msg":"mounting developer image"}
```

Rust 只记日志，不据此改变状态。

---

## 2. Rust ↔ ScreenStreamServer（每条会话一个端口）

基址 `http://127.0.0.1:<port>`。**必须发送 `Host: 127.0.0.1:<port>`**（服务端会拒绝 Origin
与 Host 不匹配的请求）。

| 方法 | 路径 | 请求体 / 响应 |
|---|---|---|
| GET | `/codec` | `{"codec":"hvc1.1.6.L93.B0","description":"<base64 hvcC>"}`；未就绪时 `503` |
| GET | `/stream.bin` | `200` + `Transfer-Encoding: chunked`，见下 |
| POST | `/touch` | `{"type":"contact"\|"release"\|"tap","x":0..65535,"y":0..65535}` |
| POST | `/key` | `{"usages":[4,5]}` 当前按下的 HID usage 集合，空数组=全松 |
| POST | `/button` | `{"name":"home"\|"lock"\|"volume-up"\|"volume-down"\|"mute"\|"siri","state":"press"\|"down"\|"up"}` |
| POST | `/pli` | 请求关键帧（空体） |
| POST | `/restart` | 重启设备端串流（空体） |
| POST | `/rotate` | 旋转（空体） |

`/stream.bin` 每帧：`[len u32 BE][type u8][payload(len-1 字节)]`

* `type 0` = 关键帧（IDR）
* `type 1` = 非关键帧
* `type 2` = 重置后的关键帧（解码器应重建）

`payload` 是 **hvcC 模式**的 HEVC 数据（长度前缀 NALU），配合 `/codec` 的 `description` 使用。

---

## 3. 浏览器 ↔ Rust

### 3.1 `WS /ws/ios/stream`

查询参数：`serial`(必填，udid)、`peer`(远程节点 id)、`vid`(观看者 id，重连保持不变)、
`who`(显示名)、`transport`(auto/usb/wifi)。

**服务端 → 客户端，文本帧（按此顺序）：**

```json
{"type":"status","msg":"正在挂载开发者镜像…"}                                  // 0..n 条
{"type":"codec","codec":"hvc1.1.6.L93.B0","description":"<base64 hvcC>"}
{"type":"meta","device_name":"iPhone 15","serial":"...","transport":"usb"}
{"type":"viewers","you":"<vid>","list":[{"id":"<vid>","name":"小王"}],"controller":"<vid>|null","controller_name":"小王|null"}
{"type":"busy","by":"小王"}
{"type":"error","msg":"..."}                                                   // 之后关闭
```

`codec` 必须在第一条二进制帧之前送达。

**服务端 → 客户端，二进制帧：** `[flags u8][pts u64 BE][payload]`，
`bit1`=关键帧，`bit2`=音频（本期不发），`bit0`=配置包（本期不发）。

**客户端 → 服务端，文本帧：**

```json
{"t":"touch","action":0,"x":32768,"y":65535}
{"t":"key","usages":[4,5]}
{"t":"button","name":"home","state":"press"}
{"t":"rotate"}
{"t":"reset_video"}
{"t":"restart"}
```

`x`/`y` 是 **0–65535 归一化值**（iOS HID 原生坐标），不是设备像素。

### 3.2 HTTP

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/ios/status?peer=` | `{"available":bool,"runtime":{"state":"absent\|installing\|starting\|ready\|failed","python":"3.12.10","pymobiledevice3":"11.28.0","detail":""},"sessions":[],"usbmuxd":true}` |
| POST | `/api/ios/setup` | 安装/修复 venv；`{"ok":true}` 或 `{"error":"..."}`（仅本机、需 manage） |
| GET | `/api/ios/devices?peer=` | `{"devices":[IosDevice…], "runtime":{…}}`；每台附加 `busy`(是否已有会话)、`display_name`、`blocked`(不能投屏的原因，可为 null) |
| POST | `/api/ios/session?peer=` | `{"udid":"...","transport":"auto"}` → `{"serial":"...","port":54321}` |
| DELETE | `/api/ios/session/{udid}?peer=` | `{"stopped":true}` |
| POST | `/api/ios/pair-wifi?peer=` | `{"udid":"..."}` → `{"paired":true}` |
| POST | `/api/ios/button?peer=` | `{"udid":"...","name":"home","state":"press"}`（MCP/右键菜单用） |
| POST | `/api/ios/screenshot?peer=` | `{"udid":"..."}` → **`image/png` 原始字节**（不是 base64；前端直接 `blob`） |

所有接口都带 `?peer=` 转发语义（与 Android 一致：浏览器只跟本机说话）。

### 3.3 截图与录屏

iOS 的截图/录屏**不需要新后端**：

* 截图：前端 `canvas.toBlob("image/png")` → `POST /api/media/shot?device=<名称>`
* 录屏：`MediaRecorder` 录 canvas → `POST /api/media/rec/start` / `rec/{id}?seq=` / `rec/{id}/finish`

即 Preferences 里已有的相册链路，`media.rs` 一行不改。
