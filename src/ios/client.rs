//! Minimal HTTP/1.1 client for the iOS sidecar `ScreenStreamServer` on `127.0.0.1:<port>`.
//!
//! Uses direct TCP sockets so we control `Host` headers and stream chunked `/stream.bin`
//! access units without buffering the entire response.

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const REPLY_LIMIT: u64 = 8 << 20;
pub(super) const MAX_FRAME: usize = 32 << 20;

pub(super) struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn status_of(head: &str) -> u16 {
    head.split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn dechunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = find(data, b"\r\n") else {
            break;
        };
        let line = String::from_utf8_lossy(&data[..pos]);
        let Ok(size) = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
        else {
            break;
        };
        if size == 0 {
            break;
        }
        let start = pos + 2;
        if data.len() < start + size {
            out.extend_from_slice(&data[start..]);
            break;
        }
        out.extend_from_slice(&data[start..start + size]);
        data = &data[(start + size + 2).min(data.len())..];
    }
    out
}

fn split_reply(buf: &[u8]) -> Result<(u16, String, Vec<u8>), String> {
    let pos = find(buf, b"\r\n\r\n").ok_or_else(|| {
        crate::tr!(
            "iOS 串流服务返回了不完整的响应",
            "The iOS stream service sent an incomplete reply"
        )
    })?;
    let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
    let mut body = buf[pos + 4..].to_vec();
    let status = status_of(&head);
    if status == 0 {
        return Err(crate::tr!(
            "iOS 串流服务返回了无法解析的响应",
            "The iOS stream service sent a malformed reply"
        ));
    }
    if head.contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    Ok((status, head, body))
}

pub(super) async fn request(
    port: u16,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
) -> Result<Reply, String> {
    let fut = async {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).await.map_err(|e| {
            crate::tr!(
                "连不上 iOS 串流端口 {port}：{e}",
                "Cannot reach the iOS stream port {port}: {e}"
            )
        })?;
        let _ = sock.set_nodelay(true);
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        sock.write_all(head.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        if !body.is_empty() {
            sock.write_all(body).await.map_err(|e| e.to_string())?;
        }
        let mut buf = Vec::with_capacity(1024);
        (&mut sock)
            .take(REPLY_LIMIT + 1)
            .read_to_end(&mut buf)
            .await
            .map_err(|e| e.to_string())?;
        if buf.len() as u64 > REPLY_LIMIT {
            return Err(crate::tr!(
                "iOS 串流服务响应过大",
                "The iOS stream service reply was too large"
            ));
        }
        let (status, _, body) = split_reply(&buf)?;
        Ok(Reply { status, body })
    };
    tokio::time::timeout(timeout, fut).await.map_err(|_| {
        crate::tr!(
            "iOS 串流服务响应超时",
            "The iOS stream service timed out"
        )
    })?
}

pub(super) async fn post_json(port: u16, path: &str, body: &[u8]) -> Result<(), String> {
    let r = request(port, "POST", path, body, Duration::from_secs(8)).await?;
    if (200..300).contains(&r.status) {
        Ok(())
    } else {
        let status = r.status;
        Err(crate::tr!(
            "iOS 拒绝了 {path}（HTTP {status}）",
            "iOS rejected {path} (HTTP {status})"
        ))
    }
}

/// Chunked streaming reader for `/stream.bin`.
pub(super) struct Stream {
    sock: TcpStream,
    buf: Vec<u8>,
    eof: bool,
}

impl Stream {
    pub(super) async fn open(port: u16) -> Result<(u16, Option<Stream>), String> {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).await.map_err(|e| {
            crate::tr!(
                "连不上 iOS 串流端口 {port}：{e}",
                "Cannot reach the iOS stream port {port}: {e}"
            )
        })?;
        let _ = sock.set_nodelay(true);
        let req = format!(
            "GET /stream.bin HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        sock.write_all(req.as_bytes())
            .await
            .map_err(|e| e.to_string())?;

        let mut buf: Vec<u8> = Vec::with_capacity(8192);
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(pos) = find(&buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let status = status_of(&head);
                if status == 0 {
                    return Err(crate::tr!(
                        "iOS 串流返回了无法解析的响应",
                        "The iOS stream sent a malformed reply"
                    ));
                }
                if status != 200 {
                    return Ok((status, None));
                }
                let rest = buf[pos + 4..].to_vec();
                return Ok((
                    status,
                    Some(Stream {
                        sock,
                        buf: rest,
                        eof: false,
                    }),
                ));
            }
            if buf.len() > 32 * 1024 {
                return Err(crate::tr!(
                    "iOS 串流响应头过长",
                    "The iOS stream reply header was too large"
                ));
            }
            let n = sock.read(&mut chunk).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err(crate::tr!(
                    "iOS 串流连接被对方关闭",
                    "The iOS stream closed the connection"
                ));
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    async fn fill(&mut self) -> Result<bool, String> {
        if self.eof {
            return Ok(false);
        }
        let mut chunk = [0u8; 16 * 1024];
        let n = self.sock.read(&mut chunk).await.map_err(|e| e.to_string())?;
        if n == 0 {
            self.eof = true;
            return Ok(false);
        }
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(true)
    }

    async fn ensure(&mut self, n: usize) -> Result<bool, String> {
        while self.buf.len() < n {
            if !self.fill().await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, String> {
        loop {
            if let Some(pos) = find(&self.buf, b"\r\n") {
                let line = String::from_utf8_lossy(&self.buf[..pos]).to_string();
                let size = match usize::from_str_radix(
                    line.split(';').next().unwrap_or("").trim(),
                    16,
                ) {
                    Ok(s) => s,
                    Err(_) => {
                        return Err(crate::tr!(
                            "iOS 串流分块长度非法",
                            "The iOS stream sent an invalid chunk size"
                        ));
                    }
                };
                if size == 0 {
                    return Ok(None);
                }
                let start = pos + 2;
                if self.ensure(start + size).await? {
                    let data = self.buf[start..start + size].to_vec();
                    self.buf.drain(..start + size);
                    if self.ensure(2).await? && self.buf.starts_with(b"\r\n") {
                        self.buf.drain(..2);
                    }
                    return Ok(Some(data));
                }
                return Ok(None);
            }
            if !self.fill().await? {
                return Ok(None);
            }
        }
    }
}

/// Extract one length-prefixed frame `[len u32 BE][type u8][payload]` (`len` includes `type`).
pub(super) fn take_frame(acc: &mut Vec<u8>) -> Result<Option<(u8, Vec<u8>)>, String> {
    if acc.len() < 5 {
        return Ok(None);
    }
    let len = u32::from_be_bytes([acc[0], acc[1], acc[2], acc[3]]) as usize;
    if !(1..=MAX_FRAME).contains(&len) {
        return Err(format!("bogus frame length {len}"));
    }
    if acc.len() < 4 + len {
        return Ok(None);
    }
    let ty = acc[4];
    let payload = acc[5..4 + len].to_vec();
    acc.drain(..4 + len);
    Ok(Some((ty, payload)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_dechunks() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"a\":1}";
        let (status, _, body) = split_reply(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"{\"a\":1}");

        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        let (status, _, body) = split_reply(raw).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"abcde");

        let raw = b"HTTP/1.1 503 Service Unavailable\r\n\r\n";
        assert_eq!(split_reply(raw).unwrap().0, 503);
    }

    #[test]
    fn parses_stream_frames() {
        let mut acc = Vec::new();
        acc.extend_from_slice(&4u32.to_be_bytes());
        acc.push(0);
        acc.extend_from_slice(b"abc");
        acc.extend_from_slice(&2u32.to_be_bytes());
        acc.push(4);
        assert_eq!(take_frame(&mut acc).unwrap(), Some((0, b"abc".to_vec())));
        assert_eq!(take_frame(&mut acc).unwrap(), None);
        acc.push(b'}');
        assert_eq!(take_frame(&mut acc).unwrap(), Some((4, b"}".to_vec())));
        assert!(acc.is_empty());
    }
}
