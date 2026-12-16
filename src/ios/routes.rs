//! iOS 的 HTTP / WebSocket 接口。
//!
//! 全部路由由 `lib.rs` 的 `router()` 合并进来，并且**位于 `auth` 中间件之前**，
//! 因此跨站拦截、配对、令牌与 `manage` 权限全部自动生效，这里不再重复任何鉴权逻辑。
//!
//! `?peer=<id>` 的语义与 Android 完全一致：浏览器只跟本机说话，本机代替它去访问
//! 远程节点上的 `/api/ios/*` 与 `/ws/ios/stream`。

use crate::ios::backend::{IosError, Transport};
use crate::ios::session::{Guest, Sessions};
use crate::ios::{Shared, Ios};
use crate::util;
use axum::body::Bytes;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

pub fn router() -> Router<Shared> {
    Router::new()
        .route("/api/ios/status", get(ios_status))
        .route("/api/ios/setup", post(ios_setup))
        .route("/api/ios/devices", get(ios_devices))
        .route("/api/ios/session", post(ios_session_start))
        .route("/api/ios/session/{serial}", delete(ios_session_stop))
        .route("/api/ios/pair-wifi", post(ios_pair_wifi))
        .route("/api/ios/button", post(ios_button))
        .route("/api/ios/console", post(ios_console))
        .route("/api/ios/perf", post(ios_perf))
        .route("/api/ios/foreground", post(ios_foreground))
        .route("/api/ios/fs/list", post(ios_fs_list))
        .route("/api/ios/fs/read", post(ios_fs_read))
        .route("/api/ios/fs/save", post(ios_fs_save))
        .route("/api/ios/fs/write", post(ios_fs_write))
        .route("/api/ios/fs/rm", post(ios_fs_rm))
        .route("/api/ios/screenshot", post(ios_screenshot))
        .route("/ws/ios/stream", get(ws_ios_stream))
        .route("/ws/ios/logs", get(ws_ios_logs))
}

// ---------------------------------------------------------------- 工具

fn err(code: StatusCode, msg: impl Into<String>, ecode: &str) -> Response {
    (code, Json(json!({"error": msg.into(), "code": ecode}))).into_response()
}

fn err_ios(e: IosError) -> Response {
    let status = match e.code.as_str() {
        "not_found" => StatusCode::NOT_FOUND,
        "needs_install" | "no_python" => StatusCode::PRECONDITION_FAILED,
        "manager" | "manage_required" => StatusCode::FORBIDDEN,
        "timeout" => StatusCode::GATEWAY_TIMEOUT,
        _ => StatusCode::BAD_REQUEST,
    };
    err(status, e.msg, &e.code)
}

fn remote_id(q: &HashMap<String, String>) -> Option<&str> {
    q.get("peer").map(String::as_str).filter(|p| !p.is_empty() && *p != "local")
}

fn str_field(q: &HashMap<String, String>, key: &str) -> String {
    q.get(key).cloned().unwrap_or_default()
}

/// 带 `?peer=` 就转发给远程节点，否则在本机执行；**保留错误码**（界面据此决定显示
/// “安装 iOS 组件”还是普通报错，`local_or_peer` 会把码抹掉，所以这里自己来）。
async fn forward_or_local<F, Fut>(st: &crate::AppState, q: &HashMap<String, String>, method: &str, path: &str, body: &[u8], local: F) -> Response
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Value, IosError>>,
{
    if let Some(id) = remote_id(q) {
        let peer = match crate::peer_or_404(st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        return match crate::peers::forward(&peer, method, path, body, Duration::from_secs(120)).await {
            Ok((code, b)) => crate::peer_reply(code, "application/json".into(), b),
            Err(e) => err(StatusCode::BAD_GATEWAY, e, "peer_error"),
        };
    }
    match local().await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err_ios(e),
    }
}

fn ios_or_500() -> Result<&'static Ios, IosError> {
    crate::ios::get().ok_or_else(|| IosError::internal(crate::ios::unavailable_detail()))
}

fn runtime_json(ios: &Ios) -> Value {
    let rt = ios.backend.runtime();
    json!({
        "state": rt.state,
        "python": rt.python,
        "pymobiledevice3": rt.pymobiledevice3,
        "detail": rt.detail,
    })
}

// ---------------------------------------------------------------- 状态

async fn ios_status(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    forward_or_local(&st, &q, "GET", "/api/ios/status", b"", || async move {
        let Some(ios) = crate::ios::get() else {
            return Ok(json!({
                "available": false,
                "runtime": {"state": "absent", "python": "", "pymobiledevice3": "", "detail": crate::ios::unavailable_detail()},
                "sessions": [],
                "usbmuxd": false,
            }));
        };
        let rt = ios.backend.runtime();
        let mut usbmuxd = false;
        if rt.state == "ready" {
            if let Ok(Ok(s)) = tokio::time::timeout(Duration::from_secs(3), ios.backend.status()).await {
                usbmuxd = s.usbmuxd;
            }
        }
        let _ = &ios;
        Ok(json!({
            "available": rt.state == "ready" || rt.state == "starting",
            "runtime": runtime_json(ios),
            "sessions": ios.sessions.list(),
            "usbmuxd": usbmuxd,
        }))
    })
    .await
}

/// 安装/修复 iOS 组件（需要本机与 manage）
async fn ios_setup(
    State(st): State<Shared>,
    Extension(ident): Extension<crate::access::Ident>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: axum::http::HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if !ident.manage {
        return err(StatusCode::FORBIDDEN, tr!("需要这台电脑的管理权限", "Management permission is required"), "manage_required");
    }
    if !crate::is_local_request(&st, &headers, Some(addr.ip()), &q) {
        return err(StatusCode::FORBIDDEN, tr!("只能在本机安装 iOS 组件", "The iOS component can only be installed on this computer"), "local_only");
    }
    let Some(ios) = crate::ios::get() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, crate::ios::unavailable_detail(), "absent");
    };
    if ios.installing.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Json(json!({"ok": false, "progress": true})).into_response();
    }
    let res = ios.backend.setup().await;
    ios.installing.store(false, std::sync::atomic::Ordering::SeqCst);
    match res {
        Ok(()) => Json(json!({"ok": true, "runtime": runtime_json(ios)})).into_response(),
        Err(e) => err_ios(e),
    }
}

// ---------------------------------------------------------------- 设备

async fn ios_devices(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>) -> Response {
    forward_or_local(&st, &q, "GET", "/api/ios/devices", b"", || async move {
        let ios = ios_or_500()?;
        let list = ios.backend.list().await?;
        let devices: Vec<Value> = list
            .iter()
            .map(|d| {
                let mut v = serde_json::to_value(d).unwrap_or_else(|_| json!({}));
                v["busy"] = json!(ios.sessions.is_busy(&d.udid));
                v["display_name"] = json!(d.display_name());
                v["blocked"] = match d.blocked_reason() {
                    Some(r) => json!(r),
                    None => Value::Null,
                };
                v
            })
            .collect();
        Ok(json!({"devices": devices, "runtime": runtime_json(ios)}))
    })
    .await
}

#[derive(Deserialize)]
struct SessionReq {
    #[serde(default)]
    udid: String,
    #[serde(default)]
    transport: Option<String>,
}

async fn ios_session_start(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    let b = body.clone();
    let path = "/api/ios/session".to_string();
    forward_or_local(&st, &q, "POST", &path, &body, || async move {
        let req: SessionReq = serde_json::from_slice(&b).map_err(|e| IosError::internal(e.to_string()))?;
        if req.udid.trim().is_empty() {
            return Err(IosError::new("internal", tr!("缺少设备标识", "Missing device id")));
        }
        let ios = ios_or_500()?;
        let transport = Transport::parse(req.transport.as_deref().unwrap_or("auto"));
        let port = ios.sessions.ensure(&req.udid, transport).await?;
        Ok(json!({"serial": req.udid, "port": port}))
    })
    .await
}

async fn ios_session_stop(State(st): State<Shared>, Path(serial): Path<String>, Query(q): Query<HashMap<String, String>>) -> Response {
    let path = format!("/api/ios/session/{}", util::url_encode(&serial));
    forward_or_local(&st, &q, "DELETE", &path, b"", || async move {
        let ios = ios_or_500()?;
        let stopped = ios.sessions.stop(&serial).await;
        Ok(json!({"stopped": stopped}))
    })
    .await
}

async fn ios_pair_wifi(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    let b = body.clone();
    forward_or_local(&st, &q, "POST", "/api/ios/pair-wifi", &body, || async move {
        let req: SessionReq = serde_json::from_slice(&b).map_err(|e| IosError::internal(e.to_string()))?;
        let ios = ios_or_500()?;
        let paired = ios.backend.pair_wifi(&req.udid).await?;
        Ok(json!({"paired": paired}))
    })
    .await
}

#[derive(Deserialize)]
struct ButtonReq {
    #[serde(default)]
    udid: String,
    name: String,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Deserialize)]
struct ConsoleReq {
    #[serde(default)]
    udid: String,
    #[serde(default)]
    bundle: String,
    #[serde(default)]
    exe: String,
}

async fn ios_console(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    let b = body.clone();
    forward_or_local(&st, &q, "POST", "/api/ios/console", &body, || async move {
        let req: ConsoleReq = serde_json::from_slice(&b).map_err(|e| IosError::internal(e.to_string()))?;
        let ios = ios_or_500()?;
        ios.backend.log_console(&req.udid, &req.bundle, &req.exe).await?;
        Ok(json!({"ok": true}))
    })
    .await
}

async fn ios_raw_post(
    st: &Shared,
    q: &HashMap<String, String>,
    route: &str,
    method: &str,
    body: &Bytes,
) -> Response {
    let b = body.clone();
    let method = method.to_string();
    forward_or_local(st, q, "POST", route, body, || async move {
        let params: serde_json::Value = serde_json::from_slice(&b).map_err(|e| IosError::internal(e.to_string()))?;
        let ios = ios_or_500()?;
        ios.backend.raw_call(&method, params).await
    })
    .await
}

async fn ios_perf(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    ios_raw_post(&st, &q, "/api/ios/perf", "perf", &body).await
}

async fn ios_foreground(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    ios_raw_post(&st, &q, "/api/ios/foreground", "foreground", &body).await
}

async fn ios_fs_list(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    ios_raw_post(&st, &q, "/api/ios/fs/list", "fs_list", &body).await
}

async fn ios_fs_read(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    ios_raw_post(&st, &q, "/api/ios/fs/read", "fs_read", &body).await
}

/// 下载 iOS 文件到本机系统下载目录，并自动在资源管理器中打开选中该文件。
async fn ios_fs_save(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    let b = body.clone();
    forward_or_local(&st, &q, "POST", "/api/ios/fs/save", &body, || async move {
        use base64::Engine;
        let params: serde_json::Value = serde_json::from_slice(&b).map_err(|e| IosError::internal(e.to_string()))?;
        let name = params
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.rsplit(['/', '\\']).next().unwrap_or(s))
            .filter(|s| !s.is_empty() && *s != "." && *s != "..")
            .unwrap_or("download.bin")
            .to_string();
        let ios = ios_or_500()?;
        let res = ios.backend.raw_call("fs_read", params).await?;
        let b64 = res.get("data").and_then(|v| v.as_str()).unwrap_or("");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| IosError::internal(format!("decode file: {e}")))?;
        let dl_dir = crate::files::download_dir()
            .ok_or_else(|| IosError::internal("cannot locate Downloads folder".to_string()))?;
        let _ = std::fs::create_dir_all(&dl_dir);
        let dest = dl_dir.join(&name);
        std::fs::write(&dest, &bytes).map_err(|e| IosError::internal(format!("save file: {e}")))?;
        let dest_str = dest.to_string_lossy().to_string();
        let _ = crate::media::reveal_path(&dest_str);
        Ok(json!({"ok": true, "path": dest_str, "size": bytes.len()}))
    })
    .await
}

async fn ios_fs_write(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    ios_raw_post(&st, &q, "/api/ios/fs/write", "fs_write", &body).await
}

async fn ios_fs_rm(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    ios_raw_post(&st, &q, "/api/ios/fs/rm", "fs_rm", &body).await
}

async fn ios_button(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    let b = body.clone();
    forward_or_local(&st, &q, "POST", "/api/ios/button", &body, || async move {
        let req: ButtonReq = serde_json::from_slice(&b).map_err(|e| IosError::internal(e.to_string()))?;
        let ios = ios_or_500()?;
        ios.sessions
            .button(&req.udid, &req.name, req.state.as_deref().unwrap_or("press"))
            .await?;
        Ok(json!({"ok": true}))
    })
    .await
}

/// 服务端截图：直接回 `image/png`（前端用 blob 就行，不用 base64）
async fn ios_screenshot(State(st): State<Shared>, Query(q): Query<HashMap<String, String>>, body: Bytes) -> Response {
    let req: SessionReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string(), "internal"),
    };
    // 远程节点：POST 转发，把 PNG 原样带回来
    if let Some(id) = remote_id(&q) {
        let peer = match crate::peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        let b = serde_json::to_vec(&json!({"udid": req.udid})).unwrap_or_default();
        return match crate::peers::forward_ex(&peer, "POST", "/api/ios/screenshot", &[], &b, Duration::from_secs(120)).await {
            Ok((code, ct, bytes)) => (
                StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY),
                [(axum::http::header::CONTENT_TYPE, ct)],
                bytes,
            )
                .into_response(),
            Err(e) => err(StatusCode::BAD_GATEWAY, e, "peer_error"),
        };
    }
    let Some(ios) = crate::ios::get() else {
        return err(StatusCode::SERVICE_UNAVAILABLE, crate::ios::unavailable_detail(), "absent");
    };
    let sid = match ios.sessions.ensure(&req.udid, Transport::Auto).await {
        Ok(_) => req.udid.clone(),
        Err(e) => return err_ios(e),
    };
    match ios.sessions.screenshot(&sid).await {
        Ok(png) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "image/png")],
            png,
        )
            .into_response(),
        Err(e) => err_ios(e),
    }
}

// ---------------------------------------------------------------- WebSocket

async fn ws_ios_stream(State(st): State<Shared>, ws: WebSocketUpgrade, req_uri: axum::http::Uri) -> Response {
    let raw_query = req_uri.query().map(String::from);
    let q = util::parse_query(raw_query.as_deref());
    let serial = str_field(&q, "serial");
    if serial.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 serial 参数", "Missing serial parameter"), "internal");
    }

    // 远程节点：原样桥接（令牌在 Authorization 头里，见 peers::proxy_ws）
    if let Some(id) = remote_id(&q) {
        let peer = match crate::peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        return ws.on_upgrade(move |socket| crate::peers::proxy_ws(socket, peer, "/ws/ios/stream", raw_query));
    }

    let ws = ws.max_message_size(1 << 20).max_frame_size(1 << 20);
    let guest = Guest {
        id: sanitize_vid(q.get("vid").map(String::as_str)),
        name: sanitize_who(q.get("who").map(String::as_str)),
    };
    let transport = Transport::parse(q.get("transport").map(String::as_str).unwrap_or("auto"));
    let Some(ios) = crate::ios::get() else {
        let msg = json!({"type":"error","msg":crate::ios::unavailable_detail()});
        return ws.on_upgrade(move |mut socket| async move {
            use futures_util::SinkExt;
            let _ = socket.send(axum::extract::ws::Message::Text(msg.to_string().into())).await;
            let _ = socket.close().await;
        });
    };
    let sessions: Arc<Sessions> = ios.sessions.clone();
    let en = crate::i18n::is_en();
    ws.on_upgrade(move |socket| crate::i18n::REQUEST_EN.scope(en, crate::ios::session::run(sessions, serial, guest, transport, socket)))
}

/// 设备日志（syslog）：和 Android 的 `/ws/logcat` 对应
async fn ws_ios_logs(State(st): State<Shared>, ws: WebSocketUpgrade, req_uri: axum::http::Uri) -> Response {
    let raw_query = req_uri.query().map(String::from);
    let q = util::parse_query(raw_query.as_deref());
    let serial = str_field(&q, "serial");
    if serial.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, tr!("缺少 serial 参数", "Missing serial parameter"), "internal");
    }
    if let Some(id) = remote_id(&q) {
        let peer = match crate::peer_or_404(&st, id).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        return ws.on_upgrade(move |socket| crate::peers::proxy_ws(socket, peer, "/ws/ios/logs", raw_query));
    }
    let ws = ws.max_message_size(1 << 20).max_frame_size(1 << 20);
    let en = crate::i18n::is_en();
    ws.on_upgrade(move |socket| crate::i18n::REQUEST_EN.scope(en, crate::ios::session::run_logs(serial, socket)))
}

/// 观看者 id：只允许 `[A-Za-z0-9_-]`，最长 32；非法时随机生成
fn sanitize_vid(raw: Option<&str>) -> String {
    match raw {
        Some(v) if !v.is_empty() && v.len() <= 32 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') => v.to_string(),
        _ => {
            let n = crate::util::random_scid();
            format!("ios{n:08x}")
        }
    }
}

/// 显示名：去掉控制字符、截断 40 字
fn sanitize_who(raw: Option<&str>) -> String {
    let cleaned: String = raw.unwrap_or("").chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return "?".to_string();
    }
    cleaned.chars().take(40).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_viewer_ids() {
        assert_eq!(sanitize_vid(Some("abc-1_2")), "abc-1_2");
        // 非法输入退回随机 id（每次都不一样，只能断言形状）
        let fallback = sanitize_vid(Some("bad id!"));
        assert!(fallback.starts_with("ios"), "{fallback}");
        assert_ne!(fallback, "bad id!");
        assert!(sanitize_vid(None).starts_with("ios"));
        assert_eq!(sanitize_who(Some("  小\u{0}王  ")), "小王");
        assert_eq!(sanitize_who(None), "?");
        assert!(sanitize_who(Some(&"x".repeat(100))).chars().count() == 40);
    }

    #[test]
    fn peer_param() {
        let mut q = HashMap::new();
        assert!(remote_id(&q).is_none());
        q.insert("peer".into(), "local".into());
        assert!(remote_id(&q).is_none());
        q.insert("peer".into(), "p1".into());
        assert_eq!(remote_id(&q), Some("p1"));
    }
}