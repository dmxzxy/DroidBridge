//! 连边车里那台 `ScreenStreamServer` 的最小 HTTP/1.1 客户端。
//!
//! 为什么不直接用 `ureq`/`reqwest`：
//! - 服务端会校验 `Host` 与 `Origin` 是否一致（防 DNS 重绑定），我们要精确控制请求头；
//! - `/stream.bin` 是 `Transfer-Encoding: chunked` 的无限长响应，需要一个能持续吐块
//!   的流式读取器，而不是「取整个响应体」的客户端；
//! - 只连 127.0.0.1 的明文短请求，不需要 TLS / 连接池 / 重定向。
//!
//! 所有请求都带 `Connection: close`，一次请求一条连接——与对端实现一致。

use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// 一次性读入内存的响应上限（`/codec`、`/touch` 这类都是几十字节）
const REPLY_LIMIT: u64 = 8 << 20;

pub struct Reply {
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
    head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0)
}

/// `Transfer-Encoding: chunked` 的整包解码（流式解码见 [`Stream`]）
fn dechunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = find(data, b"\r\n") else { break };
        let line = String::from_utf8_lossy(&data[..pos]);
        let Ok(size) = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16) else { break };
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
    let pos = find(buf, b"\r\n\r\n").ok_or_else(|| tr!("iOS 服务返回了不完整的响应", "The iOS service sent an incomplete reply").to_string())?;
    let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
    let mut body = buf[pos + 4..].to_vec();
    let status = status_of(&head);
    if status == 0 {
        return Err(tr!("iOS 服务返回了无法解析的响应", "The iOS service sent a malformed reply").to_string());
    }
    if head.contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    Ok((status, head, body))
}

/// 发一个短请求，返回状态码与响应体。
pub async fn request(port: u16, method: &str, path: &str, body: &[u8], timeout: Duration) -> Result<Reply, String> {
    let fut = async {
        let mut sock = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| tr!("连不上 iOS 串流端口 {port}：{e}", "Cannot reach the iOS stream port {port}: {e}"))?;
        let _ = sock.set_nodelay(true);
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        sock.write_all(head.as_bytes()).await.map_err(|e| e.to_string())?;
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
            return Err(tr!("iOS 服务响应过大", "The iOS service reply was too large").to_string());
        }
        let (status, _, body) = split_reply(&buf)?;
        Ok(Reply { status, body })
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| tr!("iOS 服务响应超时", "The iOS service timed out").to_string())?
}

/// 发一个 JSON POST，要求 2xx。
pub async fn post_json(port: u16, path: &str, body: &[u8]) -> Result<(), String> {
    let r = request(port, "POST", path, body, Duration::from_secs(8)).await?;
    if (200..300).contains(&r.status) {
        Ok(())
    } else {
        Err(tr!(
            "iOS 拒绝了 {path}（HTTP {status}）",
            "iOS rejected {path} (HTTP {status})",
            path = path,
            status = r.status
        ))
    }
}

/// `/stream.bin` 的流式读取器。
pub struct Stream {
    sock: TcpStream,
    /// 已从 socket 读出、尚未消费的字节
    buf: Vec<u8>,
    eof: bool,
}

impl Stream {
    /// 连接 `/stream.bin`。返回 `(状态码, Some(流))`；非 200 时流为 `None`
    /// （串流还在启动时对端会回 503，调用方应稍后重试）。
    pub async fn open(port: u16) -> Result<(u16, Option<Stream>), String> {
        let mut sock = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| tr!("连不上 iOS 串流端口 {port}：{e}", "Cannot reach the iOS stream port {port}: {e}"))?;
        let _ = sock.set_nodelay(true);
        let req = format!("GET /stream.bin HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: */*\r\nConnection: close\r\n\r\n");
        sock.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;

        let mut buf: Vec<u8> = Vec::with_capacity(8192);
        let mut chunk = [0u8; 8192];
        loop {
            if let Some(pos) = find(&buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let status = status_of(&head);
                if status == 0 {
                    return Err(tr!("iOS 串流返回了无法解析的响应", "The iOS stream sent a malformed reply").to_string());
                }
                if status != 200 {
                    return Ok((status, None));
                }
                let rest = buf[pos + 4..].to_vec();
                return Ok((status, Some(Stream { sock, buf: rest, eof: false })));
            }
            if buf.len() > 32 * 1024 {
                return Err(tr!("iOS 串流响应头过长", "The iOS stream reply header was too large").to_string());
            }
            let n = sock.read(&mut chunk).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err(tr!("iOS 串流连接被对方关闭", "The iOS stream closed the connection").to_string());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// 读进更多字节；返回 false 表示对端关闭。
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

    /// 保证缓冲里至少有 `n` 字节（除非对端关闭）。
    async fn ensure(&mut self, n: usize) -> Result<bool, String> {
        while self.buf.len() < n {
            if !self.fill().await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// 取下一个 HTTP 分块。`None` 表示流结束。
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, String> {
        loop {
            // 1) 找分块长度行
            if let Some(pos) = find(&self.buf, b"\r\n") {
                let line = String::from_utf8_lossy(&self.buf[..pos]).to_string();
                let size = match usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16) {
                    Ok(s) => s,
                    Err(_) => return Err(tr!("iOS 串流分块长度非法", "The iOS stream sent an invalid chunk size").to_string()),
                };
                if size == 0 {
                    return Ok(None);
                }
                let start = pos + 2;
                // 2) 等整块到齐
                if self.ensure(start + size).await? {
                    let data = self.buf[start..start + size].to_vec();
                    self.buf.drain(..start + size);
                    // 3) 吃掉块尾的 CRLF（可能还在路上）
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

        // 503 是「串流还没起来」，调用方要能识别
        let raw = b"HTTP/1.1 503 Service Unavailable\r\n\r\n";
        assert_eq!(split_reply(raw).unwrap().0, 503);
    }

    #[test]
    fn status_parse() {
        assert_eq!(status_of("http/1.1 404 not found"), 404);
        assert_eq!(status_of("garbage"), 0);
    }

    /// 假扮 ScreenStreamServer：回一个 chunked 的 `/stream.bin`，一帧故意拆成两个 HTTP 块，
    /// 验证我们的流式解码器不会把「块边界」当成「帧边界」。
    #[tokio::test]
    async fn reads_chunked_stream_across_chunk_boundaries() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        // 一帧：len=4，type=1，payload="abc"
        let mut frame = 4u32.to_be_bytes().to_vec();
        frame.push(1);
        frame.extend_from_slice(b"abc");
        let expect = frame.clone();

        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = s.read(&mut req).await;
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n\r\n")
                .await
                .unwrap();
            // 第一个块：帧的前 3 字节
            s.write_all(format!("{:x}\r\n", 3).as_bytes()).await.unwrap();
            s.write_all(&frame[..3]).await.unwrap();
            s.write_all(b"\r\n").await.unwrap();
            // 第二个块：剩下的字节
            let rest = frame.len() - 3;
            s.write_all(format!("{rest:x}\r\n").as_bytes()).await.unwrap();
            s.write_all(&frame[3..]).await.unwrap();
            s.write_all(b"\r\n").await.unwrap();
            // 结束块
            s.write_all(b"0\r\n\r\n").await.unwrap();
        });

        let (status, stream) = Stream::open(port).await.unwrap();
        assert_eq!(status, 200);
        let mut s = stream.expect("200 应该有流");
        let mut got = Vec::new();
        while let Some(c) = s.next_chunk().await.unwrap() {
            got.extend_from_slice(&c);
        }
        assert_eq!(got, expect);
    }

    /// 串流没起来时对端回 503：必须能被识别，而不是当成流
    #[tokio::test]
    async fn not_ready_returns_none() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = s.read(&mut req).await;
            s.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        });
        let (status, stream) = Stream::open(port).await.unwrap();
        assert_eq!(status, 503);
        assert!(stream.is_none());
    }
}