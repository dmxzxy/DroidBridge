//! 远程电脑（其他 DroidBridge 节点）管理与中转。

use crate::util::{parse_query, url_encode};
use axum::extract::ws::{Message as AMsg, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, RwLock};
use tokio_tungstenite::tungstenite::Message as TMsg;

/// 连接远程节点得到的 WebSocket（TLS 未启用，只有明文流）
pub type WsClient = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

pub const DEFAULT_PORT: u16 = 8730;

/// 一次性读入内存的对端响应上限（流式下载不走这里）
const RESPONSE_LIMIT: u64 = 64 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    pub id: String,
    pub name: String,
    /// host:port
    pub addr: String,
    #[serde(default)]
    pub token: Option<String>,
    /// 通过 SSH 安装时使用的登录方式（不含密码），用于一键更新
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshInfo>,
    /// 用跨网络地址（如 tailcat 地址）连接：对方的地址；本机为它保持一个转发进程，`addr` 是本机的转发端口
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SshInfo {
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    /// agent / password / key
    #[serde(default)]
    pub auth: String,
    #[serde(default)]
    pub key_file: String,
    /// 保存的令牌是安装时用 --token 设置的固定令牌（更新时沿用）；false 为授权得到的专属令牌
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_token: Option<bool>,
}

#[derive(Serialize)]
pub struct PeerPublic {
    pub id: String,
    pub name: String,
    pub addr: String,
    pub has_token: bool,
    pub ssh: Option<SshInfo>,
    /// 跨网络连接的状态（由 list_peers 填入）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<LinkInfo>,
}

/// 跨网络连接的状态
#[derive(Serialize, Clone)]
pub struct LinkInfo {
    /// 实现名字：tailcat
    pub kind: &'static str,
    /// starting / running / failed
    pub state: String,
    pub error: Option<String>,
    /// 对方的跨网络地址（只给有管理权限的调用者）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// 连接走的路径：direct / relay / unknown
    pub path: String,
    /// 走中继时的投屏上限 [码率, 帧率]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_limits: Option<Vec<u32>>,
}

pub struct PeerStore {
    path: PathBuf,
    peers: RwLock<Vec<Peer>>,
}

impl PeerStore {
    pub fn load(path: PathBuf) -> Self {
        let peers = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<Peer>>(&b).ok())
            .unwrap_or_default();
        Self { path, peers: RwLock::new(peers) }
    }

    async fn save(&self, peers: &[Peer]) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(peers).map_err(|e| e.to_string())?;
        if let Some(dir) = self.path.parent() {
            let _ = tokio::fs::create_dir_all(dir).await;
        }
        tokio::fs::write(&self.path, data).await.map_err(|e| tr!("保存 peers.json 失败：{e}", "Failed to save peers.json: {e}"))
    }

    pub async fn list(&self) -> Vec<PeerPublic> {
        self.peers
            .read()
            .await
            .iter()
            .map(|p| PeerPublic {
                id: p.id.clone(),
                name: p.name.clone(),
                addr: p.addr.clone(),
                has_token: p.token.as_deref().is_some_and(|t| !t.is_empty()),
                ssh: p.ssh.clone(),
                link: None,
            })
            .collect()
    }

    /// 全部记录（含令牌与跨网络地址），只在本机内部使用
    pub async fn list_all(&self) -> Vec<Peer> {
        self.peers.read().await.clone()
    }

    pub async fn get(&self, id: &str) -> Option<Peer> {
        self.peers.read().await.iter().find(|p| p.id == id).cloned()
    }

    pub async fn upsert(&self, peer: Peer) -> Result<(), String> {
        let mut peers = self.peers.write().await;
        if let Some(p) = peers.iter_mut().find(|p| p.id == peer.id || p.addr == peer.addr) {
            let ssh = peer.ssh.clone().or_else(|| p.ssh.clone());
            *p = Peer { ssh, ..peer };
        } else {
            peers.push(peer);
        }
        self.save(&peers).await
    }

    pub async fn update(&self, peer: Peer) -> Result<(), String> {
        let mut peers = self.peers.write().await;
        if peers.iter().any(|p| p.id != peer.id && p.addr == peer.addr) {
            return Err(tr!("该地址已在列表中", "This address is already in the list"));
        }
        let Some(p) = peers.iter_mut().find(|p| p.id == peer.id) else {
            return Err(tr!("远程电脑不存在", "Remote computer not found"));
        };
        let ssh = peer.ssh.clone().or_else(|| p.ssh.clone());
        *p = Peer { ssh, ..peer };
        self.save(&peers).await
    }

    /// 记录 SSH 登录方式（按地址）
    pub async fn set_ssh(&self, addr: &str, ssh: SshInfo) {
        let mut peers = self.peers.write().await;
        if let Some(p) = peers.iter_mut().find(|p| p.addr == addr) {
            p.ssh = Some(ssh);
            let _ = self.save(&peers).await;
        }
    }

    pub async fn remove(&self, id: &str) -> Result<bool, String> {
        let mut peers = self.peers.write().await;
        let before = peers.len();
        peers.retain(|p| p.id != id);
        let removed = peers.len() != before;
        self.save(&peers).await?;
        Ok(removed)
    }
}

/// "http://192.168.1.20:8730/" -> "192.168.1.20:8730"；缺省端口补 8730
pub fn normalize_addr(s: &str) -> Result<String, String> {
    let mut a = s.trim();
    for prefix in ["http://", "https://", "ws://", "wss://"] {
        if let Some(rest) = a.strip_prefix(prefix) {
            a = rest;
        }
    }
    let a = a.split('/').next().unwrap_or("").trim();
    if a.is_empty() {
        return Err(tr!("地址不能为空", "Address is required"));
    }
    if a.contains(' ') {
        return Err(tr!("地址格式不正确", "Invalid address"));
    }
    let has_port = if a.starts_with('[') {
        a.contains("]:")
    } else {
        a.matches(':').count() == 1
    };
    Ok(if has_port { a.to_string() } else { format!("{a}:{DEFAULT_PORT}") })
}

/// 对端令牌（去掉空白与控制字符，避免写进请求头）
fn bearer(token: &Option<String>) -> Option<&str> {
    token.as_deref().map(str::trim).filter(|t| !t.is_empty() && !t.chars().any(char::is_control))
}

/// 请求对端的认证头：令牌只放在头里，不写进 URL（明文 HTTP 的 URL 会留在日志中）
fn auth_header(token: &Option<String>) -> String {
    bearer(token).map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"))
}

/// 极简 HTTP/1.1 GET（对端是 DroidBridge，返回 JSON），返回 (状态码, body)
pub async fn http_get(addr: &str, path: &str) -> Result<(u16, Vec<u8>), String> {
    http_request(addr, "GET", path, &[], Duration::from_secs(8)).await
}

/// 带令牌的请求：令牌放在 Authorization 头里，不写进 URL
pub async fn http_request_token(addr: &str, method: &str, path: &str, token: Option<&str>, body: &[u8], total: Duration) -> Result<(u16, Vec<u8>), String> {
    let (code, _head, body) = send_request(addr, method, path, &auth_header(&token.map(String::from)), body, total).await?;
    Ok((code, body))
}

pub async fn http_request(
    addr: &str,
    method: &str,
    path: &str,
    body: &[u8],
    total: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let (code, _head, body) = send_request(addr, method, path, "", body, total).await?;
    Ok((code, body))
}

/// 发一个 HTTP/1.1 请求，返回 (状态码, 小写化的响应头, body)。
/// `extra` 是额外的请求头（每行以 `\r\n` 结尾，可以带一个末尾换行）。
async fn send_request(addr: &str, method: &str, path: &str, extra: &str, body: &[u8], total: Duration) -> Result<(u16, String, Vec<u8>), String> {
    let fut = async {
        let mut s = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(addr))
            .await
            .map_err(|_| tr!("连接 {addr} 超时", "Connection to {addr} timed out"))?
            .map_err(|e| tr!("无法连接 {addr}：{e}", "Cannot connect to {addr}: {e}"))?;
        let extra = extra.trim_end_matches(['\r', '\n']);
        let extra = if extra.is_empty() { String::new() } else { format!("{extra}\r\n") };
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nX-Lang: {}\r\n{extra}Content-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            crate::i18n::code(),
            if body.first() == Some(&b'{') { "application/json" } else { "application/octet-stream" },
            body.len()
        );
        s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
        if !body.is_empty() {
            s.write_all(body).await.map_err(|e| e.to_string())?;
        }
        let mut buf = Vec::new();
        (&mut s).take(RESPONSE_LIMIT + 1).read_to_end(&mut buf).await.map_err(|e| e.to_string())?;
        if buf.len() as u64 > RESPONSE_LIMIT {
            return Err(tr!("对端响应超过 {} MB 上限", "Response exceeds the {} MB limit", RESPONSE_LIMIT >> 20));
        }
        Ok::<_, String>(buf)
    };
    let buf = tokio::time::timeout(total, fut)
        .await
        .map_err(|_| tr!("请求 {addr} 超时", "Request to {addr} timed out"))??;
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| tr!("对端响应格式错误", "Malformed response"))?;
    let head = String::from_utf8_lossy(&buf[..split]).to_ascii_lowercase();
    let mut body = buf[split + 4..].to_vec();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| tr!("对端响应格式错误", "Malformed response"))?;
    if head.contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    Ok((status, head, body))
}

fn content_type_of(head: &str) -> String {
    head.lines()
        .find_map(|l| l.strip_prefix("content-type:"))
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| "application/octet-stream".into())
}

fn dechunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = data.windows(2).position(|w| w == b"\r\n") else { break };
        let size_s = String::from_utf8_lossy(&data[..pos]);
        let Ok(size) = usize::from_str_radix(size_s.split(';').next().unwrap_or("").trim(), 16) else { break };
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

pub async fn get_json(peer: &Peer, path: &str) -> Result<serde_json::Value, String> {
    let (code, _head, body) = send_request(&peer.addr, "GET", path, &auth_header(&peer.token), b"", Duration::from_secs(8)).await?;
    parse_json_reply(code, &body)
}

/// 把文件转发到远程节点：endpoint 为 "/api/push"（安装 APK / 传到 Download）或 "/api/files/upload"（传到指定目录）
pub async fn post_file(peer: &Peer, endpoint: &str, query: &str, body: &[u8]) -> Result<serde_json::Value, String> {
    let path = format!("{endpoint}?{query}");
    let (code, _head, resp) = send_request(&peer.addr, "POST", &path, &auth_header(&peer.token), body, Duration::from_secs(600)).await?;
    parse_json_reply(code, &resp)
}

/// 将 HTTP 请求体流式写入本机临时文件（恒定内存开销，出错或 0 字节时自动清理临时文件）
/// 推送到设备的单个文件上限
pub const PUSH_MAX: u64 = 4 << 30;
/// 文件管理与插件上传的单个文件上限
pub const UPLOAD_MAX: u64 = 2 << 30;

/// 把请求体流式写入文件，超过 `limit` 字节时中止并删除文件
pub async fn save_body_to_file(body: axum::body::Body, dest: &std::path::Path, limit: u64) -> Result<u64, String> {
    let mut stream = body.into_data_stream();
    let mut f = tokio::fs::File::create(dest)
        .await
        .map_err(|e| tr!("保存文件失败：{e}", "Failed to save the file: {e}"))?;
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => {
                if bytes.is_empty() {
                    continue;
                }
                if let Err(e) = f.write_all(&bytes).await {
                    drop(f);
                    let _ = tokio::fs::remove_file(dest).await;
                    return Err(tr!("写入临时文件失败：{e}", "Cannot write the temporary file: {e}"));
                }
                total += bytes.len() as u64;
                if total > limit {
                    drop(f);
                    let _ = tokio::fs::remove_file(dest).await;
                    return Err(tr!("文件超过 {} MB 上限", "File exceeds the {} MB limit", limit >> 20));
                }
            }
            Err(e) => {
                drop(f);
                let _ = tokio::fs::remove_file(dest).await;
                return Err(tr!("读取上传数据流中断：{e}", "Upload stream interrupted: {e}"));
            }
        }
    }
    if let Err(e) = f.flush().await {
        drop(f);
        let _ = tokio::fs::remove_file(dest).await;
        return Err(e.to_string());
    }
    drop(f);
    if total == 0 {
        let _ = tokio::fs::remove_file(dest).await;
    }
    Ok(total)
}

/// 从已建立连接并写完请求体的 TcpStream 读取对端 HTTP 响应头与小响应体
async fn read_http_reply(s: &mut TcpStream) -> Result<(u16, String, Vec<u8>), String> {
    let mut buf = Vec::new();
    s.take(RESPONSE_LIMIT + 1).read_to_end(&mut buf).await.map_err(|e| e.to_string())?;
    if buf.len() as u64 > RESPONSE_LIMIT {
        return Err(tr!("对端响应超过 {} MB 上限", "Response exceeds the {} MB limit", RESPONSE_LIMIT >> 20));
    }
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| tr!("对端响应格式错误", "Malformed response"))?;
    let head = String::from_utf8_lossy(&buf[..split]).to_ascii_lowercase();
    let mut body = buf[split + 4..].to_vec();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| tr!("对端响应格式错误", "Malformed response"))?;
    if head.contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    Ok((status, head, body))
}

/// 将浏览器传入的 `axum::body::Body` 流式转发到远程节点（已知长度走 `Content-Length`，未知走 `Transfer-Encoding: chunked`，不落盘且不缓冲整包）
pub async fn post_body_stream(
    peer: &Peer,
    path_query: &str,
    headers: &[(&str, &str)],
    content_len: Option<u64>,
    body: axum::body::Body,
    total: Duration,
) -> Result<serde_json::Value, String> {
    let addr = &peer.addr;
    let mut extra = auth_header(&peer.token);
    for (k, v) in headers {
        extra.push_str(&format!("{k}: {v}\r\n"));
    }
    let fut = async {
        let mut s = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
            .await
            .map_err(|_| tr!("连接 {addr} 超时", "Connection to {addr} timed out"))?
            .map_err(|e| tr!("无法连接 {addr}：{e}", "Cannot connect to {addr}: {e}"))?;
        let framing = match content_len {
            Some(n) => format!("Content-Length: {n}\r\n"),
            None => "Transfer-Encoding: chunked\r\n".to_string(),
        };
        let req = format!(
            "POST {path_query} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nX-Lang: {}\r\n{extra}Content-Type: application/octet-stream\r\n{framing}Connection: close\r\n\r\n",
            crate::i18n::code(),
        );
        s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
        let mut stream = body.into_data_stream();
        let mut sent = 0u64;
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| e.to_string())?;
            if bytes.is_empty() {
                continue;
            }
            sent += bytes.len() as u64;
            if content_len.is_some() {
                s.write_all(&bytes).await.map_err(|e| e.to_string())?;
            } else {
                let hdr = format!("{:x}\r\n", bytes.len());
                s.write_all(hdr.as_bytes()).await.map_err(|e| e.to_string())?;
                s.write_all(&bytes).await.map_err(|e| e.to_string())?;
                s.write_all(b"\r\n").await.map_err(|e| e.to_string())?;
            }
        }
        if content_len.is_none() {
            s.write_all(b"0\r\n\r\n").await.map_err(|e| e.to_string())?;
        }
        if sent == 0 && content_len == Some(0) {
            return Err(tr!("文件为空", "File is empty"));
        }
        read_http_reply(&mut s).await
    };
    let (code, _head, resp) = tokio::time::timeout(total, fut)
        .await
        .map_err(|_| tr!("请求 {addr} 超时", "Request to {addr} timed out"))??;
    parse_json_reply(code, &resp)
}

/// 将本机磁盘上的文件流式发送到远程节点（供插件远程 `push` / `install` 大 APK 使用，零内存缓冲）
pub async fn send_file_ex(
    peer: &Peer,
    method: &str,
    path_query: &str,
    headers: &[(&str, &str)],
    file_path: &std::path::Path,
    total: Duration,
) -> Result<(u16, String, Vec<u8>), String> {
    let addr = &peer.addr;
    let mut extra = auth_header(&peer.token);
    for (k, v) in headers {
        extra.push_str(&format!("{k}: {v}\r\n"));
    }
    let mut file = tokio::fs::File::open(file_path).await.map_err(|e| {
        let p = file_path.display();
        tr!("无法读取 {p}：{e}", "Cannot read {p}: {e}")
    })?;
    let len = file.metadata().await.map_err(|e| e.to_string())?.len();
    let fut = async {
        let mut s = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
            .await
            .map_err(|_| tr!("连接 {addr} 超时", "Connection to {addr} timed out"))?
            .map_err(|e| tr!("无法连接 {addr}：{e}", "Cannot connect to {addr}: {e}"))?;
        let req = format!(
            "{method} {path_query} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nX-Lang: {}\r\n{extra}Content-Type: application/octet-stream\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n",
            crate::i18n::code(),
        );
        s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
        tokio::io::copy(&mut file, &mut s).await.map_err(|e| e.to_string())?;
        read_http_reply(&mut s).await
    };
    let (code, head, resp) = tokio::time::timeout(total, fut)
        .await
        .map_err(|_| tr!("请求 {addr} 超时", "Request to {addr} timed out"))??;
    Ok((code, content_type_of(&head), resp))
}

/// 流式代理远程节点的文件下载响应（保留 `Content-Disposition` / `Content-Length` 头，按 64 KB 分块转发，大文件不占内存）
pub async fn forward_download_stream(peer: &Peer, path_query: &str, timeout: Duration) -> Result<axum::response::Response, String> {
    use axum::response::IntoResponse;
    let addr = &peer.addr;
    let auth = auth_header(&peer.token);
    let (mut s, raw_head, prefix) = tokio::time::timeout(timeout, async {
        let mut s = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
            .await
            .map_err(|_| tr!("连接 {addr} 超时", "Connection to {addr} timed out"))?
            .map_err(|e| tr!("无法连接 {addr}：{e}", "Cannot connect to {addr}: {e}"))?;
        let req = format!(
            "GET {path_query} HTTP/1.1\r\nHost: {addr}\r\nX-Lang: {}\r\n{auth}Connection: close\r\n\r\n",
            crate::i18n::code(),
        );
        s.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
        let mut hdr_buf = Vec::with_capacity(2048);
        let mut chunk = [0u8; 2048];
        loop {
            let n = s.read(&mut chunk).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err(tr!("对端响应格式错误", "Malformed response"));
            }
            hdr_buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&hdr_buf[..pos]).to_string();
                let rem = hdr_buf[pos + 4..].to_vec();
                return Ok((s, head, rem));
            }
            if hdr_buf.len() > 32 * 1024 {
                return Err(tr!("对端响应头过长", "Response header too large"));
            }
        }
    })
    .await
    .map_err(|_| tr!("请求 {addr} 超时", "Request to {addr} timed out"))??;

    let lower = raw_head.to_ascii_lowercase();
    let status: u16 = lower
        .split_whitespace()
        .nth(1)
        .and_then(|x| x.parse().ok())
        .ok_or_else(|| tr!("对端响应格式错误", "Malformed response"))?;

    if status >= 400 || lower.contains("transfer-encoding: chunked") {
        let mut body = prefix;
        s.read_to_end(&mut body).await.map_err(|e| e.to_string())?;
        if lower.contains("transfer-encoding: chunked") {
            body = dechunk(&body);
        }
        return Ok(crate::peer_reply(status, content_type_of(&lower), body));
    }

    let mut resp_headers = axum::http::HeaderMap::new();
    for line in raw_head.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else { continue };
        let kl = k.trim().to_ascii_lowercase();
        if matches!(kl.as_str(), "content-type" | "content-length" | "content-disposition") {
            if let (Ok(hn), Ok(hv)) = (axum::http::HeaderName::from_bytes(kl.as_bytes()), axum::http::HeaderValue::from_str(v.trim())) {
                resp_headers.insert(hn, hv);
            }
        }
    }
    let stream = futures_util::stream::unfold((Some(prefix), s), |(mut first, mut sock)| async move {
        if let Some(p) = first.take() {
            if !p.is_empty() {
                return Some((Ok::<Vec<u8>, std::io::Error>(p), (None, sock)));
            }
        }
        let mut buf = vec![0u8; 64 * 1024];
        match sock.read(&mut buf).await {
            Ok(0) | Err(_) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(buf), (None, sock)))
            }
        }
    });
    let code = axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::OK);
    Ok((code, resp_headers, axum::body::Body::from_stream(stream)).into_response())
}

/// GET 转发并保留 Content-Type（图片等二进制内容）
pub async fn forward_raw(peer: &Peer, path_query: &str, timeout: Duration) -> Result<(u16, String, Vec<u8>), String> {
    forward_ex(peer, "GET", path_query, &[], b"", timeout).await
}

/// 转发请求并返回 (状态码, Content-Type, body)：可以带自定义请求头与二进制 body
pub async fn forward_ex(
    peer: &Peer,
    method: &str,
    path_query: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
) -> Result<(u16, String, Vec<u8>), String> {
    let mut extra = auth_header(&peer.token);
    for (k, v) in headers {
        extra.push_str(&format!("{k}: {v}\r\n"));
    }
    let (code, head, body) = send_request(&peer.addr, method, path_query, &extra, body, timeout).await?;
    Ok((code, content_type_of(&head), body))
}

/// 把请求原样转发给远程节点（自动附加令牌），返回 (状态码, body)
pub async fn forward(peer: &Peer, method: &str, path_query: &str, body: &[u8], timeout: Duration) -> Result<(u16, Vec<u8>), String> {
    let (code, _head, body) = send_request(&peer.addr, method, path_query, &auth_header(&peer.token), body, timeout).await?;
    Ok((code, body))
}

/// 连接远程节点的 WebSocket 请求（令牌放在 Authorization 头里，`path_query` 以 `/` 开头）
fn ws_request(addr: &str, path_query: &str, token: &Option<String>) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = format!("ws://{addr}{path_query}");
    let mut req = url.into_client_request().map_err(|e| tr!("连接远程电脑失败：{e}", "Cannot connect to remote computer: {e}"))?;
    if let Some(t) = bearer(token) {
        let v = axum::http::HeaderValue::from_str(&format!("Bearer {t}")).map_err(|_| tr!("令牌格式不正确", "Invalid token"))?;
        req.headers_mut().insert(axum::http::header::AUTHORIZATION, v);
    }
    Ok(req)
}

/// 作为客户端连接远程节点的 WebSocket（自动附加令牌；`path_query` 以 `/` 开头）
pub async fn ws_connect(peer: &Peer, path_query: &str) -> Result<WsClient, String> {
    let req = ws_request(&peer.addr, path_query, &peer.token)?;
    let n = &peer.name;
    match tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async_with_config(req, None, true)).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(tr!("连接远程电脑 {n} 失败：{e}", "Cannot connect to remote computer {n}: {e}")),
        Err(_) => Err(tr!("连接远程电脑 {n} 超时", "Connection to remote computer {n} timed out")),
    }
}

fn parse_json_reply(code: u16, body: &[u8]) -> Result<serde_json::Value, String> {
    let v: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| tr!("对端返回非 JSON（HTTP {code}），确认对方运行的是 DroidBridge", "Unexpected non-JSON response (HTTP {code}); is the other side running DroidBridge?"))?;
    if code == 401 {
        return Err(tr!("对方电脑尚未授权本机（或令牌错误）", "Not authorized by the remote computer (or wrong token)"));
    }
    if code >= 400 {
        return Err(v.get("error").and_then(|e| e.as_str()).map(String::from).unwrap_or_else(|| tr!("对端错误", "Remote error")));
    }
    Ok(v)
}

/// 把本地浏览器的 WebSocket 与远程节点的同名接口（/ws/stream、/ws/logcat）双向桥接
pub async fn proxy_ws(socket: WebSocket, peer: Peer, path: &'static str, raw_query: Option<String>) {
    proxy_ws_with_ctl(socket, peer, path, raw_query, None).await;
}

/// 下游队列容量：积压到这么多条就丢视频帧
const RELAY_QUEUE: usize = 32;
/// 丢帧后请求关键帧的起始间隔
const KEY_BACKOFF_MIN: Duration = Duration::from_secs(1);
/// 丢帧后请求关键帧的最大间隔
const KEY_BACKOFF_MAX: Duration = Duration::from_secs(16);
/// 恢复正常后稳定多久才把退避时间重置
const KEY_STABLE: Duration = Duration::from_secs(10);

/// 下游收到的二进制消息类别（首字节 flags：bit0 配置包，bit1 关键帧，bit2 声音）
#[derive(Debug, Clone, Copy, PartialEq)]
enum Frame {
    /// 配置包与关键帧：必须送达；`resume` 表示送达后可以结束视频丢帧
    Config { resume: bool },
    /// 声音数据：队列满时直接丢，与视频丢帧无关
    Audio,
    /// 视频非关键帧：跟不上时可以丢
    Delta,
}

fn frame_kind(flags: u8) -> Frame {
    if flags & 0x01 != 0 {
        // 配置包丢失后解码器无法恢复（声音配置包也一样），必须可靠送达；
        // 但只有视频配置包能结束视频丢帧
        Frame::Config { resume: flags & 0x04 == 0 }
    } else if flags & 0x02 != 0 {
        Frame::Config { resume: true }
    } else if flags & 0x04 != 0 {
        Frame::Audio
    } else {
        Frame::Delta
    }
}

/// 下游丢帧时请求关键帧的退避：1 秒起，每次请求翻倍，最多 16 秒；稳定 10 秒后回到 1 秒
#[derive(Debug, Clone, Copy)]
struct KeyBackoff {
    next_at: Instant,
    interval: Duration,
    stable_since: Option<Instant>,
}

impl Default for KeyBackoff {
    fn default() -> Self {
        Self { next_at: Instant::now(), interval: KEY_BACKOFF_MIN, stable_since: None }
    }
}

impl KeyBackoff {
    /// 该不该请求关键帧：退避时间已到，且下游队列已经腾出空间
    fn request(&mut self, now: Instant, capacity: usize) -> bool {
        if now < self.next_at || capacity < RELAY_QUEUE / 2 {
            return false;
        }
        self.next_at = now + self.interval;
        self.interval = (self.interval * 2).min(KEY_BACKOFF_MAX);
        self.stable_since = None;
        true
    }

    /// 没有在丢帧：稳定一段时间后把退避时间重置
    fn recovered(&mut self, now: Instant) {
        let since = *self.stable_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= KEY_STABLE {
            self.interval = KEY_BACKOFF_MIN;
            self.next_at = now;
            self.stable_since = None;
        }
    }
}

/// 向上游请求关键帧，请求体与浏览器发的一致
fn request_key(tx: &mpsc::Sender<()>) {
    let _ = tx.try_send(());
}

/// 双向桥接远程 WebSocket；当 `ctl_tap` 为 `Some((state, dev_id))` 时同步旁路捕获浏览器发往远程投屏的控制指令供本机插件监听
pub async fn proxy_ws_with_ctl(
    socket: WebSocket,
    peer: Peer,
    path: &'static str,
    raw_query: Option<String>,
    ctl_tap: Option<(std::sync::Arc<crate::AppState>, String)>,
) {
    let q = parse_query(raw_query.as_deref());
    let mut parts = Vec::new();
    for (k, v) in q.iter() {
        if k == "peer" || k == "token" {
            continue;
        }
        parts.push(format!("{}={}", url_encode(k), url_encode(v)));
    }
    let path = format!("{path}?{}", parts.join("&"));

    let (mut ctx, mut crx) = socket.split();
    let remote = match ws_connect(&peer, &path).await {
        Ok(ws) => ws,
        Err(e) => {
            let msg = serde_json::json!({"type":"error","msg":e});
            let _ = ctx.send(AMsg::Text(msg.to_string().into())).await;
            return;
        }
    };
    let (mut rtx, mut rrx) = remote.split();
    let session_sz = std::sync::Arc::new(std::sync::Mutex::new(None::<(u32, u32)>));
    let session_up = session_sz.clone();
    let has_tap = ctl_tap.is_some();
    // 群控同步到这台远程设备的指令（按当前画面尺寸换算坐标后写进同一条连接）
    let (mut relay_rx, relay_tx) = match &ctl_tap {
        Some((st, dev_id)) => {
            let (rx, tx) = st.plugins.remote_attach(dev_id);
            (Some(rx), Some(tx))
        }
        None => (None, None),
    };

    // 下游写任务：远程 → 浏览器，每轮把已排队的消息一次性写出
    let (dq_tx, mut dq_rx) = mpsc::channel::<AMsg>(RELAY_QUEUE);
    let writer = tokio::spawn(async move {
        'outer: while let Some(m) = dq_rx.recv().await {
            if ctx.feed(m).await.is_err() {
                break;
            }
            while let Ok(m) = dq_rx.try_recv() {
                if ctx.feed(m).await.is_err() {
                    break 'outer;
                }
            }
            if ctx.flush().await.is_err() {
                break;
            }
        }
        let _ = ctx.close().await;
    });
    // 丢帧后由 up 向上游请求关键帧
    let (key_tx, mut key_rx) = mpsc::channel::<()>(4);

    let up = async {
        loop {
            let m = tokio::select! {
                m = crx.next() => match m {
                    Some(Ok(m)) => m,
                    _ => break,
                },
                Some(ctl) = async { match relay_rx.as_mut() { Some(rx) => rx.recv().await, None => std::future::pending().await } } => {
                    let sz = *session_up.lock().unwrap();
                    let ctl = match sz { Some((w, h)) => ctl.scale(w, h), None => continue };
                    let Ok(text) = serde_json::to_string(&ctl) else { continue };
                    if rtx.send(TMsg::Text(text.into())).await.is_err() {
                        break;
                    }
                    continue;
                }
                // 下游丢了视频帧：请远程节点尽快给出关键帧
                Some(_) = key_rx.recv() => {
                    let req = serde_json::json!({"t":"cmd","name":"reset_video"}).to_string();
                    if rtx.send(TMsg::Text(req.into())).await.is_err() {
                        break;
                    }
                    continue;
                }
            };
            let mut tap_ctl = None;
            let tm = match m {
                AMsg::Text(t) => {
                    if ctl_tap.is_some() {
                        if let Ok(ctl) = serde_json::from_str::<crate::control::Ctl>(t.as_str()) {
                            if !matches!(&ctl, crate::control::Ctl::Cmd { name } if name == "reset_video") {
                                tap_ctl = Some(ctl);
                            }
                        }
                    }
                    TMsg::Text(t.as_str().into())
                }
                AMsg::Binary(b) => TMsg::Binary(b),
                AMsg::Close(_) => break,
                _ => continue,
            };
            if rtx.send(tm).await.is_err() {
                break;
            }
            if let (Some((st, dev_id)), Some(ctl)) = (&ctl_tap, tap_ctl) {
                let sz = *session_up.lock().unwrap();
                st.plugins.on_user_ctl(st, dev_id, &ctl, sz);
            }
        }
        let _ = rtx.close().await;
    };
    let down = async {
        // 浏览器跟不上时的丢帧状态：只丢非关键帧，视频关键帧或配置包送达后恢复
        let mut lagging = false;
        let mut backoff = KeyBackoff::default();
        while let Some(Ok(m)) = rrx.next().await {
            let am = match m {
                TMsg::Text(t) => {
                    if has_tap && t.contains("\"session\"") {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(t.as_str()) {
                            if v.get("type").and_then(|x| x.as_str()) == Some("session") {
                                let w = v.get("width").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                                let h = v.get("height").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
                                if w > 0 && h > 0 {
                                    *session_sz.lock().unwrap() = Some((w, h));
                                }
                            }
                        }
                    }
                    AMsg::Text(t.as_str().into())
                }
                TMsg::Binary(b) => match frame_kind(b.first().copied().unwrap_or(0)) {
                    // 声音数据：队列满时直接丢
                    Frame::Audio => {
                        let _ = dq_tx.try_send(AMsg::Binary(b));
                        continue;
                    }
                    // 配置包与关键帧不能丢：等队列腾出空间
                    Frame::Config { resume } => {
                        if dq_tx.send(AMsg::Binary(b)).await.is_err() {
                            break;
                        }
                        if resume {
                            lagging = false;
                            backoff.recovered(Instant::now());
                        }
                        continue;
                    }
                    // 视频非关键帧：跟不上就丢，并请上游给一个关键帧
                    Frame::Delta => {
                        let now = Instant::now();
                        if lagging {
                            if backoff.request(now, dq_tx.capacity()) {
                                request_key(&key_tx);
                            }
                            continue;
                        }
                        match dq_tx.try_send(AMsg::Binary(b)) {
                            Ok(()) => {
                                backoff.recovered(now);
                                continue;
                            }
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                // 队列刚满时容量为 0，等下一包再看有没有空间
                                lagging = true;
                                if backoff.request(now, dq_tx.capacity()) {
                                    request_key(&key_tx);
                                }
                                continue;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                },
                TMsg::Close(_) => break,
                _ => continue,
            };
            // 文本等控制消息不丢：队列满时等一等
            if dq_tx.send(am).await.is_err() {
                break;
            }
        }
    };
    tokio::select! {
        _ = up => {},
        _ = down => {},
    }
    // 关闭下游队列：写任务把剩下的写完再关闭 WebSocket
    drop(dq_tx);
    drop(key_tx);
    let _ = writer.await;
    if let (Some((st, dev_id)), Some(tx)) = (&ctl_tap, &relay_tx) {
        st.plugins.remote_detach(dev_id, tx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addr() {
        assert_eq!(normalize_addr("192.168.1.2").unwrap(), "192.168.1.2:8730");
        assert_eq!(normalize_addr("http://pc-a:9000/").unwrap(), "pc-a:9000");
        assert_eq!(normalize_addr("[fe80::1]:8730").unwrap(), "[fe80::1]:8730");
        assert!(normalize_addr("  ").is_err());
    }

    #[test]
    fn chunked() {
        assert_eq!(dechunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n"), b"abcde");
    }

    #[test]
    fn peer_token_goes_in_header() {
        // 没有令牌时不加头
        assert_eq!(auth_header(&None), "");
        assert_eq!(auth_header(&Some("   ".into())), "");
        // 控制字符不能写进头里
        assert_eq!(auth_header(&Some("a\r\nX-Evil: 1".into())), "");
        assert_eq!(auth_header(&Some("abc123".into())), "Authorization: Bearer abc123\r\n");
        // WebSocket 请求：令牌在头里，URL 里没有
        let req = ws_request("1.2.3.4:8730", "/ws/stream?serial=X", &Some("abc123".into())).unwrap();
        assert_eq!(req.headers().get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()), Some("Bearer abc123"));
        let uri = req.uri().to_string();
        assert!(uri.contains("/ws/stream?serial=X"), "{uri}");
        assert!(!uri.contains("token="), "令牌不应出现在 URL 里：{uri}");
        // 没有令牌时不带认证头
        let req = ws_request("1.2.3.4:8730", "/ws/api", &None).unwrap();
        assert!(req.headers().get(axum::http::header::AUTHORIZATION).is_none());
    }

    #[test]
    fn frame_flags() {
        assert_eq!(frame_kind(0), Frame::Delta);
        assert_eq!(frame_kind(0x01), Frame::Config { resume: true });
        assert_eq!(frame_kind(0x02), Frame::Config { resume: true });
        assert_eq!(frame_kind(0x03), Frame::Config { resume: true });
        assert_eq!(frame_kind(0x04), Frame::Audio);
        // 声音配置包不能丢，但也不能结束视频丢帧
        assert_eq!(frame_kind(0x05), Frame::Config { resume: false });
        assert_eq!(frame_kind(0x07), Frame::Config { resume: false });
    }

    #[test]
    fn key_backoff() {
        let mut b = KeyBackoff::default();
        let t0 = Instant::now();
        // 下游队列没腾出空间时不请求（送不到的关键帧没意义）
        assert!(!b.request(t0, RELAY_QUEUE / 2 - 1));
        assert!(b.request(t0, RELAY_QUEUE / 2));
        assert!(!b.request(t0 + Duration::from_millis(900), RELAY_QUEUE));
        // 1 秒 → 2 秒 → 4 秒 → 8 秒 → 16 秒封顶
        let t1 = t0 + Duration::from_secs(1);
        assert!(b.request(t1, RELAY_QUEUE));
        let t2 = t1 + Duration::from_secs(2);
        assert!(b.request(t2, RELAY_QUEUE));
        let t3 = t2 + Duration::from_secs(4);
        assert!(b.request(t3, RELAY_QUEUE));
        let t4 = t3 + Duration::from_secs(8);
        assert!(b.request(t4, RELAY_QUEUE));
        assert!(!b.request(t4 + Duration::from_secs(15), RELAY_QUEUE));
        assert!(b.request(t4 + Duration::from_secs(16), RELAY_QUEUE));
        // 稳定 10 秒后回到 1 秒
        b.recovered(t4 + Duration::from_secs(20));
        b.recovered(t4 + Duration::from_secs(30));
        assert!(b.request(t4 + Duration::from_secs(30), RELAY_QUEUE));
        assert!(!b.request(t4 + Duration::from_secs(31) - Duration::from_millis(100), RELAY_QUEUE));
        assert!(b.request(t4 + Duration::from_secs(31), RELAY_QUEUE));
        // 稳定的时间不够 10 秒：退避时间不重置（仍是 4 秒）
        b.recovered(t4 + Duration::from_secs(35));
        b.recovered(t4 + Duration::from_secs(43));
        assert!(b.request(t4 + Duration::from_secs(43), RELAY_QUEUE));
        assert!(!b.request(t4 + Duration::from_secs(45), RELAY_QUEUE), "4 秒退避仍未到期");
        assert!(b.request(t4 + Duration::from_secs(47), RELAY_QUEUE));
    }
}
