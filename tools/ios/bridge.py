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
import subprocess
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
    # 刚关闭投屏或 lockdown 临时忙/超时时，若之前已成功读到过该设备信息，
    # 说明设备早已信任本机，沿用旧缓存，避免误报「需要信任」。
    if hit is not None and hit[1]:
        return hit[1], hit[2]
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
        self.proc: Optional[subprocess.Popen[str]] = None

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


def _patch_hid_reconnect(server: Any) -> None:
    """pymobiledevice3 的 `_hid_worker` 在 HID RemoteXPC 连接断开（空闲超时 / 锁屏等）后
    只打印异常、不清理已失效的 `_uhs` / `_indigo` 句柄，导致后续所有 `/touch` `/key` `/button`
    都复用死连接而永久无响应。这里在分发失败时自动重置 HID 句柄并重试一次。
    """
    import contextlib

    async def _reset_hid_handles() -> None:
        async with server._hid_lock:  # noqa: SLF001
            if server._uhs is not None:  # noqa: SLF001
                with contextlib.suppress(Exception):
                    await asyncio.wait_for(server._uhs.close(), timeout=2.0)  # noqa: SLF001
                server._uhs = None  # noqa: SLF001
            server._touch_service_id = None  # noqa: SLF001
            if server._indigo is not None:  # noqa: SLF001
                with contextlib.suppress(Exception):
                    await asyncio.wait_for(server._indigo.close(), timeout=2.0)  # noqa: SLF001
                server._indigo = None  # noqa: SLF001
            server._kb_service_id = None  # noqa: SLF001

    async def hid_worker_with_reconnect() -> None:
        log.info("hid worker started (auto-reconnect enabled)")
        try:
            while True:
                path, body = await server._hid_queue.get()  # noqa: SLF001
                if path == "/touch":
                    handler = server._handle_touch  # noqa: SLF001
                elif path == "/button":
                    handler = server._handle_button  # noqa: SLF001
                else:
                    handler = server._handle_key  # noqa: SLF001
                try:
                    if server._uhs is None or server._indigo is None:  # noqa: SLF001
                        await asyncio.wait_for(server._ensure_hid(), timeout=10.0)  # noqa: SLF001
                    code, msg = await asyncio.wait_for(handler(body), timeout=5.0)
                    if code != 200:
                        log.warning("queued %s -> %d %s", path, code, msg.decode("utf-8", "replace"))
                except asyncio.CancelledError:
                    raise
                except Exception as exc:  # noqa: BLE001
                    log.warning("HID dispatch failed (%s), reconnecting HID: %s", path, exc)
                    await _reset_hid_handles()
                    try:
                        await asyncio.wait_for(server._ensure_hid(), timeout=10.0)  # noqa: SLF001
                        code, msg = await asyncio.wait_for(handler(body), timeout=5.0)
                        if code != 200:
                            log.warning("queued %s retry -> %d %s", path, code, msg.decode("utf-8", "replace"))
                    except asyncio.CancelledError:
                        raise
                    except Exception as retry_exc:  # noqa: BLE001
                        log.warning("HID retry failed (%s): %s", path, retry_exc)
                        await _reset_hid_handles()
        except asyncio.CancelledError:
            log.info("hid worker cancelled")
            raise
        except Exception:  # noqa: BLE001
            log.exception("hid worker crashed")
            raise

    server._hid_worker = hid_worker_with_reconnect  # noqa: SLF001


def _fetch_codec_json(inner_port: int) -> dict[str, Any]:
    """从内部 ScreenStreamServer 的 /codec 取完整 JSON（含 description 和 display.rotation）。"""
    conn = http.client.HTTPConnection("127.0.0.1", inner_port, timeout=10)
    try:
        conn.request("GET", "/codec")
        resp = conn.getresponse()
        body = resp.read()
        if resp.status != 200:
            return {}
        data = json.loads(body.decode("utf-8", errors="replace"))
        return data if isinstance(data, dict) else {}
    except Exception:  # noqa: BLE001
        return {}
    finally:
        conn.close()


def _fetch_hvcc(inner_port: int) -> bytes:
    """从内部 ScreenStreamServer 的 /codec 取原始 hvcC extradata。"""
    import base64

    data = _fetch_codec_json(inner_port)
    desc = data.get("description") or ""
    return base64.b64decode(desc) if desc else b""


async def _query_foreground_rsd(rsd: Any) -> dict[str, Any]:
    """通过已建立的 RSD 隧道用 DVT DeviceInfo + Sysmontap 主动查询当前处于前台的应用进程。"""
    from pymobiledevice3.services.dvt.instruments.device_info import DeviceInfo
    from pymobiledevice3.services.dvt.instruments.dvt_provider import DvtProvider
    from pymobiledevice3.services.dvt.instruments.sysmontap import Sysmontap

    async def _run() -> dict[str, Any]:
        async with DvtProvider(rsd) as dvt:
            app_by_pid: dict[int, dict[str, Any]] = {}
            async with DeviceInfo(dvt) as di:
                procs = await di.proclist()
                for p in procs or []:
                    if not p.get("isApplication"):
                        continue
                    name = str(p.get("name") or "")
                    pid = p.get("pid")
                    if not name or name.lower() == "springboard" or pid is None:
                        continue
                    app_by_pid[int(pid)] = p
            if not app_by_pid:
                return {}
            # 先尝试 Sysmontap 拿精确的 foregroundRunning / 活跃进程
            try:
                async with await Sysmontap.create(dvt) as sysmon:
                    seen = 0
                    async for s_procs in sysmon.iter_processes():
                        seen += 1
                        for sp in s_procs:
                            spid = sp.get("pid")
                            if spid is None or int(spid) not in app_by_pid:
                                continue
                            if sp.get("foregroundRunning") or sp.get("isForeground"):
                                ap = app_by_pid[int(spid)]
                                return {"exe": str(ap.get("name") or ""), "pid": int(spid)}
                        if seen >= 2:
                            break
            except Exception as exc:  # noqa: BLE001
                log.debug("sysmontap foreground check failed: %s", exc)
            # 兜底：取 isApplication 列表中最近启动的应用（通常就是当前打开的前台应用）
            best = max(
                app_by_pid.values(),
                key=lambda x: str(x.get("startDate") or ""),
            )
            return {"exe": str(best.get("name") or ""), "pid": int(best["pid"])}

    try:
        return await asyncio.wait_for(_run(), timeout=8.0)
    except Exception as exc:  # noqa: BLE001
        log.warning("query foreground via DVT failed: %s", exc)
        return {}


async def _query_perf_rsd(rsd: Any) -> dict[str, Any]:
    """通过已建立的 RSD 隧道用 DVT Sysmontap 采样 1 帧性能数据（前台应用 CPU、内存及整机 CPU）。"""
    from pymobiledevice3.services.dvt.instruments.device_info import DeviceInfo
    from pymobiledevice3.services.dvt.instruments.dvt_provider import DvtProvider
    from pymobiledevice3.services.dvt.instruments.sysmontap import Sysmontap

    async def _run() -> dict[str, Any]:
        async with DvtProvider(rsd) as dvt:
            app_by_pid: dict[int, dict[str, Any]] = {}
            async with DeviceInfo(dvt) as di:
                for p in (await di.proclist()) or []:
                    if p.get("isApplication") and p.get("pid") is not None:
                        name = str(p.get("name") or "")
                        if name and name.lower() != "springboard":
                            app_by_pid[int(p["pid"])] = p
            async with await Sysmontap.create(dvt) as sysmon:
                seen = 0
                async for s_procs in sysmon.iter_processes():
                    seen += 1
                    # Sysmontap 第 1 帧没有上一帧差值，cpuUsage 恒为 0；等第 2 帧才有真实 CPU 占用
                    if seen < 2:
                        continue
                    total_cpu = 0.0
                    fg_proc = None
                    best_app = None
                    best_cpu = -1.0
                    for sp in s_procs:
                        cpu = float(sp.get("cpuUsage") or 0.0)
                        total_cpu += cpu
                        spid = sp.get("pid")
                        if spid is None or int(spid) not in app_by_pid:
                            continue
                        if sp.get("foregroundRunning") or sp.get("isForeground"):
                            fg_proc = sp
                        if cpu > best_cpu:
                            best_cpu = cpu
                            best_app = sp
                    target = fg_proc or best_app
                    if target is not None:
                        tpid = int(target["pid"])
                        mem_bytes = float(target.get("physFootprint") or target.get("memResidentSize") or 0.0)
                        return {
                            "app": str(app_by_pid[tpid].get("name") or target.get("name") or ""),
                            "pid": tpid,
                            "cpu": round(float(target.get("cpuUsage") or 0.0), 1),
                            "mem_mb": round(mem_bytes / (1024.0 * 1024.0), 1),
                            "sys_cpu": round(total_cpu, 1),
                        }
                    return {"app": "", "pid": 0, "cpu": 0.0, "mem_mb": 0.0, "sys_cpu": round(total_cpu, 1)}
        return {}

    try:
        return await asyncio.wait_for(_run(), timeout=8.0)
    except Exception as exc:  # noqa: BLE001
        log.warning("query perf via DVT failed: %s", exc)
        return {}


class _H264TranscodeProxy:
    """本地透明代理：把 ScreenStreamServer 的 HEVC 流实时转码为 H.264 Annex-B，
    让 Windows WebView2 无需安装 HEVC 扩展即可在应用内直接流畅解码显示；
    同时暴露 `/foreground` 复用已建立的 RSD 隧道查询当前前台应用；
    其他接口（/touch、/key、/reset_video 等）原样透传。
    """

    def __init__(self, inner_port: int, outer_port: int, rsd: Any = None) -> None:
        self.inner_port = inner_port
        self.outer_port = outer_port
        self.rsd = rsd
        self._server: Optional[asyncio.AbstractServer] = None

    async def start(self) -> None:
        self._server = await asyncio.start_server(self._handle_client, "127.0.0.1", self.outer_port)

    async def close(self) -> None:
        if self._server is not None:
            self._server.close()
            try:
                await self._server.wait_closed()
            except Exception:  # noqa: BLE001
                pass
            self._server = None

    async def _handle_client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            head = await reader.readuntil(b"\r\n\r\n")
        except Exception:  # noqa: BLE001
            writer.close()
            return
        first_line = head.split(b"\r\n", 1)[0].decode("latin1", errors="replace")
        parts = first_line.split(" ")
        method = parts[0] if len(parts) >= 1 else "GET"
        path = parts[1].split("?", 1)[0] if len(parts) >= 2 else "/"

        if method == "GET" and path == "/codec":
            # 先确认内部流已就绪（触发 eager start），再返回 H.264 Annex-B codec（保留 display.rotation）
            inner_cfg = await asyncio.to_thread(_fetch_codec_json, self.inner_port)
            out_cfg: dict[str, Any] = {"codec": "avc1.42001f", "description": ""}
            if isinstance(inner_cfg.get("display"), dict):
                out_cfg["display"] = inner_cfg["display"]
            payload = json.dumps(out_cfg).encode("utf-8")
            resp = (
                b"HTTP/1.1 200 OK\r\n"
                b"Content-Type: application/json\r\n"
                + f"Content-Length: {len(payload)}\r\n".encode("ascii")
                + b"Connection: close\r\n\r\n"
                + payload
            )
            writer.write(resp)
            await writer.drain()
            writer.close()
            return

        if method == "GET" and path == "/foreground":
            info = await _query_foreground_rsd(self.rsd) if self.rsd is not None else {}
            payload = json.dumps(info).encode("utf-8")
            resp = (
                b"HTTP/1.1 200 OK\r\n"
                b"Content-Type: application/json\r\n"
                + f"Content-Length: {len(payload)}\r\n".encode("ascii")
                + b"Connection: close\r\n\r\n"
                + payload
            )
            writer.write(resp)
            await writer.drain()
            writer.close()
            return

        if method == "GET" and path == "/perf":
            info = await _query_perf_rsd(self.rsd) if self.rsd is not None else {}
            payload = json.dumps(info).encode("utf-8")
            resp = (
                b"HTTP/1.1 200 OK\r\n"
                b"Content-Type: application/json\r\n"
                + f"Content-Length: {len(payload)}\r\n".encode("ascii")
                + b"Connection: close\r\n\r\n"
                + payload
            )
            writer.write(resp)
            await writer.drain()
            writer.close()
            return

        if method == "GET" and path == "/console":
            from urllib.parse import parse_qs, urlsplit

            qs = parse_qs(urlsplit(parts[1]).query)
            bundle = (qs.get("bundle") or [""])[0].strip()
            exe = (qs.get("exe") or [""])[0].strip() or bundle.rsplit(".", 1)[-1]
            await self._proxy_console(writer, bundle, exe)
            return

        if method == "GET" and path == "/stream.bin":
            await self._proxy_stream(writer)
            return

        # 其他所有路径（/touch、/key、/reset_video 等）：替换 Host 端口后原样 TCP 透传
        try:
            up_r, up_w = await asyncio.open_connection("127.0.0.1", self.inner_port)
        except Exception:  # noqa: BLE001
            writer.close()
            return
        patched_head = re.sub(
            rb"(?im)^(Host:\s*127\.0\.0\.1:)\d+",
            rf"\g<1>{self.inner_port}".encode("ascii"),
            head,
        )
        patched_head = re.sub(
            rb"(?im)^(Origin:\s*https?://127\.0\.0\.1:)\d+",
            rf"\g<1>{self.inner_port}".encode("ascii"),
            patched_head,
        )
        up_w.write(patched_head)
        await up_w.drain()

        async def _pipe(src: asyncio.StreamReader, dst: asyncio.StreamWriter) -> None:
            try:
                while True:
                    chunk = await src.read(65536)
                    if not chunk:
                        break
                    dst.write(chunk)
                    await dst.drain()
            except Exception:  # noqa: BLE001
                pass
            finally:
                try:
                    dst.close()
                except Exception:  # noqa: BLE001
                    pass

        await asyncio.gather(_pipe(reader, up_w), _pipe(up_r, writer), return_exceptions=True)

    async def _proxy_console(self, writer: asyncio.StreamWriter, bundle: str, exe: str) -> None:
        """通过 DVT ProcessControl 启动应用并实时流式输出 stdout/stderr（Unity C# / Lua / printf）。"""
        if not bundle or self.rsd is None:
            writer.write(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            await writer.drain()
            writer.close()
            return
        from pymobiledevice3.services.dvt.instruments.dvt_provider import DvtProvider
        from pymobiledevice3.services.dvt.instruments.process_control import ProcessControl

        writer.write(
            b"HTTP/1.1 200 OK\r\n"
            b"Content-Type: text/plain; charset=utf-8\r\n"
            b"Cache-Control: no-cache\r\n"
            b"Connection: close\r\n\r\n"
        )
        await writer.drain()
        try:
            async with DvtProvider(self.rsd) as dvt:
                async with ProcessControl(dvt) as pc:
                    pid = await pc.launch(bundle, kill_existing=True, start_suspended=False)
                    ts = time.strftime("%b %e %H:%M:%S")
                    writer.write(f"{ts} iPhone {exe}[{pid}] <Console>: [DroidBridge] 已通过调试通道启动 {bundle} (PID {pid})，正在捕获 stdout/stderr…\n".encode("utf-8"))
                    await writer.drain()
                    async for ev in pc:
                        msg = str(ev.message or "")
                        if not msg:
                            continue
                        ts = time.strftime("%b %e %H:%M:%S")
                        for ln in msg.splitlines():
                            if ln:
                                writer.write(f"{ts} iPhone {exe}[{ev.pid}] <Console>: {ln}\n".encode("utf-8", errors="replace"))
                        await writer.drain()
        except (ConnectionResetError, BrokenPipeError, asyncio.CancelledError):
            pass
        except Exception as exc:  # noqa: BLE001
            ts = time.strftime("%b %e %H:%M:%S")
            try:
                writer.write(f"{ts} iPhone {exe}[0] <Console>: [DroidBridge] 启动捕获失败：{exc}\n".encode("utf-8", errors="replace"))
                await writer.drain()
            except Exception:  # noqa: BLE001
                pass
        finally:
            try:
                writer.close()
            except Exception:  # noqa: BLE001
                pass

    async def _proxy_stream(self, writer: asyncio.StreamWriter) -> None:
        import av

        hvcc = await asyncio.to_thread(_fetch_hvcc, self.inner_port)
        try:
            up_r, up_w = await asyncio.open_connection("127.0.0.1", self.inner_port)
        except Exception:  # noqa: BLE001
            writer.close()
            return

        up_w.write(
            f"GET /stream.bin HTTP/1.1\r\nHost: 127.0.0.1:{self.inner_port}\r\nAccept: */*\r\nConnection: close\r\n\r\n".encode("ascii")
        )
        await up_w.drain()
        try:
            up_head = await up_r.readuntil(b"\r\n\r\n")
        except Exception:  # noqa: BLE001
            up_w.close()
            writer.close()
            return
        if b"200" not in up_head.split(b"\r\n", 1)[0]:
            writer.write(up_head)
            await writer.drain()
            up_w.close()
            writer.close()
            return

        is_chunked = b"transfer-encoding: chunked" in up_head.lower()
        buf = bytearray()

        async def _read_exact(n: int) -> bytes:
            while len(buf) < n:
                if is_chunked:
                    line = await up_r.readuntil(b"\r\n")
                    csize = int(line.split(b";", 1)[0].strip(), 16)
                    if csize == 0:
                        raise asyncio.IncompleteReadError(bytes(buf), n)
                    data = await up_r.readexactly(csize)
                    await up_r.readexactly(2)  # \r\n
                    buf.extend(data)
                else:
                    data = await up_r.read(max(65536, n - len(buf)))
                    if not data:
                        raise asyncio.IncompleteReadError(bytes(buf), n)
                    buf.extend(data)
            out = bytes(buf[:n])
            del buf[:n]
            return out

        writer.write(
            b"HTTP/1.1 200 OK\r\n"
            b"Content-Type: application/octet-stream\r\n"
            b"Transfer-Encoding: chunked\r\n"
            b"Cache-Control: no-cache\r\n"
            b"Connection: close\r\n\r\n"
        )
        await writer.drain()

        dec = av.CodecContext.create("hevc", "r")
        if hvcc:
            dec.extradata = hvcc
        dec.open()

        enc: Any = None
        enc_size = (0, 0)

        def _transcode(au_data: bytes) -> list[tuple[bool, bytes]]:
            nonlocal enc, enc_size
            out: list[tuple[bool, bytes]] = []
            try:
                frames = dec.decode(av.Packet(au_data))
            except Exception:  # noqa: BLE001
                return out
            for frame in frames:
                w, h = frame.width, frame.height
                if w <= 0 or h <= 0:
                    continue
                # libx264 要求宽高为偶数
                w2, h2 = w & ~1, h & ~1
                if enc is None or enc_size != (w2, h2):
                    enc = av.CodecContext.create("libx264", "w")
                    enc.width = w2
                    enc.height = h2
                    enc.pix_fmt = "yuv420p"
                    enc.options = {
                        "preset": "ultrafast",
                        "tune": "zerolatency",
                        "profile": "baseline",
                        "g": "60",
                        "crf": "23",
                    }
                    enc.open()
                    enc_size = (w2, h2)
                if frame.format.name != "yuv420p" or frame.width != w2 or frame.height != h2:
                    frame = frame.reformat(width=w2, height=h2, format="yuv420p")
                frame.pts = None
                for pkt in enc.encode(frame):
                    out.append((bool(pkt.is_keyframe), bytes(pkt)))
            return out

        try:
            while True:
                hdr = await _read_exact(4)
                size = int.from_bytes(hdr, "big")
                if size <= 0 or size > 32 * 1024 * 1024:
                    break
                body = await _read_exact(size)
                ftype = body[0]
                if ftype == 3:
                    # 新的 decoder config（hvcC），更新解码器 extradata
                    new_hvcc = body[1:]
                    if new_hvcc and new_hvcc != hvcc:
                        hvcc = new_hvcc
                        dec = av.CodecContext.create("hevc", "r")
                        dec.extradata = hvcc
                        dec.open()
                    continue
                if ftype == 4:
                    # 屏幕旋转事件（{"rotation": degrees}），原样透传给 Rust 侧
                    frame_msg = len(body).to_bytes(4, "big") + body
                    writer.write(f"{len(frame_msg):x}\r\n".encode("ascii") + frame_msg + b"\r\n")
                    await writer.drain()
                    continue
                if ftype not in (0, 1, 2):
                    continue
                pkts = await asyncio.to_thread(_transcode, body[1:])
                for is_key, data in pkts:
                    tb = b"\x00" if is_key else b"\x01"
                    frame_msg = (len(data) + 1).to_bytes(4, "big") + tb + data
                    writer.write(f"{len(frame_msg):x}\r\n".encode("ascii") + frame_msg + b"\r\n")
                if pkts:
                    await writer.drain()
        except (asyncio.IncompleteReadError, ConnectionResetError, BrokenPipeError, asyncio.CancelledError):
            pass
        except Exception as exc:  # noqa: BLE001
            log.debug("h264 transcode proxy ended: %s", exc)
        finally:
            try:
                up_w.close()
            except Exception:  # noqa: BLE001
                pass
            try:
                writer.close()
            except Exception:  # noqa: BLE001
                pass


def _has_pyav() -> bool:
    try:
        import av  # noqa: F401
        return True
    except Exception:  # noqa: BLE001
        return False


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

            use_h264 = _has_pyav()
            inner_port = _free_port() if use_h264 else sess.port
            proxy = _H264TranscodeProxy(inner_port, sess.port, rsd=rsd) if use_h264 else None
            if proxy is not None:
                await proxy.start()

            server = ScreenStreamServer(
                rsd,
                bind="127.0.0.1",
                http_port=inner_port,
                audio_default_on=False,
            )
            _patch_eager(server)
            _patch_hid_reconnect(server)
            serve_task = asyncio.create_task(server.serve())
            try:
                if not await _wait_http(inner_port, STREAM_READY_TIMEOUT):
                    raise BridgeError("tunnel", "iPhone 的投屏端口没有起来，请重插数据线后重试")
                sess.phase = "running"
                log.info("%s: streaming on 127.0.0.1:%d (h264=%s)", sess.udid, sess.port, use_h264)
                sess.ready.set()
                await serve_task
            finally:
                serve_task.cancel()
                try:
                    await serve_task
                except (asyncio.CancelledError, Exception):  # noqa: BLE001
                    pass
                if proxy is not None:
                    await proxy.close()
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


def _kill_proc(proc: Optional[subprocess.Popen[str]]) -> None:
    if proc is None:
        return
    try:
        if proc.stdin is not None:
            proc.stdin.close()
    except Exception:  # noqa: BLE001
        pass
    if proc.poll() is not None:
        return
    try:
        proc.terminate()
        proc.wait(timeout=2)
    except Exception:  # noqa: BLE001
        try:
            proc.kill()
        except Exception:  # noqa: BLE001
            pass


async def _run_session_worker(sess: Session) -> None:
    """在独立子进程里运行单台 iPhone 的用户态隧道 + 投屏服务，突破 PyTCP 进程级单例限制。"""
    loop = asyncio.get_running_loop()
    cmd = [sys.executable, "-u", os.path.abspath(__file__), "--session-worker", sess.udid, sess.transport, str(sess.port)]
    kwargs: dict[str, Any] = {
        "stdin": subprocess.PIPE,
        "stdout": subprocess.PIPE,
        "stderr": subprocess.PIPE,
        "text": True,
        "encoding": "utf-8",
        "errors": "replace",
    }
    if sys.platform == "win32":
        kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0x08000000)

    proc = subprocess.Popen(cmd, **kwargs)
    sess.proc = proc

    def _pipe_stderr() -> None:
        assert proc.stderr is not None
        for line in proc.stderr:
            line = line.rstrip()
            if line:
                log.info("[%s] %s", sess.udid[-8:], line)

    threading.Thread(target=_pipe_stderr, name=f"ios-err-{sess.id}", daemon=True).start()

    def _read_stdout() -> Optional[dict[str, Any]]:
        assert proc.stdout is not None
        last_err: Optional[dict[str, Any]] = None
        for raw in proc.stdout:
            raw = raw.strip()
            if not raw:
                continue
            try:
                ev = json.loads(raw)
            except json.JSONDecodeError:
                continue
            if not isinstance(ev, dict):
                continue
            state = ev.get("state")
            if state == "running":
                def _mark_running() -> None:
                    sess.phase = "running"
                    sess.ready.set()

                loop.call_soon_threadsafe(_mark_running)
            elif state == "error":
                last_err = ev
                msg = str(ev.get("msg") or TUNNEL_MSG)

                def _mark_err(m: str = msg) -> None:
                    sess.phase = "error"
                    sess.error = m
                    sess.ready.set()

                loop.call_soon_threadsafe(_mark_err)
        proc.wait()
        return last_err

    try:
        last_err = await asyncio.to_thread(_read_stdout)
        if sess.phase == "starting":
            sess.phase = "error"
            sess.error = str((last_err or {}).get("msg") or "iPhone 的投屏子进程已退出")
    except asyncio.CancelledError:
        await asyncio.to_thread(_kill_proc, proc)
        sess.phase = "stopped"
        raise
    finally:
        sess.proc = None
        sess.ready.set()
        if sess.phase != "error":
            sess.phase = "stopped"


async def start_session(udid: str, transport: str) -> dict[str, Any]:
    global _SEQ
    async with _SESSION_LOCK:
        for sess in SESSIONS.values():
            if sess.udid == udid and sess.phase in {"starting", "running"}:
                return sess.payload()
        if transport == "auto":
            mux = await _mux_devices()
            on_usb = any(d.is_usb and d.serial.lower() == udid.lower() for d in mux)
            transport = "usb" if on_usb else "wifi"
        _SEQ += 1
        sess = Session(f"s{_SEQ}", udid, transport, _free_port())
        SESSIONS[sess.id] = sess
        sess.task = asyncio.create_task(_run_session_worker(sess), name=f"ios-{udid}")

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
    if sess.proc is not None:
        await asyncio.to_thread(_kill_proc, sess.proc)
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
# SpringBoard / FrontBoard / runningboardd 的前台切换提示（兼容 iOS 16/17/18）：
# 1) "frontmost application changed to com.x.y" / "foreground app: com.x.y"
# 2) "sceneID:com.x.y-default" / "application<com.x.y>"（伴随 foreground/active/focused/frontmost）
BUNDLE_RE = re.compile(
    r"(?:(?:frontmost|foreground)[^\n]*?\b|sceneID:|application<)([a-zA-Z][\w-]*(?:\.[\w-]+){2,})",
    re.I,
)
FG_HINT_RE = re.compile(r"\b(?:frontmost|foreground|focused|activating|became\s+active|sceneID:)\b", re.I)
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


def _fetch_foreground_http(port: int) -> dict[str, Any]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=8)
    try:
        conn.request("GET", "/foreground")
        resp = conn.getresponse()
        body = resp.read()
        if resp.status == 200:
            data = json.loads(body.decode("utf-8", errors="replace"))
            return data if isinstance(data, dict) else {}
    except Exception:  # noqa: BLE001
        pass
    finally:
        conn.close()
    return {}


async def _probe_initial_foreground(udid: str) -> None:
    """打开日志面板时主动查一次当前前台应用，无需手动切换应用。"""
    sess = LOGS.get(udid)
    if sess is None or sess.current is not None:
        return
    port = None
    for s in SESSIONS.values():
        if s.udid == udid and s.phase == "running":
            port = s.port
            break
    if port is None:
        return
    info = await asyncio.to_thread(_fetch_foreground_http, port)
    exe = str(info.get("exe") or "")
    if not exe:
        return
    sess = LOGS.get(udid)
    if sess is None or sess.current is not None:
        return
    table = APPS_CACHE.get(udid) or {}
    entry = table.get(exe.lower())
    found = (
        {"bundle": entry["bundle"], "name": entry["name"], "exe": entry["exe"], "pid": info.get("pid")}
        if entry is not None
        else {"bundle": "", "name": exe, "exe": exe, "pid": info.get("pid")}
    )
    sess.current = found
    emit({"ev": "app", "udid": udid, **found})


async def _emit_apps(udid: str) -> None:
    """先推用户应用（1-2 秒就能用），再补系统应用（Safari / 设置在里面），并主动探测当前前台应用。"""
    if not APPS_CACHE.get(udid):
        await _merge_apps(udid, "User")
        if APPS_CACHE.get(udid):
            emit(_apps_payload(udid))
        await _merge_apps(udid, "System")
    if APPS_CACHE.get(udid):
        emit(_apps_payload(udid))
    await _probe_initial_foreground(udid)


def _note_app(sess: LogSession, line: str) -> None:
    """只从 SpringBoard / runningboardd / FrontBoard 的前台切换日志里识别当前前台应用，
    不再因后台应用输出日志而误抢前台。
    """
    if not FG_HINT_RE.search(line):
        return
    table = APPS_CACHE.get(sess.udid) or {}
    if not table:
        return
    found: Optional[dict[str, Any]] = None
    for m in BUNDLE_RE.finditer(line):
        bundle = m.group(1)
        if bundle.lower() == "com.apple.springboard":
            continue
        for entry in table.values():
            if entry["bundle"] == bundle:
                found = {"bundle": bundle, "name": entry["name"], "exe": entry["exe"], "pid": None}
                break
        if found is not None:
            break

    if found is None or not found.get("exe"):
        return
    cur = sess.current
    if cur is not None and cur.get("bundle") == found.get("bundle"):
        return
    sess.current = found
    emit({"ev": "app", "udid": sess.udid, **found})


CONSOLE_TASKS: dict[str, asyncio.Task[None]] = {}


async def _run_console_stream(udid: str, port: int, bundle: str, exe: str) -> None:
    from urllib.parse import quote

    reader: Optional[asyncio.StreamReader] = None
    writer: Optional[asyncio.StreamWriter] = None
    try:
        reader, writer = await asyncio.open_connection("127.0.0.1", port)
        req = (
            f"GET /console?bundle={quote(bundle)}&exe={quote(exe)} HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{port}\r\n"
            f"Connection: close\r\n\r\n"
        )
        writer.write(req.encode("ascii"))
        await writer.drain()
        await reader.readuntil(b"\r\n\r\n")
        while True:
            raw = await reader.readline()
            if not raw:
                break
            line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
            if line:
                emit({"ev": "syslog", "udid": udid, "lines": [line], "d": 0})
    except asyncio.CancelledError:
        raise
    except Exception as exc:  # noqa: BLE001
        log.warning("console stream %s failed: %s", udid, exc)
    finally:
        if writer is not None:
            try:
                writer.close()
            except Exception:  # noqa: BLE001
                pass
        CONSOLE_TASKS.pop(udid, None)


async def log_console(udid: str, bundle: str, exe: str) -> dict[str, Any]:
    """通过已建立的投屏 worker 启动指定应用并捕获其 stdout/stderr 注入日志面板。"""
    if not udid or not bundle:
        raise BridgeError("not_found", "请先选择一个具体应用再启动捕获")
    port = None
    for s in SESSIONS.values():
        if s.udid == udid and s.phase == "running":
            port = s.port
            break
    if port is None:
        raise BridgeError("no_session", "请先打开这台 iPhone 的投屏，再启动控制台捕获")
    old = CONSOLE_TASKS.pop(udid, None)
    if old is not None and not old.done():
        old.cancel()
        try:
            await old
        except (asyncio.CancelledError, Exception):  # noqa: BLE001
            pass
    CONSOLE_TASKS[udid] = asyncio.create_task(_run_console_stream(udid, port, bundle, exe), name=f"console-{udid}")
    return {"ok": True}


async def _open_afc(udid: str, bundle: str):
    """打开 AFC（媒体目录）或 HouseArrest（应用沙盒）。"""
    from pymobiledevice3.lockdown import create_using_usbmux
    from pymobiledevice3.services.afc import AfcService
    from pymobiledevice3.services.house_arrest import HouseArrestService

    lockdown = await asyncio.wait_for(create_using_usbmux(serial=udid, autopair=False), timeout=15)
    try:
        if bundle:
            try:
                svc = await HouseArrestService.create(lockdown, bundle_id=bundle, documents_only=False)
                return lockdown, svc
            except Exception:  # noqa: BLE001
                svc = await HouseArrestService.create(lockdown, bundle_id=bundle, documents_only=True)
                return lockdown, svc
        svc = AfcService(lockdown)
        await svc.connect()
        return lockdown, svc
    except Exception:
        await lockdown.close()
        raise


async def fs_list(udid: str, bundle: str, path: str) -> dict[str, Any]:
    path = path or "/"
    lockdown = None
    try:
        lockdown, afc = await _open_afc(udid, bundle)
        names = await afc.listdir(path)
        entries: list[dict[str, Any]] = []
        for name in sorted(names):
            if name in (".", ".."):
                continue
            full = f"{path.rstrip('/')}/{name}" if path != "/" else f"/{name}"
            is_dir = False
            size = 0
            mtime = 0
            try:
                st = await afc.stat(full)
                is_dir = st.get("st_ifmt") == "S_IFDIR"
                size = int(st.get("st_size") or 0)
                mtime = int(st.get("st_mtime") or 0)
            except Exception:  # noqa: BLE001
                pass
            entries.append({"name": name, "dir": is_dir, "size": size, "mtime": mtime})
        entries.sort(key=lambda e: (not e["dir"], e["name"].lower()))
        return {"path": path, "entries": entries}
    except Exception as exc:  # noqa: BLE001
        raise BridgeError("fs", f"读取目录失败：{exc}") from exc
    finally:
        if lockdown is not None:
            try:
                await lockdown.close()
            except Exception:  # noqa: BLE001
                pass


async def fs_read(udid: str, bundle: str, path: str) -> dict[str, Any]:
    import base64

    lockdown = None
    try:
        lockdown, afc = await _open_afc(udid, bundle)
        data = await afc.get_file_contents(path)
        return {"data": base64.b64encode(data).decode("ascii"), "size": len(data)}
    except Exception as exc:  # noqa: BLE001
        raise BridgeError("fs", f"读取文件失败：{exc}") from exc
    finally:
        if lockdown is not None:
            try:
                await lockdown.close()
            except Exception:  # noqa: BLE001
                pass


async def fs_write(udid: str, bundle: str, path: str, data_b64: str) -> dict[str, Any]:
    import base64

    lockdown = None
    try:
        raw = base64.b64decode(data_b64)
        lockdown, afc = await _open_afc(udid, bundle)
        await afc.set_file_contents(path, raw)
        return {"ok": True, "size": len(raw)}
    except Exception as exc:  # noqa: BLE001
        raise BridgeError("fs", f"写入文件失败：{exc}") from exc
    finally:
        if lockdown is not None:
            try:
                await lockdown.close()
            except Exception:  # noqa: BLE001
                pass


async def fs_rm(udid: str, bundle: str, path: str) -> dict[str, Any]:
    lockdown = None
    try:
        lockdown, afc = await _open_afc(udid, bundle)
        await afc.rm(path, force=True)
        return {"ok": True}
    except Exception as exc:  # noqa: BLE001
        raise BridgeError("fs", f"删除失败：{exc}") from exc
    finally:
        if lockdown is not None:
            try:
                await lockdown.close()
            except Exception:  # noqa: BLE001
                pass


def _fetch_perf_http(port: int) -> dict[str, Any]:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
    try:
        conn.request("GET", "/perf")
        resp = conn.getresponse()
        body = resp.read()
        if resp.status == 200:
            data = json.loads(body.decode("utf-8", errors="replace"))
            return data if isinstance(data, dict) else {}
    except Exception:  # noqa: BLE001
        pass
    finally:
        conn.close()
    return {}


BATT_CACHE: dict[str, tuple[float, dict[str, Any]]] = {}


async def _battery_info(udid: str) -> dict[str, Any]:
    now = time.monotonic()
    hit = BATT_CACHE.get(udid)
    if hit is not None and now - hit[0] < 10.0:
        return hit[1]
    from pymobiledevice3.lockdown import create_using_usbmux

    lockdown = None
    out: dict[str, Any] = {}
    try:
        lockdown = await asyncio.wait_for(create_using_usbmux(serial=udid, autopair=False), timeout=5)
        raw = await asyncio.wait_for(lockdown.get_value(domain="com.apple.mobile.battery"), timeout=5)
        if isinstance(raw, dict):
            cap = raw.get("BatteryCurrentCapacity")
            if cap is not None:
                out["level"] = int(cap)
            if "BatteryIsCharging" in raw:
                out["charging"] = bool(raw.get("BatteryIsCharging"))
        try:
            from pymobiledevice3.services.diagnostics import DiagnosticsService

            async with DiagnosticsService(lockdown) as diag:
                binfo = await asyncio.wait_for(diag.get_battery(), timeout=5)
                if isinstance(binfo, dict):
                    temp = binfo.get("Temperature")
                    if isinstance(temp, (int, float)) and temp > 0:
                        # IOPMPowerSource Temperature 单位通常是 0.01°C（如 3310 -> 33.1°C）
                        out["batt_temp"] = round(temp / 100.0 if temp > 200 else float(temp), 1)
        except Exception:  # noqa: BLE001
            pass
    except Exception:  # noqa: BLE001
        pass
    finally:
        if lockdown is not None:
            try:
                await lockdown.close()
            except Exception:  # noqa: BLE001
                pass
    BATT_CACHE[udid] = (now, out)
    return out


async def foreground_app(udid: str) -> dict[str, Any]:
    """主动查询当前前台应用，返回 {bundle, name, exe, pid}。"""
    port = None
    for s in SESSIONS.values():
        if s.udid == udid and s.phase == "running":
            port = s.port
            break
    if port is None:
        raise BridgeError("no_session", "请先打开这台 iPhone 的投屏")
    info = await asyncio.to_thread(_fetch_foreground_http, port)
    exe = str(info.get("exe") or "")
    if not exe:
        return {}
    table = await load_apps(udid)
    entry = table.get(exe.lower())
    if entry is not None:
        return {"bundle": entry["bundle"], "name": entry["name"], "exe": entry["exe"], "pid": info.get("pid")}
    return {"bundle": "", "name": exe, "exe": exe, "pid": info.get("pid")}


async def perf_sample(udid: str) -> dict[str, Any]:
    port = None
    for s in SESSIONS.values():
        if s.udid == udid and s.phase == "running":
            port = s.port
            break
    if port is None:
        raise BridgeError("no_session", "请先打开这台 iPhone 的投屏")
    perf, batt = await asyncio.gather(
        asyncio.to_thread(_fetch_perf_http, port),
        _battery_info(udid),
    )
    if batt:
        perf.update(batt)
    return perf


async def log_stop(udid: str) -> dict[str, Any]:
    ct = CONSOLE_TASKS.pop(udid, None)
    if ct is not None and not ct.done():
        ct.cancel()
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
            # 只对 SpringBoard / runningboardd / FrontBoard 的日志逐行检测前台切换，
            # 既不漏掉切换事件，也不会被后台应用日志误抢前台
            now = loop.time()
            if "SpringBoard" in text or "runningboardd" in text or "FrontBoard" in text:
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
    if method == "log_console":
        return await log_console(
            str(msg.get("udid") or "").strip(),
            str(msg.get("bundle") or "").strip(),
            str(msg.get("exe") or "").strip(),
        )
    if method == "perf":
        return await perf_sample(str(msg.get("udid") or "").strip())
    if method == "foreground":
        return await foreground_app(str(msg.get("udid") or "").strip())
    if method == "fs_list":
        return await fs_list(
            str(msg.get("udid") or "").strip(),
            str(msg.get("bundle") or "").strip(),
            str(msg.get("path") or "/").strip(),
        )
    if method == "fs_read":
        return await fs_read(
            str(msg.get("udid") or "").strip(),
            str(msg.get("bundle") or "").strip(),
            str(msg.get("path") or "").strip(),
        )
    if method == "fs_write":
        return await fs_write(
            str(msg.get("udid") or "").strip(),
            str(msg.get("bundle") or "").strip(),
            str(msg.get("path") or "").strip(),
            str(msg.get("data") or ""),
        )
    if method == "fs_rm":
        return await fs_rm(
            str(msg.get("udid") or "").strip(),
            str(msg.get("bundle") or "").strip(),
            str(msg.get("path") or "").strip(),
        )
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


async def _worker_run(udid: str, transport: str, port: int) -> None:
    sess = Session("worker", udid, transport, port)
    loop = asyncio.get_running_loop()
    task = asyncio.create_task(_run_session(sess))

    # 父进程退出或关闭 stdin 时自动结束 worker，避免孤儿进程
    def _watch_stdin() -> None:
        try:
            sys.stdin.read()
        except Exception:  # noqa: BLE001
            pass
        loop.call_soon_threadsafe(task.cancel)

    threading.Thread(target=_watch_stdin, name="worker-stdin", daemon=True).start()

    await sess.ready.wait()
    if sess.phase == "running":
        emit({"state": "running"})
    else:
        emit({"state": "error", "msg": sess.error or TUNNEL_MSG})
        return
    try:
        await task
    except asyncio.CancelledError:
        pass


def main() -> None:
    if sys.platform == "win32":
        try:
            asyncio.set_event_loop_policy(asyncio.WindowsSelectorEventLoopPolicy())
        except Exception:
            pass
    install_shims()
    if len(sys.argv) >= 5 and sys.argv[1] == "--session-worker":
        try:
            asyncio.run(_worker_run(sys.argv[2], sys.argv[3], int(sys.argv[4])))
        except KeyboardInterrupt:
            pass
        except Exception:  # noqa: BLE001
            emit({"state": "error", "msg": str(sys.exc_info()[1] or TUNNEL_MSG)})
            log.error("%s", traceback.format_exc())
        return
    version, error = probe()
    ready: dict[str, Any] = {
        "ev": "ready",
        "proto": PROTO,
        "python": platform.python_version(),
        "pymobiledevice3": version,
        "has_av": _has_pyav(),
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
