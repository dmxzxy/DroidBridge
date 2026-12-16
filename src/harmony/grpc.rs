//! 与设备端画面服务通信的最小 gRPC 客户端（明文 HTTP/2），以及回包的解码。
//!
//! 服务只有三个方法：`onStart`（持续推送画面）、`onRequestIDRFrame`（请求关键帧）、`onEnd`。
//! 每条消息是一帧画面：`payload` 里的 `data` 是 H.264，`flags` 8 = 参数集、2 = 关键帧、0 = 普通帧。

use bytes::{Bytes, BytesMut};
use h2::client::{self, SendRequest};
use http::Request;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;

/// 一帧画面
#[derive(Debug)]
pub(crate) struct Frame {
    /// 8 = 参数集（SPS/PPS），2 = 关键帧，0 = 普通帧
    pub flags: u8,
    /// 显示时间，单位纳秒
    pub pts: u64,
    pub data: Bytes,
}

pub(crate) struct Client {
    tx: SendRequest<Bytes>,
    /// 驱动连接的后台任务
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Client {
    fn drop(&mut self) {
        // 结束后台任务即关闭这条连接
        self.task.abort();
    }
}

fn request(port: u16, path: &str) -> Request<()> {
    Request::builder()
        .method("POST")
        .uri(format!("http://127.0.0.1:{port}{path}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .body(())
        .expect("static request parts")
}

/// gRPC 消息头：1 字节压缩标记 + 4 字节长度
const HEADER: usize = 5;
/// 订阅后等这么久还没有画面，就请设备给一帧关键帧
const IDR_NUDGE: Duration = Duration::from_millis(1500);
/// 一次关键帧请求（发出请求到读完应答）的总时限
const IDR_TIMEOUT: Duration = Duration::from_secs(5);

impl Client {
    /// 连接到本机的转发端口；窗口开大一些，设备一次可能送出几百 KB 的关键帧
    pub async fn connect(port: u16) -> Result<Self, String> {
        let io = TcpStream::connect(("127.0.0.1", port)).await.map_err(|e| tr!("连接画面服务失败：{e}", "Cannot connect to the screen service: {e}"))?;
        let _ = io.set_nodelay(true);
        let mut builder = client::Builder::new();
        builder.initial_window_size(4 << 20).initial_connection_window_size(4 << 20);
        let (tx, conn) = builder.handshake(io).await.map_err(|e| tr!("画面服务握手失败：{e}", "Screen service handshake failed: {e}"))?;
        let task = tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(Self { tx, task })
    }

    /// 开始订阅画面。设备在第一帧准备好时才回应答，所以 `timeout` 之内没有画面算失败
    pub async fn start(&mut self, port: u16, timeout: Duration) -> Result<Stream, String> {
        let (resp, mut send) = self
            .tx
            .send_request(request(port, "/ScrcpyService/onStart"), false)
            .map_err(|e| tr!("画面服务已断开：{e}", "The screen service disconnected: {e}"))?;
        send.send_data(Bytes::from_static(&[0; HEADER]), true).map_err(|e| tr!("画面服务已断开：{e}", "The screen service disconnected: {e}"))?;
        // 设备只在画面变化时才发第一帧：等一会儿还没来就请它给一帧关键帧。
        // 等待按总时间计，请求关键帧本身也受这段时间限制：设备连请求都不回应时，照样按时结束
        tokio::pin!(resp);
        let deadline = Instant::now() + timeout;
        let resp = loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break Err(h2::Error::from(h2::Reason::INTERNAL_ERROR));
            }
            tokio::select! {
                r = &mut resp => break r,
                _ = tokio::time::sleep(IDR_NUDGE.min(left)) => {
                    let nudge = tokio::time::timeout(left, self.request_keyframe(port));
                    tokio::select! {
                        r = &mut resp => break r,
                        _ = nudge => {}
                    }
                }
            }
        };
        let resp = resp.map_err(|e| tr!("设备没有送出画面（屏幕可能已熄灭或锁定）：{e}", "The device sent no video (the screen may be off or locked): {e}"))?;
        if resp.status() != http::StatusCode::OK {
            return Err(tr!("画面服务返回了 {status}", "The screen service returned {status}", status = resp.status()));
        }
        Ok(Stream { body: resp.into_body(), buf: BytesMut::new() })
    }

    /// 请求一帧关键帧。设备迟迟不应答（或不停下应答）时在 `IDR_TIMEOUT` 后报错，由调用的一方重新连接设备
    pub async fn request_keyframe(&mut self, port: u16) -> Result<(), String> {
        let (resp, mut send) = self
            .tx
            .send_request(request(port, "/ScrcpyService/onRequestIDRFrame"), false)
            .map_err(|e| tr!("画面服务已断开：{e}", "The screen service disconnected: {e}"))?;
        send.send_data(Bytes::from_static(&[0; HEADER]), true).map_err(|e| tr!("画面服务已断开：{e}", "The screen service disconnected: {e}"))?;
        let answered = async {
            let mut resp = resp.await.map_err(|e| tr!("画面服务没有响应：{e}", "The screen service did not answer: {e}"))?;
            let body = resp.body_mut();
            while let Some(chunk) = body.data().await {
                chunk.map_err(|e| tr!("画面服务没有响应：{e}", "The screen service did not answer: {e}"))?;
            }
            Ok::<(), String>(())
        };
        tokio::time::timeout(IDR_TIMEOUT, answered).await.map_err(|_| tr!("请求关键帧超时", "Requesting a keyframe timed out"))?
    }
}

/// 一路画面
pub(crate) struct Stream {
    body: h2::RecvStream,
    /// 还没解析完的消息字节
    buf: BytesMut,
}

impl Stream {
    /// 下一帧画面；`Ok(None)` 表示设备结束了这一路画面
    pub async fn next(&mut self) -> Result<Option<Frame>, String> {
        loop {
            if let Some(frame) = take_frame(&mut self.buf) {
                return Ok(Some(frame));
            }
            match self.body.data().await {
                Some(Ok(chunk)) => {
                    let n = chunk.len();
                    let _ = self.body.flow_control().release_capacity(n);
                    self.buf.extend_from_slice(&chunk);
                }
                Some(Err(e)) => return Err(format!("{e}")),
                None => return Ok(None),
            }
        }
    }
}

/// 从缓冲区开头取出一条完整消息；不足一条时返回 None
fn take_frame(buf: &mut BytesMut) -> Option<Frame> {
    if buf.len() < HEADER {
        return None;
    }
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if len > 64 * 1024 * 1024 {
        buf.clear();
        return None;
    }
    if buf.len() < HEADER + len {
        return None;
    }
    let msg = buf.split_to(HEADER + len).freeze();
    decode(&msg.slice(HEADER..))
}

fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut r = 0u64;
    let mut shift = 0;
    loop {
        let c = *b.get(*i)?;
        *i += 1;
        if shift >= 64 {
            return None;
        }
        r |= ((c & 127) as u64) << shift;
        if c < 128 {
            return Some(r);
        }
        shift += 7;
    }
}

/// `ParamValue`：字段 1 是整数，字段 5 是字节串
fn value(w: &[u8]) -> (Option<u64>, Option<&[u8]>) {
    let (mut long, mut bytes) = (None, None);
    let mut i = 0;
    while i < w.len() {
        let Some(tag) = varint(w, &mut i) else { break };
        match tag & 7 {
            0 => {
                let Some(x) = varint(w, &mut i) else { break };
                if tag >> 3 == 1 {
                    long = Some(x);
                }
            }
            2 => {
                let Some(n) = varint(w, &mut i) else { break };
                let n = n as usize;
                let Some(part) = w.get(i..i + n) else { break };
                i += n;
                if tag >> 3 == 5 {
                    bytes = Some(part);
                }
            }
            5 => i += 4,
            1 => i += 8,
            _ => {}
        }
    }
    (long, bytes)
}

/// 解一条 `ReplyMessage`：字段 3 是键值表，键为 `data` / `flags` / `pts` / `len`
fn decode(msg: &Bytes) -> Option<Frame> {
    let (mut flags, mut pts, mut data) = (0u8, 0u64, Bytes::new());
    let mut i = 0;
    while i < msg.len() {
        let tag = varint(msg, &mut i)?;
        match tag & 7 {
            2 => {
                let n = varint(msg, &mut i)? as usize;
                let entry = msg.get(i..i + n)?;
                i += n;
                if tag >> 3 != 3 {
                    continue;
                }
                let (mut key, mut long, mut bytes) = (String::new(), None, None);
                let mut j = 0;
                while j < entry.len() {
                    let Some(tg) = varint(entry, &mut j) else { break };
                    match tg & 7 {
                        2 => {
                            let Some(m) = varint(entry, &mut j) else { break };
                            let m = m as usize;
                            let Some(part) = entry.get(j..j + m) else { break };
                            j += m;
                            match tg >> 3 {
                                1 => key = String::from_utf8_lossy(part).into_owned(),
                                2 => {
                                    let (l, b) = value(part);
                                    long = l;
                                    bytes = b;
                                }
                                _ => {}
                            }
                        }
                        0 => {
                            let Some(x) = varint(entry, &mut j) else { break };
                            if tg >> 3 == 2 {
                                long = Some(x);
                            }
                        }
                        _ => {}
                    }
                }
                match key.as_str() {
                    "flags" => flags = long.unwrap_or(0) as u8,
                    "pts" => pts = long.unwrap_or(0),
                    "data" => data = bytes.map(|part| msg.slice_ref(part)).unwrap_or_default(),
                    _ => {}
                }
            }
            0 => {
                varint(msg, &mut i)?;
            }
            5 => i += 4,
            1 => i += 8,
            _ => {}
        }
    }
    Some(Frame { flags, pts, data })
}

#[cfg(test)]
mod tests {
    use super::*;

    // 真机上的第一条消息：参数集帧（flags = 8，31 字节）
    const CONFIG: &[u8] = &[
        0x1a, 0x0b, 0x0a, 0x05, b'f', b'l', b'a', b'g', b's', 0x12, 0x02, 0x08, 0x08, 0x1a, 0x09, 0x0a, 0x03, b'l', b'e', b'n', 0x12, 0x02, 0x08,
        0x1f, 0x1a, 0x29, 0x0a, 0x04, b'd', b'a', b't', b'a', 0x12, 0x21, 0x2a, 0x1f, 0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x34, 0xac, 0xb7, 0x02,
        0x60, 0x0a, 0x89, 0x35, 0x01, 0x0d, 0x05, 0x07, 0x84, 0x02, 0x17, 0x00, 0x00, 0x00, 0x01, 0x68, 0xee, 0x33, 0xc8, 0xf0,
    ];

    #[test]
    fn decode_config_frame() {
        let f = decode(&Bytes::from_static(CONFIG)).expect("frame");
        assert_eq!(f.flags, 8);
        assert_eq!(f.data.len(), 31);
        assert_eq!(&f.data[..5], &[0, 0, 0, 1, 0x67]);
    }

    #[test]
    fn decode_multi_byte_varint() {
        // pts = 1_500_000_000（纳秒，占 5 个字节的 varint）
        let msg = [0x1a, 0x0d, 0x0a, 0x03, b'p', b't', b's', 0x12, 0x06, 0x08, 0x80, 0xde, 0xa0, 0xcb, 0x05];
        let f = decode(&Bytes::copy_from_slice(&msg)).expect("frame");
        assert_eq!(f.pts, 1_500_000_000);
        assert!(f.data.is_empty());
    }

    #[test]
    fn incomplete_message_waits_for_more_bytes() {
        let mut wire = Vec::new();
        for msg in [CONFIG, &[0x1a, 0x0b, 0x0a, 0x05, b'f', b'l', b'a', b'g', b's', 0x12, 0x02, 0x08, 0x02][..]] {
            wire.push(0);
            wire.extend_from_slice(&(msg.len() as u32).to_be_bytes());
            wire.extend_from_slice(msg);
        }
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&wire[..40]);
        assert!(take_frame(&mut buf).is_none());
        buf.extend_from_slice(&wire[40..]);
        let a = take_frame(&mut buf).expect("first");
        let b = take_frame(&mut buf).expect("second");
        assert_eq!((a.flags, b.flags), (8, 2));
        assert!(take_frame(&mut buf).is_none());
    }
}
