"""Repeatable loopback measurements with synthetic data. See docs/performance.zh-CN.md."""

import argparse
import base64
import http.client
import io
import json
import math
import os
import re
import socket
import struct
import subprocess
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from fractions import Fraction
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from socketserver import StreamRequestHandler, TCPServer

import psutil
from PIL import Image, ImageDraw


ROOT = Path(__file__).resolve().parents[1]
EXE = ".exe" if os.name == "nt" else ""
HOST = "127.0.0.1"
MIB = 1024**2
clock = time.perf_counter


def percentiles(ms):
    samples = sorted(ms)
    return {f"p{p}_ms": round(samples[math.ceil(len(ms) * p / 100) - 1], 3) for p in (50, 95)}


def report(case, **values):
    print(json.dumps(dict(case=case, **values)), flush=True)


def device_list(folder, n=1):
    rows = [f"FAKE{i or ''}\tdevice model:BenchPhone transport_id:{i + 1}\n" for i in range(n)]
    (folder / "devices.txt").write_text("List of devices attached\n" + "".join(rows), encoding="utf8")


def fixtures(folder):
    # Synthetic scrolling list with text and colored icons. No real phone data.
    image = Image.new("RGBA", (1080, 2400), "white")
    draw = ImageDraw.Draw(image)
    nodes = []
    for i in range(100):
        y = 24 * i
        label = f"Row {i:03}  Sample application   {i * 127:08}"
        draw.rectangle((10, y, 30, y + 20), fill=(i * 19 % 256, 123, 170))
        draw.text((40, y + 2), label, fill="black")
        nodes.append(f'<node class="android.widget.TextView" text="{label}" '
                     f'clickable="true" bounds="[0,{y}][1080,{y + 24}]"/>')
    image.save(folder / "screen.png")
    (folder / "ui.xml").write_text("<hierarchy>" + "".join(nodes) + "</hierarchy>", encoding="utf8")


@contextmanager
def server(work, peers=(), video_port=1, ports=None):
    # Use a fresh data directory for each case. Explicitly override both device backends.
    with tempfile.TemporaryDirectory(dir=work) as data:
        (Path(data) / "peers.json").write_text(json.dumps(peers), encoding="utf8")
        fake = work / ("fake_adb" + EXE)
        env = dict(os.environ, FAKE_ADB_FIXTURES=str(work), FAKE_ADB_PORT=str(video_port),
                   **(ports or {}), DROIDBRIDGE_IOS_MODE="off", FAKE_ADB_LOG="", RUST_LOG="error", DROIDBRIDGE_TOKEN="")
        args = [ROOT / "target" / "release" / ("droidbridge" + EXE), "--bind", HOST, "--port", "0",
                "--https-port", "0", "--no-plugins", "--no-discovery", "--lang", "en",
                "--data", data, "--adb", fake, "--hdc", fake]
        with subprocess.Popen(args, env=env, stdout=subprocess.PIPE, encoding="utf8") as child:
            proc = psutil.Process(child.pid)
            try:
                for line in child.stdout:
                    match = re.search(r"http://localhost:(\d+)", line)
                    if match:
                        yield proc, int(match[1])
                        return
                raise RuntimeError("DroidBridge exited before announcing its port")
            finally:
                # A mock scrcpy process may still be alive if a test failed mid-stream.
                if child.poll() is None:
                    children = proc.children()
                    child.terminate()
                    child.wait(timeout=5)
                    for sub in children:
                        try:
                            sub.kill()
                        except psutil.NoSuchProcess:
                            pass
                    psutil.wait_procs(children, timeout=3)


@contextmanager
def sample_rss(proc):
    samples = []
    stop = threading.Event()

    def collect():
        while not stop.is_set():
            samples.append(proc.memory_info().rss)
            stop.wait(.005)

    with ThreadPoolExecutor(1) as pool:
        task = pool.submit(collect)
        try:
            yield samples
        finally:
            stop.set()
            task.result()


class DelayedPeer(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/api/devices":
            self.send_error(404)
            return
        time.sleep(.050)
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"[]")

    def log_message(self, *args):
        pass


class Clipboard(StreamRequestHandler):
    """Minimal scrcpy clipboard roundtrip, isolated from the host clipboard."""

    def handle(self):
        self.connection.settimeout(3)
        self.wfile.write(b"\0")
        while op := self.rfile.read(1):
            if op == b"\x08":  # get
                self.rfile.read(1)
                self.wfile.write(b"\0\0\0\0\x03old")
            elif op == b"\x09":  # set + acknowledge
                seq, paste, length = struct.unpack(">QBI", self.rfile.read(13))
                if length > 1024:
                    raise ValueError("Unexpected clipboard length")
                self.server.messages.append((paste, self.rfile.read(length)))
                self.wfile.write(struct.pack(">BQ", 1, seq))
            else:
                raise ValueError("Unexpected clipboard opcode")


def measure_rpc(conn, tool, count, peers):
    req = dict(jsonrpc="2.0", id=1, method=tool)
    if tool not in ("ping", "tools/list"):
        req["method"] = "tools/call"
        params = {} if tool == "list_devices" else {"device": "FAKE"}
        if tool == "tap":
            params.update(x=12, y=24)
        if tool == "type_text":
            params.update(text="测试")
        req["params"] = dict(name=tool, arguments=params)
    body = json.dumps(req)
    times = []
    sizes = {}
    for iteration in range(count + 2):
        start = clock()
        conn.request("POST", "/mcp", body, {"Content-Type": "application/json"})
        response = conn.getresponse()
        raw = response.read()
        elapsed = 1000 * (clock() - start)
        reply = json.loads(raw)
        result = reply.get("result")
        if response.status != 200 or result is None or result.get("isError"):
            raise RuntimeError(str(reply)[:500])
        if tool == "list_devices":
            text = result["content"][0]["text"]
            if "FAKE" not in text or "unreachable" in text:
                raise RuntimeError(text)
        if tool == "screenshot" and not iteration:
            data = base64.b64decode(result["content"][1]["data"], validate=True)
            sizes = dict(jpeg_bytes=len(data), dimensions=Image.open(io.BytesIO(data)).size)
        if iteration >= 2:
            times.append(elapsed)
    report(tool, peers=peers, n=count, **percentiles(times), http_body_bytes=len(raw), **sizes)


def clipboard(work):
    with TCPServer((HOST, 0), Clipboard) as mock:
        mock.messages = []
        threading.Thread(target=mock.serve_forever, daemon=True).start()
        try:
            with server(work, video_port=mock.server_address[1]) as (_, port):
                conn = http.client.HTTPConnection(HOST, port, timeout=15)
                measure_rpc(conn, "type_text", 20, 0)
                conn.close()
            if mock.messages != [(1, "测试".encode()), (0, b"old")] * 22:
                raise RuntimeError("Unexpected paste / clipboard restore sequence")
        finally:
            mock.shutdown()


def parallel_screens(work):
    device_list(work, 4)
    with server(work) as (proc, port), ThreadPoolExecutor(4) as pool:
        def capture(i):
            conn = http.client.HTTPConnection(HOST, port, timeout=15)
            req = dict(jsonrpc="2.0", id=i, method="tools/call",
                       params=dict(name="screenshot", arguments=dict(device=f"FAKE{i or ''}")))
            conn.request("POST", "/mcp", json.dumps(req), {"Content-Type": "application/json"})
            result = json.load(conn.getresponse())["result"]
            conn.close()
            if result.get("isError") or result["content"][1]["mimeType"] != "image/jpeg":
                raise RuntimeError(str(result)[:500])

        before = proc.memory_info().rss
        times = []
        with sample_rss(proc) as rss:
            for i in range(12):
                start = clock()
                list(pool.map(capture, range(4)))
                if i >= 2:
                    times.append((clock() - start) * 1000)
        time.sleep(.5)
        report("four_screens", batches=len(times), **percentiles(times), before_mib=round(before / MIB, 2),
               peak_mib=round(max(rss) / MIB, 2), after_mib=round(proc.memory_info().rss / MIB, 2))


def mcp(work):
    fixtures(work)
    with ThreadingHTTPServer((HOST, 0), DelayedPeer) as mock:
        threading.Thread(target=mock.serve_forever, daemon=True).start()
        peers = [dict(id=str(i), name=f"mock{i}", addr=f"{HOST}:{mock.server_port}") for i in range(3)]
        try:
            for nodes in ([], peers):
                with server(work, nodes) as (proc, port):
                    conn = http.client.HTTPConnection(HOST, port, timeout=15)
                    if not nodes:
                        measure_rpc(conn, "ping", 100, 0)
                        measure_rpc(conn, "tools/list", 100, 0)
                    measure_rpc(conn, "list_devices", 20, len(nodes))
                    measure_rpc(conn, "read_screen", 20, len(nodes))
                    # read_screen has populated the screen size cache for tap.
                    measure_rpc(conn, "tap", 20, len(nodes))
                    if not nodes:
                        before = proc.memory_info().rss
                        with sample_rss(proc) as rss:
                            measure_rpc(conn, "screenshot", 30, 0)
                        time.sleep(.5)
                        report("screenshot_rss", png_bytes=(work / "screen.png").stat().st_size,
                               before_mib=round(before / MIB, 2), peak_mib=round(max(rss) / MIB, 2),
                               after_mib=round(proc.memory_info().rss / MIB, 2))
                    conn.close()
        finally:
            mock.shutdown()
    clipboard(work)
    parallel_screens(work)


@contextmanager
def fake_phone():
    with socket.socket() as listener:
        listener.bind((HOST, 0))
        listener.listen()
        listener.settimeout(12)
        yield listener


@contextmanager
def video_channel(listener, controls=None):
    with listener.accept()[0] as video:
        video.settimeout(5)
        video.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        video.sendall(b"\0" + b"BenchPhone".ljust(64, b"\0") + b"h264")
        with listener.accept()[0] as ctl:
            if controls is not None:
                controls.append(ctl)
            video.sendall(struct.pack(">III", 1 << 31, 720, 1280))
            yield video


def send_frame(video, payload, flags=0):
    header = struct.pack(">QI", flags | (time.perf_counter_ns() // 1000), len(payload))
    video.sendall(header + payload)


def pace(start, i):
    delay = start + i / 60 - clock()
    if delay > 0:
        time.sleep(delay)


def receive(ws):
    latencies = []
    seq = []
    while True:
        try:
            frame = ws.recv(timeout=2)
        except TimeoutError:
            break
        now = clock()
        if isinstance(frame, str):
            if json.loads(frame)["type"] == "error":
                raise RuntimeError(frame)
            continue
        flags, pts, i = struct.unpack_from(">BQI", frame)
        if flags & 1 or i < 60:
            continue
        if len(frame) != 16667 + 9 or (seq and i <= seq[-1]):
            raise ValueError("Invalid payload or frame order")
        seq.append(i)
        latencies.append(now * 1000 - pts / 1000)
        if i == 359:
            break
    return latencies


def stream(work):
    from websockets.sync.client import connect

    for viewers in (1, 4):
        with fake_phone() as listener, server(work, video_port=listener.getsockname()[1]) as (proc, port):
            idle = proc.memory_info().rss
            with ExitStack() as stack:
                sockets = [stack.enter_context(connect(
                    f"ws://{HOST}:{port}/ws/stream?serial=FAKE&vid=bench{i}",
                    compression=None, proxy=None)) for i in range(viewers)]
                video = stack.enter_context(video_channel(listener))
                pool = stack.enter_context(ThreadPoolExecutor(viewers))
                readers = [pool.submit(receive, ws) for ws in sockets]
                # Constant-size packets for transport only, independent of the browser decoder.
                payload = bytes(16667 - 4)
                send_frame(video, b"config", 1 << 62)
                with sample_rss(proc) as rss:
                    start = clock()
                    for i in range(360):
                        pace(start, i)
                        if i == 60:
                            begin = clock()
                        send_frame(video, struct.pack(">I", i) + payload, (1 << 61) if i % 60 == 0 else 0)
                    elapsed = clock() - begin
                    batches = [r.result() for r in readers]
                latencies = [t for batch in batches for t in batch]
                report("stream", viewers=viewers, sent=300, source_fps=round(299 / elapsed, 2),
                       received=[len(batch) for batch in batches], **percentiles(latencies),
                       idle_mib=round(idle / MIB, 2), peak_mib=round(max(rss) / MIB, 2))


def encode_clip(codec, frames):
    import av

    encoder = av.CodecContext.create(codec, "w")
    encoder.width, encoder.height = 720, 1280
    encoder.pix_fmt = "yuv420p"
    encoder.time_base = Fraction(1, 60)
    encoder.framerate = Fraction(60)
    encoder.options = {"preset": "ultrafast", "tune": "zerolatency"}
    if codec == "libx264":
        encoder.bit_rate = 8000000
        encoder.options["x264-params"] = "nal-hrd=cbr:vbv-maxrate=8000:vbv-bufsize=2000:keyint=60"
    else:
        encoder.options["x265-params"] = "log-level=error:pools=2:frame-threads=1"
    packets = []
    for i in range(frames):
        pattern = Image.new("RGB", (720, 1280), "#1C2540")
        draw = ImageDraw.Draw(pattern)
        for y in range(0, 1280, 40):
            x = (i * 12 + y * 3) % 720
            draw.rectangle((x, y, x + 96, y + 28), fill="#17CDC3")
        frame = av.VideoFrame.from_image(pattern)
        frame.pts = i
        packets.extend(encoder.encode(frame))
    packets.extend(encoder.encode())
    if len(packets) != frames or not packets[0].is_keyframe:
        raise RuntimeError(f"Unexpected {codec} output")
    return list(map(bytes, packets))


def viewer(work):
    packets = encode_clip("libx264", 60)
    # Split SPS/PPS from the first keyframe as scrcpy does.
    split = re.search(b"\x00\x00\x00?\x01[\x65\x25\x45]", packets[0])
    if not split:
        raise RuntimeError("Missing IDR")
    config, packets[0] = packets[0][:split.start()], packets[0][split.start():]
    hevc = work / "probe.hevc"
    hevc.write_bytes(encode_clip("libx265", 1)[0])
    with fake_phone() as listener, server(work, video_port=listener.getsockname()[1]) as (_, port):
        args = ["node", ROOT / "tools/bench-viewer.js", str(port), hevc]
        with subprocess.Popen(args) as browser:
            try:
                with video_channel(listener) as video:
                    send_frame(video, config, 1 << 62)
                    start = clock()
                    for i in range(60 * 45):
                        pace(start, i)
                        try:
                            send_frame(video, packets[i % 60], (1 << 61) if i % 60 == 0 else 0)
                        except ConnectionError:
                            break
                if browser.wait(timeout=10):
                    raise RuntimeError("Browser benchmark failed")
            finally:
                if browser.poll() is None:
                    browser.terminate()


def live_tap(work):
    """Measure MCP round trips and check both touch events reached scrcpy."""
    from websockets.sync.client import connect

    fixtures(work)
    with fake_phone() as listener, server(work, video_port=listener.getsockname()[1]) as (_, port):
        controls = []
        with connect(f"ws://{HOST}:{port}/ws/stream?serial=FAKE&vid=live",
                     compression=None, proxy=None) as ws, video_channel(listener, controls) as video:
            controls[0].settimeout(5)
            send_frame(video, b"config", 1 << 62)
            send_frame(video, b"frame", 1 << 61)
            while True:
                packet = ws.recv(timeout=5)
                if isinstance(packet, str) and json.loads(packet)["type"] == "session":
                    break
            conn = http.client.HTTPConnection(HOST, port, timeout=10)
            params = dict(name="tap", arguments=dict(device="FAKE", x=353, y=784))
            body = json.dumps(dict(jsonrpc="2.0", id=1, method="tools/call", params=params))
            durations = []
            with controls[0].makefile("rb") as reader:
                for i in range(102):
                    start = clock()
                    conn.request("POST", "/mcp", body, {"Content-Type": "application/json"})
                    result = json.loads(conn.getresponse().read())["result"]
                    assert not result.get("isError"), result
                    for action in (0, 1):
                        code = reader.read(1)
                        while code in (b"\x08", b"\x11"):
                            if code == b"\x08":
                                reader.read(1)
                            code = reader.read(1)
                        event = code + reader.read(31)
                        x, y, w, h = struct.unpack_from(">IIHH", event, 10)
                        assert event[:2] == bytes([2, action]) and (w, h) == (720, 1280)
                        assert abs(x - 360) <= 1 and abs(y - 640) <= 1
                    if i >= 2:
                        durations.append((clock() - start) * 1000)
            conn.close()
            report("live_tap", n=len(durations), **percentiles(durations))


def many(work):
    from websockets.sync.client import connect

    count = int(os.getenv("BENCH_DEVICES", "32"))
    seconds = int(os.getenv("BENCH_SECONDS", "30"))
    frames = seconds * 20
    device_list(work, count)

    def read_device(ws, device):
        latencies = []
        last = -1
        while last < frames - 1:
            try:
                frame = ws.recv(timeout=5)
            except TimeoutError:
                break
            if isinstance(frame, str):
                if json.loads(frame)["type"] == "error":
                    raise RuntimeError(frame)
                continue
            if frame[0] & 1:
                continue
            flags, pts, source, index = struct.unpack_from(">BQII", frame)
            assert source == device and index > last
            last = index
            latencies.append(clock() * 1000 - pts / 1000)
        return latencies

    def read_touches(control, device):
        control.settimeout(6)
        with control.makefile("rb") as reader:
            for _ in range(seconds):
                for action in (0, 1):
                    code = reader.read(1)
                    while code in (b"\x08", b"\x11"):
                        if code == b"\x08":
                            reader.read(1)
                        code = reader.read(1)
                    event = code + reader.read(31)
                    assert event[:2] == bytes([2, action]) and struct.unpack_from(">I", event, 10)[0] == device + 1

    with ExitStack() as stack:
        listeners = [stack.enter_context(fake_phone()) for _ in range(count)]
        ports = {f"FAKE_ADB_PORT_FAKE{i or ''}": str(sock.getsockname()[1]) for i, sock in enumerate(listeners)}
        proc, port = stack.enter_context(server(work, ports=ports))
        idle = proc.memory_info().rss
        start = clock()
        sockets = [stack.enter_context(connect(
            f"ws://{HOST}:{port}/ws/stream?serial=FAKE{i or ''}&vid=bench{i}",
            compression=None, proxy=None)) for i in range(count)]
        controls = []
        videos = [stack.enter_context(video_channel(sock, controls)) for sock in listeners]
        startup = clock() - start
        pool = stack.enter_context(ThreadPoolExecutor(2 * count))
        batches = [pool.submit(read_device, ws, i) for i, ws in enumerate(sockets)]
        inputs = [pool.submit(read_touches, sock, i) for i, sock in enumerate(controls)]
        for video in videos:
            send_frame(video, b"config", 1 << 62)
        payload = bytes(12500 - 8)
        with sample_rss(proc) as rss:
            begin = clock()
            for index in range(frames):
                time.sleep(max(0, begin + index / 20 - clock()))
                for i, video in enumerate(videos):
                    send_frame(video, struct.pack(">II", i, index) + payload, (1 << 61) if index % 20 == 0 else 0)
                    if index % 20 == 0:
                        for action in (0, 1):
                            sockets[i].send(json.dumps(dict(t="touch", id=-2, x=i + 1, y=10, w=720, h=1280, action=action)))
            results = [task.result() for task in batches]
            for task in inputs:
                task.result()
        received = [t for batch in results for t in batch]
        report("many", devices=count, seconds=seconds, startup_s=round(startup, 2), sent=count * frames,
               received=len(received), min_frames=min(map(len, results)), verified_taps=count * seconds,
               **percentiles(received), idle_mib=round(idle / MIB, 2), peak_mib=round(max(rss) / MIB, 2),
               midway_mib=round(rss[len(rss) // 2] / MIB, 2), final_mib=round(rss[-1] / MIB, 2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("case", choices=["live_tap", "many", "mcp", "stream", "viewer"])
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(dir=ROOT / "target") as folder:
        work = Path(folder)
        subprocess.run(["rustc", "--edition=2024", "-O", ROOT / "examples/fake_adb.rs",
                        "-o", work / ("fake_adb" + EXE)], check=True)
        device_list(work)
        {"live_tap": live_tap, "many": many, "mcp": mcp, "stream": stream, "viewer": viewer}[args.case](work)


if __name__ == "__main__":
    main()
