#!/usr/bin/env python3
"""DroidBridge iOS 边车。

把 `pymobiledevice3` 的 iOS 屏幕串流能力暴露给 Rust 主进程。协议见
`docs/ios/PROTOCOL.md` 第 1 节：**stdin/stdout 上的 NDJSON**，一行一个 JSON 对象，
stdout 里除此之外**不允许有任何输出**（日志一律写 stderr）。

设计要点
--------
* 一个 asyncio 事件循环跑到底：stdin 由后台线程按行读、投递进 `asyncio.Queue`，
  每个请求一个 task——`start` 可能卡 3 分钟（首次挂载开发者镜像），不能挡住 `devices`。
* 每个会话 = 一条 RSD 隧道 + 一台 `ScreenStreamServer`（绑在 127.0.0.1 的临时端口）。
  Rust 侧直接连那个端口取 `/stream.bin`、发 `/touch`，这里不转发高频数据。
* 所有 `pymobiledevice3` 导入都放在函数内部：没有设备、甚至没装这个库时，
  进程也要能起来并如实报告原因，而不是崩掉。

协议实现参考：`Pane`（pane-iphone-mirror-windows，GPL-3.0）的 handset/screen.py 与
handset/wifi.py；这里独立重写，只借鉴其隧道与就绪判定思路。
"""

from __future__ import annotations

import asyncio
import http.client
import json
import logging
import os
import platform
import re
import socket
import sys
import threading
import time
import traceback
from pathlib import Path
from typing import Any, Optional

PROTO = 1
DATA_DIR = Path(os.environ.get("DROIDBRIDGE_IOS_DATA") or ".").expanduser()
DISPLAY_SERVICE = "com.apple.coredevice.displayservice"
LOCKDOWN_PORT = 62078
STREAM_READY_TIMEOUT = 25.0
# `ScreenStreamServer` / CoreDevice 显示服务在 11.x 才成熟；更旧的版本连模块都没有
MIN_PMD_VERSION = (11, 28)

logging.basicConfig(
    level=logging.INFO,
    stream=sys.stderr,
    format="%(asctime)s %(levelname)s %(name)s: %(message)s",
)
log = logging.getLogger("ios-bridge")

_STDOUT_LOCK = threading.Lock()

# stderr 是给人看的：统一走 UTF-8，免得 Windows 控制台用 cp936 把中文写成乱码
try:
    sys.stderr.reconfigure(encoding="utf-8", errors="replace")
except Exception:  # noqa: BLE001
    pass


# ---------------------------------------------------------------- 输出


def emit(obj: dict[str, Any]) -> None:
    """往 stdout 写一行 JSON。ensure_ascii=True：Windows 控制台编码再怪也不会炸。"""
    line = json.dumps(obj, ensure_ascii=True)
    with _STDOUT_LOCK:
        try:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()
        except (BrokenPipeError, ValueError):
            os._exit(0)


# ---------------------------------------------------------------- 错误


class BridgeError(Exception):
    def __init__(self, code: str, msg: str) -> None:
        super().__init__(msg)
        self.code = code
        self.msg = msg


DEVELOPER_MODE_MSG = (
    "需要打开开发者模式：iPhone 上进入 设置 → 隐私与安全性 → 开发者模式，"
    "打开后手机会重启，重启后解锁并点“打开”，再重新投屏"
)
TRUST_MSG = "这台 iPhone 还没信任本机：解锁手机，点“信任此电脑”"
LOCKED_MSG = (
    "iPhone 现在不接受投屏：请先解锁手机（输入锁屏密码）并保持解锁状态；"
    "如果屏幕弹出“信任此电脑”，点一下信任再重试"
)
USB_MSG = (
    "连不上 iPhone：请用数据线连接手机并在屏幕上点“信任”；"
    "若要走 Wi-Fi，需要先插线完成一次 Wi-Fi 配对，并确认手机与本机在同一个网络"
)
TUNNEL_MSG = (
    "iPhone 没有提供投屏服务：需要 iOS 17.4 及以上、已信任本机、已打开开发者模式并保持解锁"
)


def classify(exc: BaseException) -> BridgeError:
    """把 pymobiledevice3 的异常翻译成「机器码 + 一句人话」。"""
    name = type(exc).__name__
    text = str(exc).strip()
    low = f"{name} {text}".lower()
    if "developermode" in low:
        return BridgeError("developer_mode", DEVELOPER_MODE_MSG)
    if "invalidhostid" in low or "pairingdialog" in low or "userdeniedpairing" in low:
        return BridgeError("not_paired", TRUST_MSG)
    # 锁屏 / 刚重启：lockdown 拒绝读值、CoreDeviceProxy 报 NotPaired、usbmuxd 拒绝 SavePairRecord
    # （183）。这几种都不是线材问题，提示要指向“解锁手机”。
    if ("getprohibited" in low or "not allow reading this value" in low
            or "notpaired" in low or "not paired" in low or "savepairrecord" in low):
        return BridgeError("locked", LOCKED_MSG)
    if name in {"ConnectionFailedToUsbmuxdError", "NoUsbmuxdConnectionError"} or "27015" in low or "usbmux" in low:
        return BridgeError("usbmuxd", USB_MSG)
    if "devicenotfound" in low or "device not found" in low:
        return BridgeError("not_found", "没有找到这台 iPhone，请确认数据线已连接、手机已解锁")
    if "userspacetunnelunavailable" in low or "coredeviceproxy" in low or "invalidservice" in low:
        return BridgeError("tunnel", TUNNEL_MSG)
    if "passwordprotected" in low or "locked" in low:
        return BridgeError("not_paired", "iPhone 已锁屏：请解锁后再投屏")
    if "mediainuse" in low or "media in use" in low:
        return BridgeError("tunnel", "这台 iPhone 正在被别的程序投屏（如 Xcode / Pane），请先关掉它")
    if "mount" in low and "image" in low:
        return BridgeError("mount_failed", f"开发者镜像挂载失败：{text or name}")
    if isinstance(exc, asyncio.TimeoutError):
        return BridgeError("tunnel", "连接 iPhone 超时：请重新插拔数据线后重试")
    return BridgeError("internal", text or name)


# ---------------------------------------------------------------- lzfse / lzss 兜底


def install_shims() -> None:
    """`pyimg4` 在 import 时会要求编译版 `lzfse`/`lzss`；挂载开发者镜像用不到它们。

    装不上（没有 C 编译链）时注入最小替身，让 import 通过。
    """
    for name in ("lzfse", "lzss"):
        try:
            __import__(name)
        except Exception:
            mod = type(sys)(name)
            mod.compress = lambda data, _n=name: (_ for _ in ()).throw(RuntimeError(f"{_n} compression is unavailable"))
            mod.decompress = lambda data, _n=name: (_ for _ in ()).throw(RuntimeError(f"{_n} decompression is unavailable"))
            sys.modules[name] = mod
            log.info("installed %s shim", name)


# ---------------------------------------------------------------- 设备


async def _mux_devices() -> list[Any]:
    from pymobiledevice3.usbmux import list_devices

    try:
        return await list_devices()
    except Exception as exc:  # noqa: BLE001 - 统一翻译
        raise classify(exc) from exc


def _wifi_paired_udids() -> list[str]:
    try:
        from pymobiledevice3.pair_records import iter_remote_paired_identifiers

        return sorted(set(iter_remote_paired_identifiers()))
    except Exception:
        return []


async def _lockdown_values(udid: str) -> tuple[dict[str, Any], Optional[bool]]:
    """读设备信息与开发者模式状态。失败时返回空字典，不影响设备仍然被列出来。"""
    from pymobiledevice3.lockdown import create_using_usbmux

    values: dict[str, Any] = {}
    dev_mode: Optional[bool] = None
    lockdown = None
    try:
        lockdown = await asyncio.wait_for(create_using_usbmux(serial=udid, autopair=False), timeout=5)
        try:
            raw = await asyncio.wait_for(lockdown.get_value(), timeout=5)
            if isinstance(raw, dict):
                values = raw
        except Exception:
            pass
        # 锁屏 / 没信任时这一步常常空转，读完信息就行，别为一个提示多等几秒
        if values:
            try:
                dev_mode = bool(await asyncio.wait_for(lockdown.get_developer_mode_status(), timeout=2.5))
            except Exception:
                dev_mode = None
    except Exception as exc:  # noqa: BLE001
        log.debug("lockdown for %s failed: %s", udid, exc)
    finally:
        if lockdown is not None:
            try:
                await lockdown.close()
            except Exception:
                pass
    return values, dev_mode


# 设备信息缓存：界面每 5 秒轮询一次，没必要每次都重开 lockdown（手机锁屏时一次要几秒）
INFO_CACHE: dict[str, tuple[float, dict[str, Any], Optional[bool]]] = {}
INFO_TTL = 30.0


async def _device_info(udid: str) -> tuple[dict[str, Any], Optional[bool]]:
    hit = INFO_CACHE.get(udid)
    now = time.monotonic()
    if hit is not None and now - hit[0] < INFO_TTL:
        return hit[1], hit[2]
    values, dev_mode = await _lockdown_values(udid)
    if values:
        INFO_CACHE[udid] = (now, values, dev_mode)
    return values, dev_mode


async def devices_payload() -> dict[str, Any]:
    mux = await _mux_devices()
    out: list[dict[str, Any]] = []
    seen: set[str] = set()
    for dev in mux:
        udid = dev.serial
        seen.add(udid.lower())
        values, dev_mode = await _device_info(udid)
        connection = "usb" if dev.is_usb else "wifi"
        out.append(_device_entry(udid, connection, values, dev_mode))
    # 已为 Wi-Fi 配对、但当前不在 usbmuxd 里的设备也列出来（用户可以选择 Wi-Fi 投屏）。
    # 有 RemotePairing 记录就说明已经信任过本机，所以 paired 记为真。
    for udid in _wifi_paired_udids():
        if udid.lower() in seen:
            continue
        entry = _device_entry(udid, "wifi", {}, None)
        entry["paired"] = True
        entry["developer_mode"] = None
        out.append(entry)
    return {"devices": out}


def _device_entry(udid: str, connection: str, values: dict[str, Any], dev_mode: Optional[bool]) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "udid": udid,
        "name": str(values.get("DeviceName") or ""),
        "model": str(values.get("ProductType") or ""),
        "product_type": str(values.get("ProductType") or ""),
        "ios_version": str(values.get("ProductVersion") or ""),
        "build": str(values.get("BuildVersion") or ""),
        "connection": connection,
        "paired": bool(values) and values.get("PasswordProtected") is not None or bool(values),
        "developer_mode": dev_mode,
    }
    # 有 ProductType 说明 lockdown 通了，也就是已经信任
    entry["paired"] = bool(values)
    return entry


# ---------------------------------------------------------------- 隧道 / 会话


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def _probe_http(port: int) -> bool:
    try:
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=1.5)
        conn.request("GET", "/codec")
        resp = conn.getresponse()
        resp.read()
        conn.close()
        return True
    except OSError:
        return False


async def _wait_http(port: int, timeout: float) -> bool:
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout
    while loop.time() < deadline:
        if await asyncio.to_thread(_probe_http, port):
            return True
        await asyncio.sleep(0.15)
    return False


class Session:
    def __init__(self, sid: str, udid: str, transport: str, port: int) -> None:
        self.id = sid
        self.udid = udid
        self.transport = transport
        self.port = port
        self.phase = "starting"
        self.error: Optional[str] = None
        self.ready = asyncio.Event()
        self.task: Optional[asyncio.Task[None]] = None

    def payload(self) -> dict[str, Any]:
        return {
            "session": self.id,
            "udid": self.udid,
            "port": self.port,
            "phase": self.phase,
            "transport": self.transport,
            "error": self.error,
        }


SESSIONS: dict[str, Session] = {}
_SESSION_LOCK = asyncio.Lock()
_SEQ = 0


def _open_tunnel(udid: str, transport: str):
    """no-root RSD 隧道。

    `PreferredRsdTunnel` 内部就是 `UserspaceRsdTunnel`：先试 iOS 17.4+ 的 CoreDeviceProxy
    （走 USB lockdown），不通再退到 Bonjour RemotePairing（Wi-Fi）。所以 USB 与 Wi-Fi
    用同一个入口，`transport` 只用于回报给界面。
    """
    from pymobiledevice3.remote.rsd_tunnel import PreferredRsdTunnel

    if transport == "wifi":
        # Wi-Fi 上没有 lockdown 可配对，别让它去尝试自动配对
        return PreferredRsdTunnel(serial=udid, autopair=False)
    return PreferredRsdTunnel(serial=udid, autopair=True)


def _patch_eager(server: Any) -> None:
    """Windows 解不了 AAC-ELD：只提早拉视频流，音频等真有人要再说。

    `ScreenStreamServer` 把 `_eager_stream_start` 当实例属性来调，所以直接覆盖即可。
    """
    from pymobiledevice3.remote.core_device.display_service import is_media_in_use_error

    async def eager_video_only() -> None:
        try:
            await server._ensure_fresh_stream(force=False)  # noqa: SLF001 - 上游没有公开接口
        except Exception as exc:  # noqa: BLE001
            if is_media_in_use_error(exc):
                raise
            log.warning("eager video start failed (will retry on /codec): %s", exc)

    server._eager_stream_start = eager_video_only  # noqa: SLF001


async def _run_session(sess: Session) -> None:
    try:
        async with _open_tunnel(sess.udid, sess.transport) as rsd:
            services = (getattr(rsd, "peer_info", None) or {}).get("Services", {})
            if DISPLAY_SERVICE not in services:
                from pymobiledevice3.services.mobile_image_mounter import auto_mount

                log.info("%s: mounting developer image", sess.udid)
                try:
                    await auto_mount(rsd)
                except Exception as exc:  # noqa: BLE001
                    if "alreadymounted" not in f"{type(exc).__name__}{exc}".lower():
                        raise
                services = (getattr(rsd, "peer_info", None) or {}).get("Services", {})
                if DISPLAY_SERVICE not in services:
                    raise BridgeError("tunnel", TUNNEL_MSG)

            from pymobiledevice3.remote.core_device.screen_stream import ScreenStreamServer

            server = ScreenStreamServer(
                rsd,
                bind="127.0.0.1",
                http_port=sess.port,
                audio_default_on=False,
            )
            _patch_eager(server)
            serve_task = asyncio.create_task(server.serve())
            try:
                if not await _wait_http(sess.port, STREAM_READY_TIMEOUT):
                    raise BridgeError("tunnel", "iPhone 的投屏端口没有起来，请重插数据线后重试")
                sess.phase = "running"
                log.info("%s: streaming on 127.0.0.1:%d", sess.udid, sess.port)
                sess.ready.set()
                await serve_task
            finally:
                serve_task.cancel()
                try:
                    await serve_task
                except (asyncio.CancelledError, Exception):  # noqa: BLE001
                    pass
    except asyncio.CancelledError:
        sess.phase = "stopped"
        raise
    except BaseException as exc:  # noqa: BLE001 - 任何异常都要变成会话状态
        err = exc if isinstance(exc, BridgeError) else classify(exc)
        sess.phase = "error"
        sess.error = err.msg
        log.warning("%s: session failed [%s] %s", sess.udid, err.code, err.msg)
        log.debug("%s", traceback.format_exc())
    finally:
        sess.ready.set()
        if sess.phase != "error":
            sess.phase = "stopped"


async def start_session(udid: str, transport: str) -> dict[str, Any]:
    global _SEQ
    async with _SESSION_LOCK:
        for sess in SESSIONS.values():
            if sess.udid == udid and sess.phase in {"starting", "running"}:
                return sess.payload()
        # pymobiledevice3 的用户态隧道是**进程级**的（PyTCP 全局栈，一个进程只能开一条），
        # 所以这里同时只允许一台 iPhone。第二台要投屏时给一句人话，而不是让它神秘失败。
        active = [s for s in SESSIONS.values() if s.phase in {"starting", "running"}]
        if active:
            raise BridgeError(
                "busy",
                "同一时间只支持一台 iPhone 投屏（当前正在投另一台）。"
                "请先断开那一台——pymobiledevice3 的用户态隧道是进程级的。",
            )
        if transport == "auto":
            mux = await _mux_devices()
            on_usb = any(d.is_usb and d.serial.lower() == udid.lower() for d in mux)
            transport = "usb" if on_usb else "wifi"
        _SEQ += 1
        sess = Session(f"s{_SEQ}", udid, transport, _free_port())
        SESSIONS[sess.id] = sess
        sess.task = asyncio.create_task(_run_session(sess), name=f"ios-{udid}")

    try:
        await asyncio.wait_for(sess.ready.wait(), timeout=STREAM_READY_TIMEOUT + 15)
    except asyncio.TimeoutError:
        await stop_session(sess.id)
        raise BridgeError("tunnel", "连接 iPhone 超时，请重新插拔数据线后重试")
    if sess.phase == "error":
        message = sess.error or TUNNEL_MSG
        await stop_session(sess.id)
        raise BridgeError("tunnel", message)
    if sess.phase != "running":
        await stop_session(sess.id)
        raise BridgeError("tunnel", "iPhone 的投屏会话没有启动成功")
    return sess.payload()


async def stop_session(sid: str) -> bool:
    sess = SESSIONS.pop(sid, None)
    if sess is None:
        return False
    if sess.task is not None:
        sess.task.cancel()
        try:
            await sess.task
        except (asyncio.CancelledError, Exception):  # noqa: BLE001
            pass
    sess.phase = "stopped"
    return True


async def stop_all() -> None:
    for udid in list(LOGS):
        await log_stop(udid)
    for sid in list(SESSIONS):
        await stop_session(sid)


# ---------------------------------------------------------------- 设备日志（syslog）

# 一台设备同时只跑一个 syslog 订阅（Rust 侧按观看者计数）。行太多，攒批发出去：
# 每 200 行或每 250ms 发一次，且单批最多 200 行——多了只保留最新的。
# 这个进程里还跑着 ScreenStreamServer（触控/RTP），日志再快也不能把事件循环占住。
LOG_BATCH = 200
LOG_FLUSH = 0.25
# 认"当前应用"的采样间隔（每行都跑正则+查表太贵）
LOG_SCAN = 0.08

LOGS: dict[str, "LogSession"] = {}

# udid -> {可执行名: {"bundle": 包名, "name": 显示名}}
# 日志里的进程名是"可执行名"（Safari 是 MobileSafari、设置是 Preferences），要靠它反查包名。
APPS_CACHE: dict[str, dict[str, dict[str, str]]] = {}

# 一行 syslog 里的进程标记：`Preferences[1234]` 或 `lockdownd(libxpc.dylib)[10547]`
PROC_RE = re.compile(r"\b([A-Za-z][A-Za-z0-9._+-]*)(?:\([^)]*\))?\[(\d+)\]")
# SpringBoard / FrontBoard 的"前台应用"提示：措辞随版本变化（"frontmost application changed to
# com.x.y"、"foreground app: com.x.y"…），所以只要求关键字后面出现一个包名形状的 token。
BUNDLE_RE = re.compile(r"(?:frontmost|foreground)[^\n]*?\b([a-zA-Z][\w-]*(?:\.[\w-]+){2,})", re.I)
BUNDLE_ID_RE = re.compile(r"\b([a-zA-Z][\w-]*(?:\.[\w-]+){2,})\b")


def _app_index(bundle: str, info: dict[str, Any]) -> tuple[str, str, str]:
    """(可执行名, 包名, 显示名)"""
    name = str(info.get("CFBundleDisplayName") or info.get("CFBundleName") or "")
    exe = str(info.get("CFBundleExecutable") or "")
    if not exe:
        path = str(info.get("Path") or "")
        stem = path.rsplit("/", 1)[-1]
        if stem.lower().endswith(".app"):
            stem = stem[:-4]
        exe = stem or bundle.rsplit(".", 1)[-1]
    return exe, bundle, (name or exe)


async def _merge_apps(udid: str, kind: str) -> dict[str, dict[str, str]]:
    """把 `ApplicationType=kind`（User / System）的应用合并进缓存表。"""
    table = APPS_CACHE.setdefault(udid, {})
    from pymobiledevice3.lockdown import create_using_usbmux
    from pymobiledevice3.services.installation_proxy import InstallationProxyService

    lockdown = None
    try:
        lockdown = await asyncio.wait_for(create_using_usbmux(serial=udid, autopair=False), timeout=15)
        service = InstallationProxyService(lockdown)
        apps = await asyncio.wait_for(service.get_apps(application_type=kind), timeout=60)
        for bundle, info in (apps or {}).items():
            if not isinstance(info, dict):
                continue
            exe, bid, name = _app_index(str(bundle), info)
            if not exe:
                continue
            table[exe.lower()] = {
                "bundle": bid,
                "name": name,
                "exe": exe,
                "system": "1" if info.get("ApplicationType") == "System" else "",
            }
        log.info("app index for %s (%s): %d total", udid, kind, len(table))
    except Exception as exc:  # noqa: BLE001 - 拿不到就退化成"只看进程名"
        log.debug("_merge_apps(%s,%s) failed: %s", udid, kind, exc)
    finally:
        if lockdown is not None:
            try:
                await lockdown.close()
            except Exception:  # noqa: BLE001
                pass
    return table


async def load_apps(udid: str) -> dict[str, dict[str, str]]:
    """读一次已安装应用（用户 + 系统：Safari、设置都是系统应用），建"可执行名 → 包名/显示名"表。"""
    table = APPS_CACHE.get(udid)
    if table:
        return table
    await _merge_apps(udid, "User")
    await _merge_apps(udid, "System")
    return APPS_CACHE.get(udid, {})


def _apps_payload(udid: str) -> dict[str, Any]:
    table = APPS_CACHE.get(udid) or {}
    items = sorted(table.values(), key=lambda a: (a.get("system") == "1", a["name"].lower()))
    return {"ev": "apps", "udid": udid, "apps": items}


class LogSession:
    def __init__(self, udid: str) -> None:
        self.udid = udid
        self.task: Optional[asyncio.Task[None]] = None
        # 最近一个在打日志的应用进程（近似"当前前台应用"）
        self.current: Optional[dict[str, Any]] = None
        # 上次采样识别的时间（asyncio 循环时间）
        self.last_scan = 0.0


async def log_start(udid: str) -> dict[str, Any]:
    if not udid:
        raise BridgeError("not_found", "缺少 udid")
    sess = LOGS.get(udid)
    if sess is not None and sess.task is not None and not sess.task.done():
        return {"logging": True, "already": True}
    sess = LogSession(udid)
    LOGS[udid] = sess
    sess.task = asyncio.create_task(_run_log(sess), name=f"syslog-{udid}")
    # 应用名字表：拿到了就推给前端做下拉框
    asyncio.create_task(_emit_apps(udid), name=f"apps-{udid}")
    return {"logging": True}


async def _emit_apps(udid: str) -> None:
    """先推用户应用（1-2 秒就能用），再补系统应用（Safari / 设置在里面）。"""
    if not APPS_CACHE.get(udid):
        await _merge_apps(udid, "User")
        if APPS_CACHE.get(udid):
            emit(_apps_payload(udid))
        await _merge_apps(udid, "System")
    if APPS_CACHE.get(udid):
        emit(_apps_payload(udid))


def _note_app(sess: LogSession, line: str) -> None:
    """从一行日志里推断当前应用：优先 SpringBoard 的提示，其次"最近在打日志的应用进程"。

    只认**能落到具体应用**的行——系统服务（如 `com.apple.frontboard.systemappservices`）
    也会出现包名形状的 token，但它没有可执行名、没法过滤，忽略掉，免得把当前应用覆盖掉。
    """
    table = APPS_CACHE.get(sess.udid) or {}
    found: Optional[dict[str, Any]] = None

    m = BUNDLE_RE.search(line)
    if m is not None:
        bundle = m.group(1)
        for entry in table.values():
            if entry["bundle"] == bundle:
                found = {"bundle": bundle, "name": entry["name"], "exe": entry["exe"], "pid": None}
                break

    if found is None:
        pm = PROC_RE.search(line)
        if pm is not None:
            exe, pid = pm.group(1), int(pm.group(2))
            entry = table.get(exe.lower())
            if entry is not None:
                found = {"bundle": entry["bundle"], "name": entry["name"], "exe": entry["exe"], "pid": pid}

    if found is None or not found.get("exe"):
        return
    cur = sess.current
    same = cur is not None and cur.get("bundle") == found.get("bundle")
    if same and (cur.get("pid") or found.get("pid")) == (found.get("pid") or cur.get("pid")):
        return
    sess.current = found
    emit({"ev": "app", "udid": sess.udid, **found})


async def log_stop(udid: str) -> dict[str, Any]:
    sess = LOGS.pop(udid, None)
    if sess is not None and sess.task is not None:
        sess.task.cancel()
        try:
            await sess.task
        except (asyncio.CancelledError, Exception):  # noqa: BLE001
            pass
        return {"stopped": True}
    return {"stopped": False}


async def _run_log(sess: LogSession) -> None:
    from pymobiledevice3.lockdown import create_using_usbmux
    from pymobiledevice3.services.syslog import SyslogService

    lockdown = None
    buf: list[str] = []
    # 丢掉的条数（日志太快时只保留最新的，别把 asyncio 循环喂死——
    # 同一个进程里还跑着 ScreenStreamServer 的触控和 RTP，卡了就是"画面和点击都顿"）
    dropped = 0
    try:
        lockdown = await asyncio.wait_for(create_using_usbmux(serial=sess.udid, autopair=False), timeout=15)
        service = SyslogService(lockdown)
        loop = asyncio.get_running_loop()
        last = loop.time()
        async for line in service.watch():
            text = line if isinstance(line, str) else line.decode("utf-8", "replace")
            # 认应用不需要逐行做：80ms 采样一次就够，正则和查表才是这里最贵的开销
            now = loop.time()
            if now - sess.last_scan >= LOG_SCAN:
                sess.last_scan = now
                _note_app(sess, text)
            buf.append(text)
            if len(buf) > LOG_BATCH:
                # 保留最新的一批
                dropped += len(buf) - LOG_BATCH
                del buf[: len(buf) - LOG_BATCH]
            if len(buf) >= LOG_BATCH or now - last >= LOG_FLUSH:
                emit({"ev": "syslog", "udid": sess.udid, "lines": buf, "d": dropped})
                buf = []
                dropped = 0
                last = now
        if buf:
            emit({"ev": "syslog", "udid": sess.udid, "lines": buf})
        emit({"ev": "syslog", "udid": sess.udid, "end": True, "msg": "iPhone 的日志流已结束"})
    except asyncio.CancelledError:
        raise
    except Exception as exc:  # noqa: BLE001
        log.debug("syslog %s: %s", sess.udid, traceback.format_exc())
        err = classify(exc)
        emit({"ev": "syslog", "udid": sess.udid, "end": True, "msg": err.msg})
    finally:
        LOGS.pop(sess.udid, None)
        if lockdown is not None:
            try:
                await lockdown.close()
            except Exception:  # noqa: BLE001
                pass


# ---------------------------------------------------------------- Wi-Fi 配对

async def pair_wifi(udid: str) -> dict[str, Any]:
    from pymobiledevice3.exceptions import RemotePairingCompletedError
    from pymobiledevice3.lockdown import create_using_usbmux
    from pymobiledevice3.remote.tunnel_service import RemotePairingLockdownService

    lockdown = None
    try:
        lockdown = await asyncio.wait_for(create_using_usbmux(serial=udid), timeout=15)
        service = await RemotePairingLockdownService.create(lockdown)
        try:
            await service.connect(autopair=True)
        except RemotePairingCompletedError:
            pass
        finally:
            try:
                await service.close()
            except Exception:
                pass
    except Exception as exc:  # noqa: BLE001
        err = classify(exc)
        raise BridgeError(err.code, f"Wi-Fi 配对需要先用数据线连接：{err.msg}") from exc
    finally:
        if lockdown is not None:
            try:
                await lockdown.close()
            except Exception:
                pass
    return {"paired": udid in _wifi_paired_udids()}


# ---------------------------------------------------------------- 截图


async def screenshot(sid: str) -> dict[str, Any]:
    sess = SESSIONS.get(sid)
    if sess is None:
        raise BridgeError("not_found", "没有这个会话")
    import base64

    from pymobiledevice3.lockdown import create_using_usbmux
    from pymobiledevice3.services.screenshot import ScreenshotService

    lockdown = None
    try:
        lockdown = await asyncio.wait_for(create_using_usbmux(serial=sess.udid, autopair=False), timeout=10)
        service = ScreenshotService(lockdown)
        try:
            png = await asyncio.wait_for(service.take_screenshot(), timeout=20)
        finally:
            try:
                await service.close()
            except Exception:
                pass
        if not isinstance(png, (bytes, bytearray)) or not bytes(png).startswith(b"\x89PNG"):
            raise BridgeError("no_screenshot", "iPhone 没有返回有效的截图数据")
        return {"png": base64.b64encode(bytes(png)).decode("ascii")}
    except BridgeError:
        raise
    except Exception as exc:  # noqa: BLE001
        log.debug("screenshot failed: %s", traceback.format_exc())
        raise BridgeError("no_screenshot", f"这台 iPhone 现在无法截图：{exc}") from exc
    finally:
        if lockdown is not None:
            try:
                await lockdown.close()
            except Exception:
                pass


# ---------------------------------------------------------------- 分发


async def dispatch(method: str, msg: dict[str, Any]) -> dict[str, Any]:
    if method == "devices":
        return await devices_payload()
    if method == "start":
        udid = str(msg.get("udid") or "").strip()
        if not udid:
            raise BridgeError("not_found", "缺少 udid")
        transport = str(msg.get("transport") or "auto")
        if transport not in {"auto", "usb", "wifi"}:
            transport = "auto"
        return await start_session(udid, transport)
    if method == "stop":
        return {"stopped": await stop_session(str(msg.get("session") or ""))}
    if method == "status":
        mux_ok = True
        try:
            await _mux_devices()
        except Exception:
            mux_ok = False
        return {"usbmuxd": mux_ok, "sessions": [s.payload() for s in SESSIONS.values()]}
    if method == "pair_wifi":
        return await pair_wifi(str(msg.get("udid") or "").strip())
    if method == "screenshot":
        return await screenshot(str(msg.get("session") or ""))
    if method == "log_start":
        return await log_start(str(msg.get("udid") or "").strip())
    if method == "log_stop":
        return await log_stop(str(msg.get("udid") or "").strip())
    if method == "fg_app":
        udid = str(msg.get("udid") or "").strip()
        sess = LOGS.get(udid)
        return {"app": (sess.current if sess is not None else None)}
    if method == "shutdown":
        return {"bye": True}
    raise BridgeError("internal", f"未知方法：{method}")


async def handle(msg: dict[str, Any]) -> None:
    mid = msg.get("id")
    method = str(msg.get("m") or "")
    try:
        result = await dispatch(method, msg)
        emit({"id": mid, "ok": True, "r": result})
        if method == "shutdown":
            await stop_all()
            os._exit(0)
    except BridgeError as exc:
        emit({"id": mid, "ok": False, "e": exc.msg, "code": exc.code})
    except Exception as exc:  # noqa: BLE001
        log.debug("%s", traceback.format_exc())
        err = classify(exc)
        emit({"id": mid, "ok": False, "e": err.msg, "code": err.code})


async def serve() -> None:
    loop = asyncio.get_running_loop()
    queue: asyncio.Queue[Optional[str]] = asyncio.Queue()

    def read_stdin() -> None:
        try:
            for line in sys.stdin:
                loop.call_soon_threadsafe(queue.put_nowait, line)
        except Exception:  # noqa: BLE001
            pass
        loop.call_soon_threadsafe(queue.put_nowait, None)

    threading.Thread(target=read_stdin, name="stdin", daemon=True).start()

    tasks: set[asyncio.Task[None]] = set()
    while True:
        line = await queue.get()
        if line is None:
            break
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            log.warning("bad request line: %r", line[:200])
            continue
        if not isinstance(msg, dict):
            continue
        # shutdown 必须最后执行：它会把进程直接结束掉，不能和别的请求并发
        if msg.get("m") == "shutdown":
            for task in list(tasks):
                try:
                    await task
                except Exception:  # noqa: BLE001
                    pass
            await handle(msg)
            return
        task = asyncio.create_task(handle(msg))
        tasks.add(task)
        task.add_done_callback(tasks.discard)

    for task in list(tasks):
        task.cancel()
    await stop_all()


def _parse_version(text: str) -> tuple[int, ...]:
    parts: list[int] = []
    for piece in str(text).split(".")[:3]:
        digits = "".join(ch for ch in piece if ch.isdigit())
        parts.append(int(digits) if digits else 0)
    return tuple(parts) or (0,)


def probe() -> tuple[Optional[str], Optional[str]]:
    """导入 pymobiledevice3 并返回版本号；失败或版本太旧时返回原因。"""
    try:
        import pymobiledevice3  # noqa: F401

        version = getattr(pymobiledevice3, "__version__", None)
        if not version:
            try:
                from importlib.metadata import version as pkg_version

                version = pkg_version("pymobiledevice3")
            except Exception:
                version = "unknown"
        version = str(version)
        if _parse_version(version) < MIN_PMD_VERSION:
            need = ".".join(str(n) for n in MIN_PMD_VERSION)
            return None, f"pymobiledevice3 {version} 太旧，需要 {need} 及以上（iOS 17.4+ 的投屏服务在旧版里没有）"
        return version, None
    except Exception as exc:  # noqa: BLE001
        return None, f"{type(exc).__name__}: {exc}"


def main() -> None:
    if sys.platform == "win32":
        try:
            asyncio.set_event_loop_policy(asyncio.WindowsSelectorEventLoopPolicy())
        except Exception:
            pass
    install_shims()
    version, error = probe()
    ready: dict[str, Any] = {
        "ev": "ready",
        "proto": PROTO,
        "python": platform.python_version(),
        "pymobiledevice3": version,
    }
    if error:
        ready["error"] = error
        log.warning("pymobiledevice3 unavailable: %s", error)
    emit(ready)
    log.info("data dir: %s", DATA_DIR)
    try:
        asyncio.run(serve())
    except KeyboardInterrupt:
        pass
    except Exception:  # noqa: BLE001
        log.error("%s", traceback.format_exc())
        raise


if __name__ == "__main__":
    main()
