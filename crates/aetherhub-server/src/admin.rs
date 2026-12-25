//! 独立的管理端口 HTTP 服务（默认 `127.0.0.1:8788`）。
//!
//! 安全边界（与推理网关端口 `8787` 物理隔离）：
//! - 网关口令 `gateway/api_key`（`nx-...`）只能调用推理网关，**绝不能**登录或调用管理接口；
//! - 管理口令 `admin/token`（`nxa-...`）用于登录 Web 控制台或自动化运维调用；
//! - 浏览器登录成功后下发 `HttpOnly; SameSite=Strict` 会话 Cookie（由当前 `admin/token` 的
//!   HMAC-SHA256 派生，轮换口令立即使全部旧 Cookie 失效）；
//! - 所有状态修改接口（`POST /api/*`）强制要求自定义头 `X-Nexus-Admin: 1` 或显式 `Authorization: Bearer`，
//!   彻底阻断跨站表单 CSRF。

use crate::rpc;
use crate::state::ServerState;
use aetherhub_gateway::server::constant_time_eq;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use ring::hmac;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));

const COOKIE_NAME: &str = "nexus_admin_session";
const SESSION_MSG: &[u8] = b"nexus-admin-web-session-v1";
const ADMIN_MAX_BODY: usize = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct AdminServer {
    pub state: Arc<ServerState>,
}

fn derive_session_cookie(admin_token: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, admin_token.as_bytes());
    let tag = hmac::sign(&key, SESSION_MSG);
    let mut out = String::with_capacity(64);
    for b in tag.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn derive_sub_key_cookie(admin_token: &str, sub_key_id: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, admin_token.as_bytes());
    let mut msg = Vec::with_capacity(SESSION_MSG.len() + 1 + sub_key_id.len());
    msg.extend_from_slice(SESSION_MSG);
    msg.push(b':');
    msg.extend_from_slice(sub_key_id.as_bytes());
    let tag = hmac::sign(&key, &msg);
    let mut out = String::with_capacity(64);
    for b in tag.as_ref() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthIdentity {
    Admin,
    SubKey { id: String, label: String },
}

fn extract_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for val in headers.get_all(header::COOKIE) {
        let Ok(raw) = val.to_str() else { continue };
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim());
                }
            }
        }
    }
    None
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.strip_prefix("Bearer ")
                .or_else(|| s.strip_prefix("bearer "))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn resolve_identity(state: &ServerState, headers: &HeaderMap) -> Option<AuthIdentity> {
    let Ok((admin_token, _)) = state.ensure_admin_token() else {
        return None;
    };
    let keyring = state.gateway.keyring();
    if let Some(bearer) = extract_bearer(headers) {
        if constant_time_eq(bearer.as_bytes(), admin_token.as_bytes()) {
            return Some(AuthIdentity::Admin);
        }
        if let Ok(kr) = keyring.read() {
            if let Some(sub) = kr.resolve_sub_key_token(bearer) {
                if sub
                    .check_active(aetherhub_gateway::ledger::now_ms())
                    .is_ok()
                {
                    return Some(AuthIdentity::SubKey {
                        id: sub.id.clone(),
                        label: sub.label.clone(),
                    });
                }
            }
        }
    }
    if let Some(cookie_val) = extract_cookie(headers, COOKIE_NAME) {
        let expected_admin = derive_session_cookie(&admin_token);
        if constant_time_eq(cookie_val.as_bytes(), expected_admin.as_bytes()) {
            return Some(AuthIdentity::Admin);
        }
        if let Some(rest) = cookie_val.strip_prefix("user:") {
            if let Some((id, tag)) = rest.split_once(':') {
                let expected_tag = derive_sub_key_cookie(&admin_token, id);
                if constant_time_eq(tag.as_bytes(), expected_tag.as_bytes()) {
                    if let Ok(kr) = keyring.read() {
                        if let Some(sub) = kr.sub_key_by_id(id) {
                            if sub
                                .check_active(aetherhub_gateway::ledger::now_ms())
                                .is_ok()
                            {
                                return Some(AuthIdentity::SubKey {
                                    id: sub.id.clone(),
                                    label: sub.label.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// 防御跨站 POST 请求：使用 Cookie 鉴权时必须携带前端脚本设置的 `X-Nexus-Admin: 1`。
fn passes_csrf_check(headers: &HeaderMap) -> bool {
    if extract_bearer(headers).is_some() {
        return true;
    }
    headers
        .get("x-nexus-admin")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "1")
}

fn is_https_request(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.eq_ignore_ascii_case("https"))
}

pub fn router(state: Arc<ServerState>) -> Router {
    let admin = AdminServer { state };
    Router::new()
        .route(
            "/api/healthz",
            get(|| async { Json(json!({ "ok": true, "service": "nexus-admin" })) }),
        )
        .route("/api/auth/session", get(auth_session))
        .route("/api/auth/login", post(auth_login))
        .route("/api/auth/logout", post(auth_logout))
        .route("/api/rpc/{cmd}", post(handle_rpc))
        .route("/api/events", get(handle_events))
        .route("/api/images/{id}", get(handle_image))
        .fallback(get(serve_embedded_ui))
        .layer(DefaultBodyLimit::max(ADMIN_MAX_BODY))
        .with_state(admin)
}

pub async fn bind_and_serve(
    addr: SocketAddr,
    state: Arc<ServerState>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    let app = router(state);
    let handle = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await
        {
            tracing::error!(%err, "Web 管理端口异常退出");
        }
    });
    Ok((bound, handle))
}

async fn auth_session(State(srv): State<AdminServer>, headers: HeaderMap) -> impl IntoResponse {
    let identity = resolve_identity(&srv.state, &headers);
    match identity {
        Some(AuthIdentity::Admin) => Json(json!({
            "authenticated": true,
            "role": "admin",
            "version": env!("CARGO_PKG_VERSION"),
        })),
        Some(AuthIdentity::SubKey { id, label }) => Json(json!({
            "authenticated": true,
            "role": "user",
            "subKey": {
                "id": id,
                "label": label,
            },
            "version": env!("CARGO_PKG_VERSION"),
        })),
        None => Json(json!({
            "authenticated": false,
            "role": null,
            "version": env!("CARGO_PKG_VERSION"),
        })),
    }
}

#[derive(Deserialize)]
struct LoginReq {
    token: String,
}

async fn auth_login(
    State(srv): State<AdminServer>,
    headers: HeaderMap,
    Json(req): Json<LoginReq>,
) -> Response {
    if !passes_csrf_check(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "ok": false, "message": "缺少安全请求头 X-Nexus-Admin" })),
        )
            .into_response();
    }
    let Ok((want, _)) = srv.state.ensure_admin_token() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "message": "无法读取服务端管理口令" })),
        )
            .into_response();
    };
    let candidate = req.token.trim();
    if constant_time_eq(candidate.as_bytes(), want.as_bytes()) {
        let session = derive_session_cookie(&want);
        let secure = if is_https_request(&headers) {
            "; Secure"
        } else {
            ""
        };
        let cookie = format!(
            "{COOKIE_NAME}={session}; Path=/; HttpOnly; SameSite=Strict; Max-Age=2592000{secure}"
        );
        let mut res = Json(json!({ "ok": true, "role": "admin" })).into_response();
        if let Ok(val) = HeaderValue::from_str(&cookie) {
            res.headers_mut().insert(header::SET_COOKIE, val);
        }
        return res;
    }

    // 检查是否为合法的 Sub-Key
    let keyring = srv.state.gateway.keyring();
    if let Ok(kr) = keyring.read() {
        if let Some(sub) = kr.resolve_sub_key_token(candidate) {
            if sub
                .check_active(aetherhub_gateway::ledger::now_ms())
                .is_ok()
            {
                let tag = derive_sub_key_cookie(&want, &sub.id);
                let session = format!("user:{}:{tag}", sub.id);
                let secure = if is_https_request(&headers) {
                    "; Secure"
                } else {
                    ""
                };
                let cookie = format!(
                    "{COOKIE_NAME}={session}; Path=/; HttpOnly; SameSite=Strict; Max-Age=2592000{secure}"
                );
                let mut resp = Json(json!({
                    "ok": true,
                    "role": "user",
                    "subKey": {
                        "id": sub.id,
                        "label": sub.label,
                    }
                }))
                .into_response();
                if let Ok(val) = HeaderValue::from_str(&cookie) {
                    resp.headers_mut().insert(header::SET_COOKIE, val);
                }
                return resp;
            }
        }
    }

    // 轻微延迟减缓暴力猜测速率
    tokio::time::sleep(Duration::from_millis(250)).await;
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "ok": false, "message": "口令或子密钥不正确" })),
    )
        .into_response()
}

async fn auth_logout(headers: HeaderMap) -> Response {
    if !passes_csrf_check(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let cookie = format!("{COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
    let mut res = Json(json!({ "ok": true })).into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        res.headers_mut().insert(header::SET_COOKIE, val);
    }
    res
}

async fn handle_rpc(
    State(srv): State<AdminServer>,
    AxumPath(cmd): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let identity = match resolve_identity(&srv.state, &headers) {
        Some(id) => id,
        None => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "ok": false,
                    "error": {
                        "code": "unauthorized",
                        "message": "管理后台未登录或口令无效。"
                    }
                })),
            )
                .into_response();
        }
    };
    if !passes_csrf_check(&headers) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "error": {
                    "code": "forbidden",
                    "message": "拒绝缺少 X-Nexus-Admin 头的跨站管理请求。"
                }
            })),
        )
            .into_response();
    }

    // 普通用户（通过子密钥登录）仅允许访问游乐场、受限模型列表与自身账单查询；
    // gateway_status / /api/events 属于管理端，禁止子密钥访问。
    if let AuthIdentity::SubKey { .. } = identity {
        let is_allowed = cmd.starts_with("playground_")
            || cmd == "gateway_models"
            || cmd == "gateway_sub_key_statement"
            || cmd == "auth_logout";
        if !is_allowed {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "ok": false,
                    "error": {
                        "code": "forbidden",
                        "message": "子密钥用户无权调用管理端命令。"
                    }
                })),
            )
                .into_response();
        }
    }

    let mut args: Value = if body.is_empty() {
        Value::Object(Default::default())
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "ok": false,
                        "error": {
                            "code": "invalid_input",
                            "message": format!("请求 JSON 解析失败：{e}")
                        }
                    })),
                )
                    .into_response();
            }
        }
    };

    if let AuthIdentity::SubKey { ref id, .. } = identity {
        if cmd == "gateway_sub_key_statement" {
            if let Value::Object(ref mut map) = args {
                map.insert("id".to_string(), Value::String(id.clone()));
            }
        }
    }

    match rpc::dispatch_with_identity(srv.state.clone(), &identity, &cmd, args).await {
        Ok(data) => (StatusCode::OK, Json(json!({ "ok": true, "data": data }))).into_response(),
        Err(err) => {
            let status = if err.code == aetherhub_core::ErrorCode::Unauthorized {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, Json(json!({ "ok": false, "error": err }))).into_response()
        }
    }
}

async fn handle_events(State(srv): State<AdminServer>, headers: HeaderMap) -> Response {
    match resolve_identity(&srv.state, &headers) {
        Some(AuthIdentity::Admin) => {}
        Some(AuthIdentity::SubKey { .. }) => return StatusCode::FORBIDDEN.into_response(),
        None => return StatusCode::UNAUTHORIZED.into_response(),
    }
    let rx = srv.state.events.subscribe();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
                Ok(Ok(ev)) => {
                    let line = serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into());
                    let chunk = format!("data: {line}\n\n");
                    return Some((Ok::<Bytes, Infallible>(Bytes::from(chunk)), rx));
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return None,
                Err(_) => {
                    return Some((
                        Ok::<Bytes, Infallible>(Bytes::from_static(b": keepalive\n\n")),
                        rx,
                    ));
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(stream))
        .expect("static sse headers")
}

async fn handle_image(
    State(srv): State<AdminServer>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(identity) = resolve_identity(&srv.state, &headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if let AuthIdentity::SubKey { id: ref sub_id, .. } = identity {
        let expected_owner = format!("subkey:{sub_id}");
        let allowed = srv
            .state
            .db
            .read(|c| {
                let mut stmt = c.prepare(
                    "SELECT t.token_id
                     FROM playground_images i
                     JOIN playground_threads t ON t.id = i.thread_id
                     WHERE i.id = ?1",
                )?;
                let mut rows = stmt.query_map([id.as_str()], |r| r.get::<_, Option<String>>(0))?;
                match rows.next() {
                    Some(res) => res,
                    None => Ok(None),
                }
            })
            .ok()
            .flatten()
            .is_some_and(|owner| owner == expected_owner);
        if !allowed {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let state = srv.state.clone();
    let loaded = tokio::task::spawn_blocking(move || {
        state
            .playground
            .image_path(&id)
            .ok()
            .flatten()
            .and_then(|(path, mime)| std::fs::read(path).ok().map(|bytes| (bytes, mime)))
    })
    .await
    .ok()
    .flatten();

    match loaded {
        Some((bytes, mime)) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime)
            .header(
                header::CACHE_CONTROL,
                "private, max-age=31536000, immutable",
            )
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn serve_embedded_ui(uri: Uri) -> Response {
    let raw_path = uri.path();
    let normalized = if raw_path.is_empty() || raw_path == "/" {
        "/index.html"
    } else {
        raw_path
    };

    if let Some((_, bytes, mime)) = EMBEDDED_WEB_ASSETS
        .iter()
        .find(|(p, _, _)| *p == normalized)
    {
        let cache = if normalized.starts_with("/assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, *mime)
            .header(header::CACHE_CONTROL, cache)
            .header("x-frame-options", "DENY")
            .header("x-content-type-options", "nosniff")
            .body(Body::from(*bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    // SPA fallback：非静态文件后缀的路径回退给 `/index.html`
    let has_ext = normalized
        .rsplit('/')
        .next()
        .is_some_and(|seg| seg.contains('.'));
    if !has_ext && !normalized.starts_with("/api/") {
        if let Some((_, bytes, mime)) = EMBEDDED_WEB_ASSETS
            .iter()
            .find(|(p, _, _)| *p == "/index.html")
        {
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, *mime)
                .header(header::CACHE_CONTROL, "no-cache")
                .header("x-frame-options", "DENY")
                .header("x-content-type-options", "nosniff")
                .body(Body::from(*bytes))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    }

    if EMBEDDED_WEB_ASSETS.is_empty() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "AetherHub Web 管理界面静态资源尚未打入此二进制（构建前先在 apps/desktop 运行 npm run build:web）。HTTP RPC 接口 /api/rpc/* 仍可正常调用。",
        )
            .into_response();
    }

    StatusCode::NOT_FOUND.into_response()
}
