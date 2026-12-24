//! Cursor 原生协议透明中继、指纹归一化与 Mesh 全双工出借（Target 1 · Cursor-to-Cursor 本地号池 / 远端 Mesh 直通）。
//!
//! 监听端点：
//! - `ALL /cursor/native/*`（以及经 `--test-backend-url` 直达网关根路径的 `/aiserver.v1.*`、`/agent.v1.*`）
//!
//! 核心机制：
//! 1. **零风控指纹归一化**：从本地 Cursor 通道号池（`RelayLane`）取可用账号，或回退到 `crsr_` 凭证；
//!    统一抹除客户端散乱的机器指纹，按选定账号的静态 `DeviceIdentity` 重新生成 `x-cursor-checksum`、
//!    `x-client-key`、`x-session-id`、`x-cursor-config-version`，彻底防止多人共享或换机触发
//!    `"Too many computers"` 风控封号。
//! 2. **双域名精准路由**：`agent.v1.*` 与 `BackgroundComposerService` 路由至 `https://agent.global.api5.cursor.sh`，
//!    其余 `aiserver.v1.*` 路由至 `https://api2.cursor.sh`。
//! 3. **端到端加密全双工 Mesh 中继**：当用户在接入路由里指定了远端 Mesh 节点（`cursor:mesh:<node_id>`
//!    或 `<peer>/cursor`），本机不持有任何出借方账号凭证，而是通过 `MeshService::open_bidi_remote`
//!    建立 Noise_X 双向加密字节流，由出借方节点从它自己的本地号池取号、归一化指纹并出站。

use super::{settle_cursor_turn, CursorTurnSettlement};
use crate::headers::RequestNonce;
use crate::identity::DeviceIdentity;
use crate::lane::{Credential, Lane, Outcome};
use crate::normalized::Usage;
use crate::server::Gateway;
use crate::sub_keys::{AuthPrincipal, KeyRing};
use aetherhub_mesh::tunnel::{BidiUpstreamResponse, ConsumerBidiEvent};
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use prost::Message as _;
use reqwest::header::{HeaderName, HeaderValue as ReqHeaderValue};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

pub const DEFAULT_CURSOR_API2: &str = "https://api2.cursor.sh";
pub const AGENT_GLOBAL_API5: &str = "https://agent.global.api5.cursor.sh";

/// 根据 Connect-RPC 路径选择官方上游主机：`agent.v1.*` 走 `api5`，其余走 `api2`。
pub fn upstream_base_for_path(path_and_query: &str) -> &'static str {
    if path_and_query.contains("agent.v1.") || path_and_query.contains("BackgroundComposerService")
    {
        AGENT_GLOBAL_API5
    } else {
        DEFAULT_CURSOR_API2
    }
}

fn get_crsr_file_token() -> Option<String> {
    let p = std::env::var("NEXUS_CRSR_CREDENTIAL_FILE")
        .ok()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            if cfg!(target_os = "windows") {
                let appdata = std::env::var("APPDATA").unwrap_or_default();
                std::path::PathBuf::from(appdata)
                    .join("com.roviix.nexus")
                    .join("crsr-agent-credential.json")
            } else if cfg!(target_os = "macos") {
                let home = std::env::var("HOME").unwrap_or_default();
                std::path::PathBuf::from(home)
                    .join("Library/Application Support/com.roviix.nexus/crsr-agent-credential.json")
            } else {
                let home = std::env::var("HOME").unwrap_or_default();
                std::path::PathBuf::from(home)
                    .join(".config/com.roviix.nexus/crsr-agent-credential.json")
            }
        });
    if p.exists() {
        if let Ok(content) = std::fs::read_to_string(&p) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(tok) = json.get("accessToken").and_then(|t| t.as_str()) {
                    if !tok.trim().is_empty() {
                        return Some(tok.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

/// 这些头与单机身份或借用方宿主环境强绑定：换号或跨机/多租户出借时必须剥掉，
/// 改用所选账号自己的静态 `DeviceIdentity` 与一致的客户端形态头重算，防止同一 `machine_id`
/// 在毫秒间横跳于 Windows / macOS 与不同时区触发异常风控。
fn is_fingerprint_or_hop_header(key_lower: &str) -> bool {
    matches!(
        key_lower,
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "upgrade"
            | "authorization"
            | "x-api-key"
            | "x-cursor-checksum"
            | "x-client-key"
            | "x-session-id"
            | "x-cursor-config-version"
            | "x-cursor-client-os"
            | "x-cursor-client-arch"
            | "x-cursor-client-os-version"
            | "x-cursor-client-device-type"
            | "x-cursor-timezone"
            | "x-amzn-trace-id"
            | "user-agent"
    )
}

/// 判断客户端自带的 `Authorization` 是否属于本机占位票据或网关签发的子密钥/主密钥凭证（绝不可透传给 `*.cursor.sh`）。
fn is_local_or_nexus_auth_value(val: &str) -> bool {
    let raw = val
        .trim()
        .strip_prefix("Bearer ")
        .or_else(|| val.trim().strip_prefix("bearer "))
        .unwrap_or(val)
        .trim();
    if raw.is_empty()
        || raw.starts_with("nx-")
        || raw.starts_with("nxk-")
        || raw.ends_with(".nexus_local_relay_placeholder")
    {
        return true;
    }
    let mut hm = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {raw}")) {
        hm.insert(axum::http::header::AUTHORIZATION, hv);
        if KeyRing::carries_nexus_credential(&hm) {
            return true;
        }
    }
    false
}

/// 组装发往 Cursor 官方后端的请求头：若有号池 `Credential` 则严格按该账号做全套设备与环境指纹归一化；
/// 若无号池凭证，自动拦截剔除 Nexus 子密钥 / 本机占位假 JWT（回退到 `crsr` 票据或免鉴权），绝不向官方泄露私有口令。
pub fn build_normalized_outbound_request(
    client: &reqwest::Client,
    target_url: &str,
    inbound_headers: &[(String, String)],
    cred: Option<&Credential>,
) -> reqwest::RequestBuilder {
    let mut out_req = client.post(target_url);

    for (name, val) in inbound_headers {
        let key = name.trim().to_ascii_lowercase();
        if cred.is_some() {
            if is_fingerprint_or_hop_header(&key) {
                continue;
            }
        } else if key == "host"
            || key == "content-length"
            || key == "transfer-encoding"
            || key == "x-api-key"
        {
            continue;
        } else if key == "authorization"
            && (val.starts_with("Bearer crsr_") || is_local_or_nexus_auth_value(val))
        {
            if let Some(tok) = get_crsr_file_token() {
                if let Ok(v) = ReqHeaderValue::from_str(&format!("Bearer {tok}")) {
                    out_req = out_req.header(HeaderName::from_static("authorization"), v);
                }
            }
            continue;
        }
        if let Ok(k) = HeaderName::from_bytes(key.as_bytes()) {
            if let Ok(v) = ReqHeaderValue::from_str(val) {
                out_req = out_req.header(k, v);
            }
        }
    }

    if let Some(cred) = cred {
        let nonce = RequestNonce::now();
        let identity: &DeviceIdentity = &cred.identity;
        let req_id_str = inbound_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-request-id"))
            .map(|(_, v)| v.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| nonce.request_id.to_string());

        if let Ok(v) = ReqHeaderValue::from_str(&format!("Bearer {}", cred.access_token)) {
            out_req = out_req.header(HeaderName::from_static("authorization"), v);
        }
        if let Ok(v) = ReqHeaderValue::from_str(&identity.checksum(nonce.now_ms)) {
            out_req = out_req.header(HeaderName::from_static("x-cursor-checksum"), v);
        }
        if let Ok(v) = ReqHeaderValue::from_str(&identity.client_key()) {
            out_req = out_req.header(HeaderName::from_static("x-client-key"), v);
        }
        if let Ok(v) = ReqHeaderValue::from_str(&identity.session_id()) {
            out_req = out_req.header(HeaderName::from_static("x-session-id"), v);
        }
        if let Ok(v) = ReqHeaderValue::from_str(&identity.config_version()) {
            out_req = out_req.header(HeaderName::from_static("x-cursor-config-version"), v);
        }
        out_req = out_req
            .header(
                HeaderName::from_static("user-agent"),
                ReqHeaderValue::from_static(crate::headers::CONNECT_USER_AGENT),
            )
            .header(
                HeaderName::from_static("x-cursor-client-os"),
                ReqHeaderValue::from_static("darwin"),
            )
            .header(
                HeaderName::from_static("x-cursor-client-arch"),
                ReqHeaderValue::from_static("arm64"),
            )
            .header(
                HeaderName::from_static("x-cursor-client-os-version"),
                ReqHeaderValue::from_static("25.2.0"),
            )
            .header(
                HeaderName::from_static("x-cursor-client-device-type"),
                ReqHeaderValue::from_static("desktop"),
            )
            .header(
                HeaderName::from_static("x-cursor-timezone"),
                ReqHeaderValue::from_static("Asia/Shanghai"),
            );
        if let Ok(v) = ReqHeaderValue::from_str(&format!("Root={req_id_str}")) {
            out_req = out_req.header(HeaderName::from_static("x-amzn-trace-id"), v);
        }
        if !inbound_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-request-id"))
        {
            if let Ok(v) = ReqHeaderValue::from_str(&req_id_str) {
                out_req = out_req.header(HeaderName::from_static("x-request-id"), v);
            }
        }
        if !inbound_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("connect-protocol-version"))
        {
            out_req = out_req.header(
                HeaderName::from_static("connect-protocol-version"),
                ReqHeaderValue::from_static("1"),
            );
        }
        if !inbound_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-cursor-client-version"))
        {
            let ver = crate::headers::effective_ide_client_version();
            let val = ReqHeaderValue::from_str(&ver).unwrap_or_else(|_| {
                ReqHeaderValue::from_static(crate::headers::IDE_CLIENT_VERSION)
            });
            out_req = out_req.header(HeaderName::from_static("x-cursor-client-version"), val);
        }
        if !inbound_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-cursor-client-type"))
        {
            out_req = out_req.header(
                HeaderName::from_static("x-cursor-client-type"),
                ReqHeaderValue::from_static("ide"),
            );
        }
    } else if !inbound_headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
    {
        if let Some(tok) = get_crsr_file_token() {
            if let Ok(v) = ReqHeaderValue::from_str(&format!("Bearer {tok}")) {
                out_req = out_req.header(HeaderName::from_static("authorization"), v);
            }
        }
    }

    out_req
}

pub fn header_map_to_vec(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(headers.len());
    for (name, val) in headers {
        if let Ok(s) = val.to_str() {
            out.push((name.as_str().to_ascii_lowercase(), s.to_string()));
        }
    }
    out
}

/// 发往远端 Mesh 节点时预先剔除借用方本机的敏感 Authorization 与机器指纹头：
/// 借用方自己的本地登录态绝不发给远端出借人。
fn sanitize_headers_for_mesh(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, val) in headers {
        let k = name.as_str().to_ascii_lowercase();
        if is_fingerprint_or_hop_header(&k) || k == "cookie" {
            continue;
        }
        if let Ok(s) = val.to_str() {
            out.push((k, s.to_string()));
        }
    }
    out
}

fn relay_client_for(cred: Option<&Credential>) -> reqwest::Client {
    match cred {
        Some(c) if !c.label.trim().is_empty() => crate::outbound::http_client_for_account(
            &format!("cursor:{}", c.label.trim().to_ascii_lowercase()),
        ),
        _ => crate::outbound::http_client(),
    }
}

/// 检查当前网关的 `cursor` 客户端路由是否指向某台远端 Mesh 出借节点的 Cursor 原生通道。
///
/// 支持三种配置写法：
/// - `cursor:mesh:<node_id>`（接入页显式选中「Mesh · <设备名>」）
/// - `<node_id>/cursor` 或 `mesh/<node_id>/cursor`
/// - `<peer_device_slug>/cursor`（且该设备开放了 `cursor` 通道）
pub fn resolve_mesh_cursor_peer(gw: &Gateway) -> Option<String> {
    resolve_mesh_cursor_peer_for(gw, &AuthPrincipal::Anonymous)
}

pub fn resolve_mesh_cursor_peer_for(gw: &Gateway, principal: &AuthPrincipal) -> Option<String> {
    let mesh = gw.mesh.as_ref()?;
    let configured =
        super::effective_cursor_route(gw, principal).map(|cr| cr.model.trim().to_string())?;
    if configured.is_empty() {
        return None;
    }
    if let Some(node_id) = configured.strip_prefix("cursor:mesh:") {
        let id = node_id.trim();
        if !id.is_empty() {
            return Some(id.to_string());
        }
    }
    let stripped = configured.strip_prefix("mesh/").unwrap_or(&configured);
    let (head, tail) = stripped.split_once('/')?;
    if !tail.eq_ignore_ascii_case("cursor") && !tail.to_ascii_lowercase().starts_with("cursor:") {
        return None;
    }
    let head_lower = head.trim().to_ascii_lowercase();
    for peer in mesh.blocking_peers() {
        let name_clean = peer.device_name.trim().to_ascii_lowercase();
        let name_slug = name_clean.replace(' ', "-");
        if peer.node_id.eq_ignore_ascii_case(&head_lower)
            || name_clean == head_lower
            || name_slug == head_lower
        {
            return Some(peer.node_id);
        }
    }
    None
}

/// 根据入站请求头动态解析当前 Cursor 网关对外可达基址（用于改写 `GetServerConfig` 的 `agent_url_config`）。
///
/// 优先级：
/// 1. 先读 `x-forwarded-host`，再回退到 `host`（取首个逗号分隔 token）；
///    若非空、不属于 Cursor 官方域名（`.cursor.sh` / `cursor.com`）且不是回环地址（`localhost` / `127.0.0.1` / `[::1]`）：
///    - 协议优先取 `x-forwarded-proto`（`https` / `http`）；
///    - 未提供时：公网域名默认 `"https"`；私网裸 IPv4 且显式带非 443 端口时取 `"http"`；
///    - 返回 `Some(format!("{scheme}://{host}"))`，让通过 `--test-backend-url=https://pool.example.com` 接入的远端客户端保持钉在云池域名上！
/// 2. 否则回退到 `gw.local_cursor_url()`。
pub fn resolve_cursor_gateway_url(gw: &Gateway, headers: &HeaderMap) -> Option<String> {
    let raw_host = headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            headers
                .get(axum::http::header::HOST)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(',').next())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });

    if let Some(candidate) = raw_host {
        let host = candidate
            .strip_prefix("https://")
            .or_else(|| candidate.strip_prefix("http://"))
            .unwrap_or(candidate)
            .trim_end_matches('/')
            .trim();

        if !host.is_empty() && !host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            let (host_only, port_opt) = split_host_and_port(host);
            let host_lower = host_only.to_ascii_lowercase();
            let is_cursor_official = host_lower == "cursor.sh"
                || host_lower.ends_with(".cursor.sh")
                || host_lower == "cursor.com"
                || host_lower.ends_with(".cursor.com");
            let is_loopback = host_lower == "localhost"
                || host_lower == "127.0.0.1"
                || host_lower.starts_with("127.")
                || host_lower == "[::1]"
                || host_lower == "::1";

            if !host_lower.is_empty() && !is_cursor_official && !is_loopback {
                let forwarded_proto = headers
                    .get("x-forwarded-proto")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.split(',').next())
                    .map(|s| s.trim().to_ascii_lowercase());

                let scheme = match forwarded_proto.as_deref() {
                    Some("https") => "https",
                    Some("http") => "http",
                    _ => {
                        if is_private_ipv4(&host_lower) && matches!(port_opt, Some(p) if p != 443) {
                            "http"
                        } else {
                            "https"
                        }
                    }
                };
                return Some(format!("{scheme}://{host}"));
            }
        }
    }

    gw.effective_public_url()
}

fn split_host_and_port(host: &str) -> (&str, Option<u16>) {
    if host.starts_with('[') {
        if let Some(close) = host.find(']') {
            let bracketed = &host[..=close];
            let rest = &host[close + 1..];
            let port = rest.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
            return (bracketed, port);
        }
        return (host, None);
    }
    if let Some((left, right)) = host.rsplit_once(':') {
        if !left.contains(':') && !right.is_empty() && right.bytes().all(|b| b.is_ascii_digit()) {
            return (left, right.parse::<u16>().ok());
        }
    }
    (host, None)
}

fn is_private_ipv4(host_only: &str) -> bool {
    let Ok(ip) = host_only.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let octets = ip.octets();
    ip.is_private() || ip.is_link_local() || (octets[0] == 100 && (64..=127).contains(&octets[1]))
}

// ============================================================================
// Connect-RPC `FLAG_END_STREAM` 错误嗅探、会话粘性与首帧前多号重试
// ============================================================================

pub const CONNECT_FLAG_COMPRESSED: u8 = 0x01;
pub const CONNECT_FLAG_END_STREAM: u8 = 0x02;

const MAX_END_STREAM_CAPTURE_BYTES: usize = 64 * 1024;
const MAX_PRE_FRAME_RETRY_BUFFER: usize = 256 * 1024;
const MAX_CURSOR_POOL_ATTEMPTS: usize = 3;

const STICKY_CONV_MAX_ENTRIES: usize = 512;
const STICKY_CONV_TTL: Duration = Duration::from_secs(2 * 60 * 60);

/// 会话级账号亲和性表：`conversation_id` -> `(preferred_account_label, touched_at)`
static STICKY_CURSOR_CONVERSATIONS: LazyLock<Mutex<HashMap<String, (String, Instant)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn get_sticky_account_label(conv_id: &str) -> Option<String> {
    let mut map = STICKY_CURSOR_CONVERSATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    map.retain(|_, (_, ts)| now.duration_since(*ts) < STICKY_CONV_TTL);
    if let Some((label, ts)) = map.get_mut(conv_id) {
        *ts = now;
        return Some(label.clone());
    }
    None
}

fn bind_sticky_account_label(conv_id: &str, account_label: &str) {
    if conv_id.trim().is_empty() || account_label.trim().is_empty() {
        return;
    }
    let mut map = STICKY_CURSOR_CONVERSATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    map.retain(|_, (_, ts)| now.duration_since(*ts) < STICKY_CONV_TTL);
    while map.len() >= STICKY_CONV_MAX_ENTRIES && !map.contains_key(conv_id) {
        let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, (_, ts))| *ts)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.remove(&oldest_key);
    }
    map.insert(conv_id.to_string(), (account_label.to_string(), now));
}

fn clear_sticky_account_if_matches(conv_id: &str, failed_label: &str) {
    let mut map = STICKY_CURSOR_CONVERSATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if map.get(conv_id).is_some_and(|(lbl, _)| lbl == failed_label) {
        map.remove(conv_id);
    }
}

/// 从请求头或首帧 Protobuf 载荷中提取 `conversation_id`（用于同一会话多轮粘性选号）。
pub fn extract_sticky_conversation_id(headers: &HeaderMap, initial_bytes: &[u8]) -> Option<String> {
    for hdr in ["x-cursor-conversation-id", "x-conversation-id"] {
        if let Some(val) = headers
            .get(hdr)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(val.to_string());
        }
    }

    if let Some(cid) = peek_conversation_id_from_payload(initial_bytes) {
        return Some(cid);
    }

    for hdr in ["x-request-id", "x-cursor-request-id"] {
        if let Some(val) = headers
            .get(hdr)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(val.to_string());
        }
    }
    None
}

fn extract_sticky_conversation_id_from_vec(
    headers: &[(String, String)],
    initial_bytes: &[u8],
) -> Option<String> {
    for target in ["x-cursor-conversation-id", "x-conversation-id"] {
        if let Some((_, val)) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(target)) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    if let Some(cid) = peek_conversation_id_from_payload(initial_bytes) {
        return Some(cid);
    }
    for target in ["x-request-id", "x-cursor-request-id"] {
        if let Some((_, val)) = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(target)) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn peek_conversation_id_from_payload(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    use super::proto::agent::v1 as agent;
    use super::proto::aiserver::v1 as ai;

    let mut candidates: Vec<Vec<u8>> = Vec::new();
    let mut decoder = crate::connect::EnvelopeDecoder::default();
    decoder.push(raw);
    if let Ok(Some(env)) = decoder.next_envelope() {
        if env.flags & CONNECT_FLAG_END_STREAM == 0 && !env.data.is_empty() {
            let dec = super::agent_server::decompress_if_needed(&env.data);
            candidates.push(dec);
            candidates.push(env.data);
        }
    } else {
        candidates.push(super::agent_server::extract_connect_payload(raw));
    }

    for payload in &candidates {
        if let Ok(client_msg) = agent::AgentClientMessage::decode(payload.as_slice()) {
            if let Some(agent::agent_client_message::Message::RunRequest(r)) = client_msg.message {
                if let Some(cid) = r
                    .conversation_id
                    .or(r.agent_session_id)
                    .or(r.conversation_group_id)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    return Some(cid);
                }
            }
        }
        if let Ok(run_req) = agent::AgentRunRequest::decode(payload.as_slice()) {
            if run_req.requested_model.is_some()
                || run_req.dev_raw_model_slug.is_some()
                || run_req.action.is_some()
            {
                if let Some(cid) = run_req
                    .conversation_id
                    .or(run_req.agent_session_id)
                    .or(run_req.conversation_group_id)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    return Some(cid);
                }
            }
        }
        if let Ok(append_req) = ai::BidiAppendRequest::decode(payload.as_slice()) {
            if let Some(rid) = append_req
                .request_id
                .map(|r| r.request_id.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                return Some(rid);
            }
        }
        if let Ok(inf_req) = crate::proto::InferenceStreamRequest::decode(payload.as_slice()) {
            if !inf_req.messages.is_empty() || inf_req.requested_model.is_some() {
                if let Some(cid) = inf_req
                    .conversation_id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                {
                    return Some(cid);
                }
            }
        }
    }
    None
}

/// 解析 Connect-RPC `FLAG_END_STREAM (0x02)` 尾帧 JSON 中的错误并分类为 `(UpstreamKind, http_status, summary)`。
pub fn classify_connect_error_kind(
    flags: u8,
    payload: &[u8],
) -> Option<(crate::error::UpstreamKind, u16, String)> {
    if flags & CONNECT_FLAG_END_STREAM == 0 || payload.is_empty() {
        return None;
    }
    let decoded_vec;
    let json_slice: &[u8] = if flags & CONNECT_FLAG_COMPRESSED != 0 {
        decoded_vec = super::agent_server::decompress_if_needed(payload);
        &decoded_vec
    } else {
        payload
    };

    let val: serde_json::Value = serde_json::from_slice(json_slice).ok()?;
    let err_obj = val.get("error").filter(|v| !v.is_null())?;

    let code = err_obj
        .get("code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let message = err_obj
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();

    let code_lower = code.to_ascii_lowercase();
    let haystack = format!("{code} {message} {err_obj}").to_ascii_lowercase();
    let summary = if !message.is_empty() && !code.is_empty() {
        format!("Cursor Connect error ({code}): {message}")
    } else if !message.is_empty() {
        format!("Cursor Connect error: {message}")
    } else if !code.is_empty() {
        format!("Cursor Connect error: {code}")
    } else {
        "Cursor Connect stream error".to_string()
    };

    let (kind, status) = if haystack.contains("too many computers")
        || code_lower == "unauthenticated"
        || code_lower == "permission_denied"
        || haystack.contains("unauthenticated")
        || haystack.contains("permission_denied")
        || haystack.contains("invalid token")
        || haystack.contains("unauthorized")
    {
        (crate::error::UpstreamKind::Auth, 401)
    } else if haystack.contains("usage limit")
        || haystack.contains("usage_limit")
        || haystack.contains("monthly limit")
        || haystack.contains("out of fast")
        || haystack.contains("quota")
    {
        (crate::error::UpstreamKind::Quota, 429)
    } else if code_lower == "rate_limit"
        || code_lower == "too_many_requests"
        || haystack.contains("rate_limit")
        || haystack.contains("rate limit")
        || haystack.contains("too_many_requests")
        || haystack.contains("too many requests")
    {
        (crate::error::UpstreamKind::RateLimit, 429)
    } else if code_lower == "resource_exhausted" || haystack.contains("resource_exhausted") {
        (crate::error::UpstreamKind::Quota, 429)
    } else {
        (crate::error::UpstreamKind::Upstream, 502)
    };

    Some((kind, status, summary))
}

/// 解析 Connect-RPC `FLAG_END_STREAM (0x02)` 尾帧 JSON 中的错误并分类为规范 `UpstreamError`。
pub fn classify_connect_end_stream_error(
    flags: u8,
    payload: &[u8],
) -> Option<crate::error::UpstreamError> {
    classify_connect_error_kind(flags, payload)
        .map(|(kind, status, summary)| crate::error::UpstreamError::new(kind, status, summary))
}

#[derive(Debug)]
enum SnifferState {
    ReadingHeader {
        header: [u8; 5],
        filled: usize,
    },
    SkippingData {
        remaining: usize,
    },
    ReadingEndStream {
        flags: u8,
        buf: Vec<u8>,
        remaining: usize,
    },
    Disabled,
}

/// 零延迟、零大块拷贝的 Connect-RPC 下行流信封嗅探器：
/// 对 `0x00` 数据帧仅推进字节计数，对 `0x02` EndStream 帧提取 JSON 错误分类。
pub struct ConnectFrameSniffer {
    state: SnifferState,
    saw_non_empty_data: bool,
    saw_end_stream: bool,
    pub detected_error: Option<crate::error::UpstreamError>,
}

impl Default for ConnectFrameSniffer {
    fn default() -> Self {
        Self::new(true)
    }
}

impl ConnectFrameSniffer {
    pub fn new(enabled: bool) -> Self {
        Self {
            state: if enabled {
                SnifferState::ReadingHeader {
                    header: [0; 5],
                    filled: 0,
                }
            } else {
                SnifferState::Disabled
            },
            saw_non_empty_data: false,
            saw_end_stream: false,
            detected_error: None,
        }
    }

    pub fn saw_non_empty_data_frame(&self) -> bool {
        self.saw_non_empty_data
    }

    pub fn saw_end_stream_frame(&self) -> bool {
        self.saw_end_stream
    }

    pub fn take_error(&mut self) -> Option<crate::error::UpstreamError> {
        self.detected_error.take()
    }

    pub fn feed(&mut self, mut chunk: &[u8]) {
        while !chunk.is_empty() {
            match &mut self.state {
                SnifferState::Disabled => return,
                SnifferState::ReadingHeader { header, filled } => {
                    let need = 5 - *filled;
                    let take = need.min(chunk.len());
                    header[*filled..*filled + take].copy_from_slice(&chunk[..take]);
                    *filled += take;
                    chunk = &chunk[take..];
                    if *filled == 5 {
                        let flags = header[0];
                        let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]])
                            as usize;
                        // 非法标志位或超大异常长度：放弃解析，不影响透传流本身
                        if flags & !0x03 != 0 || len > 64 * 1024 * 1024 {
                            self.state = SnifferState::Disabled;
                            return;
                        }
                        if flags & CONNECT_FLAG_END_STREAM != 0 {
                            self.saw_end_stream = true;
                            if len == 0 {
                                self.state = SnifferState::ReadingHeader {
                                    header: [0; 5],
                                    filled: 0,
                                };
                            } else if len <= MAX_END_STREAM_CAPTURE_BYTES {
                                self.state = SnifferState::ReadingEndStream {
                                    flags,
                                    buf: Vec::with_capacity(len),
                                    remaining: len,
                                };
                            } else {
                                self.state = SnifferState::SkippingData { remaining: len };
                            }
                        } else {
                            if len > 0 {
                                self.saw_non_empty_data = true;
                            }
                            if len == 0 {
                                self.state = SnifferState::ReadingHeader {
                                    header: [0; 5],
                                    filled: 0,
                                };
                            } else {
                                self.state = SnifferState::SkippingData { remaining: len };
                            }
                        }
                    }
                }
                SnifferState::SkippingData { remaining } => {
                    let skip = (*remaining).min(chunk.len());
                    *remaining -= skip;
                    chunk = &chunk[skip..];
                    if *remaining == 0 {
                        self.state = SnifferState::ReadingHeader {
                            header: [0; 5],
                            filled: 0,
                        };
                    }
                }
                SnifferState::ReadingEndStream {
                    flags,
                    buf,
                    remaining,
                } => {
                    let take = (*remaining).min(chunk.len());
                    buf.extend_from_slice(&chunk[..take]);
                    *remaining -= take;
                    chunk = &chunk[take..];
                    if *remaining == 0 {
                        let f = *flags;
                        let captured = std::mem::take(buf);
                        if self.detected_error.is_none() {
                            self.detected_error = classify_connect_end_stream_error(f, &captured);
                        }
                        self.state = SnifferState::ReadingHeader {
                            header: [0; 5],
                            filled: 0,
                        };
                    }
                }
            }
        }
    }
}

fn classify_http_failure(code_u16: u16) -> Option<crate::error::UpstreamError> {
    match code_u16 {
        401 | 403 => Some(crate::error::UpstreamError::new(
            crate::error::UpstreamKind::Auth,
            code_u16,
            format!("Cursor 上游鉴权拒绝 (HTTP {code_u16})"),
        )),
        429 => Some(crate::error::UpstreamError::new(
            crate::error::UpstreamKind::RateLimit,
            429,
            "Cursor 上游限流 (HTTP 429)",
        )),
        500..=599 => Some(crate::error::UpstreamError::new(
            crate::error::UpstreamKind::Upstream,
            code_u16,
            format!("Cursor 上游服务异常 (HTTP {code_u16})"),
        )),
        _ => None,
    }
}

fn is_connect_streaming_content_type(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/connect"))
}

fn copy_upstream_headers(
    upstream_headers: &reqwest::header::HeaderMap,
) -> Vec<(HeaderName, HeaderValue)> {
    let mut out = Vec::with_capacity(upstream_headers.len());
    for (name, val) in upstream_headers {
        let key = name.as_str().to_ascii_lowercase();
        if key == "content-length" || key == "transfer-encoding" {
            continue;
        }
        if let Ok(v) = HeaderValue::from_bytes(val.as_bytes()) {
            out.push((name.clone(), v));
        }
    }
    out
}

fn build_response_with_headers(
    code_u16: u16,
    headers: &[(HeaderName, HeaderValue)],
    body: Body,
) -> Response {
    let status = StatusCode::from_u16(code_u16).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    if let Some(hmap) = builder.headers_mut() {
        for (k, v) in headers {
            hmap.insert(k.clone(), v.clone());
        }
    }
    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Clone)]
struct NativeBillingCtx {
    gw: Arc<Gateway>,
    principal: AuthPrincipal,
    channel_id: &'static str,
    requested_path: String,
    started: Instant,
    attempt: u8,
}

impl NativeBillingCtx {
    fn settle_ok(&self, account: &str, code_u16: u16, usage: Usage) {
        settle_cursor_turn(
            &self.gw,
            &self.principal,
            CursorTurnSettlement {
                dialect: "cursor-native",
                channel_id: self.channel_id,
                account,
                requested: &self.requested_path,
                model: "cursor-native",
                routed: None,
                ok: true,
                status: code_u16,
                error_kind: None,
                error_msg: None,
                usage,
                usage_measured: false,
                ttft_ms: None,
                duration_ms: self.started.elapsed().as_millis() as u64,
                attempt: self.attempt,
            },
        );
    }

    fn settle_err(&self, account: &str, err: &crate::error::UpstreamError) {
        settle_cursor_turn(
            &self.gw,
            &self.principal,
            CursorTurnSettlement {
                dialect: "cursor-native",
                channel_id: self.channel_id,
                account,
                requested: &self.requested_path,
                model: "cursor-native",
                routed: None,
                ok: false,
                status: err.status,
                error_kind: Some(err.kind.as_str()),
                error_msg: Some(&err.message),
                usage: Usage::default(),
                usage_measured: false,
                ttft_ms: None,
                duration_ms: self.started.elapsed().as_millis() as u64,
                attempt: self.attempt,
            },
        );
    }
}

struct DownstreamReportGuard {
    lane: Arc<dyn Lane>,
    cred: Credential,
    conv_id: Option<String>,
    sniffer: ConnectFrameSniffer,
    total_bytes: usize,
    code_u16: u16,
    billing: Option<NativeBillingCtx>,
    reported: bool,
}

impl DownstreamReportGuard {
    fn finish(&mut self) {
        if self.reported {
            return;
        }
        self.reported = true;
        if let Some(ref err) = self.sniffer.detected_error {
            if let Some(ref cid) = self.conv_id {
                clear_sticky_account_if_matches(cid, &self.cred.label);
            }
            self.lane.report(&self.cred, "auto", Outcome::Err(err));
            if let Some(ref b) = self.billing {
                b.settle_err(&self.cred.label, err);
            }
        } else {
            let usage = Usage {
                output_tokens: (self.total_bytes / 4) as u32,
                ..Usage::default()
            };
            self.lane.report(&self.cred, "auto", Outcome::Ok(&usage));
            if let Some(ref b) = self.billing {
                b.settle_ok(&self.cred.label, self.code_u16, usage);
            }
        }
    }
}

impl Drop for DownstreamReportGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

#[allow(clippy::too_many_arguments)]
fn wrap_monitored_downstream<S>(
    code_u16: u16,
    headers: Vec<(HeaderName, HeaderValue)>,
    pre_chunks: Vec<Bytes>,
    mut rest_stream: S,
    lane: Arc<dyn Lane>,
    cred: Credential,
    conv_id: Option<String>,
    sniffer: ConnectFrameSniffer,
    initial_bytes_len: usize,
    billing: Option<NativeBillingCtx>,
) -> Response
where
    S: futures_util::Stream<Item = reqwest::Result<Bytes>> + Send + Unpin + 'static,
{
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(128);
    tokio::spawn(async move {
        let mut guard = DownstreamReportGuard {
            lane,
            cred,
            conv_id,
            sniffer,
            total_bytes: initial_bytes_len,
            code_u16,
            billing,
            reported: false,
        };
        for chunk in pre_chunks {
            if tx.send(Ok(chunk)).await.is_err() {
                guard.finish();
                return;
            }
        }
        while let Some(item) = rest_stream.next().await {
            match item {
                Ok(b) => {
                    guard.total_bytes += b.len();
                    guard.sniffer.feed(&b);
                    if tx.send(Ok(b)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    break;
                }
            }
        }
        guard.finish();
    });

    build_response_with_headers(
        code_u16,
        &headers,
        Body::from_stream(ReceiverStream::new(rx)),
    )
}

fn apply_pinned_machine_id(mut cred: Credential) -> Credential {
    if let Some(pin) =
        crate::outbound::pinned_machine_id_for_scope(&format!("cursor:{}", cred.label.trim()))
    {
        cred.identity = DeviceIdentity::pinned(&cred.access_token, pin);
    }
    cred
}

async fn acquire_pooled_cursor_cred(
    lane: &Arc<dyn Lane>,
    preferred_label: Option<&str>,
    exclude_labels: &[String],
) -> Option<Credential> {
    lane.acquire_preferred("auto", preferred_label, exclude_labels)
        .await
        .ok()
        .map(apply_pinned_machine_id)
}

async fn acquire_local_cursor_cred(
    gw: &Gateway,
    need_pool: bool,
    preferred_label: Option<&str>,
    exclude_labels: &[String],
) -> Option<(Arc<dyn Lane>, Credential)> {
    if !need_pool {
        return None;
    }
    let reg = gw.registry();
    let cursor_ch = reg.get(crate::channel::CURSOR)?;
    let cred = acquire_pooled_cursor_cred(&cursor_ch.lane, preferred_label, exclude_labels).await?;
    Some((cursor_ch.lane.clone(), cred))
}

async fn execute_outbound_request(
    out_req: reqwest::RequestBuilder,
    target_url: &str,
    lane_report: Option<(Arc<dyn Lane>, Credential)>,
    conv_id: Option<String>,
    billing: Option<NativeBillingCtx>,
) -> Response {
    match out_req.send().await {
        Ok(upstream_res) => {
            let code_u16 = upstream_res.status().as_u16();
            let resp_headers = copy_upstream_headers(upstream_res.headers());
            let is_connect = is_connect_streaming_content_type(upstream_res.headers());

            if let Some((lane, cred)) = lane_report {
                if let Some(http_err) = classify_http_failure(code_u16) {
                    if let Some(ref cid) = conv_id {
                        clear_sticky_account_if_matches(cid, &cred.label);
                    }
                    lane.report(&cred, "auto", Outcome::Err(&http_err));
                    if let Some(ref b) = billing {
                        b.settle_err(&cred.label, &http_err);
                    }
                    return build_response_with_headers(
                        code_u16,
                        &resp_headers,
                        Body::from_stream(upstream_res.bytes_stream()),
                    );
                }
                if (200..300).contains(&code_u16) {
                    if let Some(ref cid) = conv_id {
                        bind_sticky_account_label(cid, &cred.label);
                    }
                    if is_connect {
                        return wrap_monitored_downstream(
                            code_u16,
                            resp_headers,
                            Vec::new(),
                            upstream_res.bytes_stream(),
                            lane,
                            cred,
                            conv_id,
                            ConnectFrameSniffer::new(true),
                            0,
                            billing,
                        );
                    }
                    lane.report(&cred, "auto", Outcome::Ok(&Usage::default()));
                    if let Some(ref b) = billing {
                        b.settle_ok(&cred.label, code_u16, Usage::default());
                    }
                }
            } else if let Some(ref b) = billing {
                if let Some(http_err) = classify_http_failure(code_u16) {
                    b.settle_err("passthrough", &http_err);
                } else if (200..300).contains(&code_u16) {
                    b.settle_ok("passthrough", code_u16, Usage::default());
                }
            }

            build_response_with_headers(
                code_u16,
                &resp_headers,
                Body::from_stream(upstream_res.bytes_stream()),
            )
        }
        Err(err) => {
            let up_err = crate::error::UpstreamError::new(
                crate::error::UpstreamKind::Upstream,
                502,
                format!("Cursor 原生中继出站失败：{err}"),
            );
            if let Some((lane, cred)) = lane_report {
                if let Some(ref cid) = conv_id {
                    clear_sticky_account_if_matches(cid, &cred.label);
                }
                lane.report(&cred, "auto", Outcome::Err(&up_err));
                if let Some(ref b) = billing {
                    b.settle_err(&cred.label, &up_err);
                }
            } else if let Some(ref b) = billing {
                b.settle_err("passthrough", &up_err);
            }
            tracing::error!(error = %err, target = %target_url, "Cursor 原生中继出站失败");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

/// 本地 Cursor 号池缓冲请求（支持会话粘性与首帧前最多 3 个账号无缝重试）。
async fn relay_unary_with_pool_retry(
    gw: &Gateway,
    headers: &HeaderMap,
    req_body: Bytes,
    target_url: &str,
    mut billing: Option<NativeBillingCtx>,
) -> Option<Response> {
    let reg = gw.registry();
    let cursor_ch = reg.get(crate::channel::CURSOR)?;
    let lane = cursor_ch.lane.clone();
    let in_headers = header_map_to_vec(headers);
    let conv_id = extract_sticky_conversation_id(headers, &req_body);
    let sticky_label = conv_id.as_deref().and_then(get_sticky_account_label);

    let mut failed_labels: Vec<String> = Vec::new();

    for attempt in 0..MAX_CURSOR_POOL_ATTEMPTS {
        if let Some(ref mut b) = billing {
            b.attempt = (attempt + 1) as u8;
        }
        let preferred = if attempt == 0 {
            sticky_label.as_deref()
        } else {
            None
        };
        let Some(cred) = acquire_pooled_cursor_cred(&lane, preferred, &failed_labels).await else {
            break;
        };
        let already_failed_same = failed_labels.iter().any(|l| l == &cred.label);

        let client = relay_client_for(Some(&cred));
        let out_req =
            build_normalized_outbound_request(&client, target_url, &in_headers, Some(&cred))
                .body(req_body.clone());

        let upstream_res = match out_req.send().await {
            Ok(r) => r,
            Err(err) => {
                let up_err = crate::error::UpstreamError::new(
                    crate::error::UpstreamKind::Upstream,
                    502,
                    format!("Cursor 原生中继出站失败：{err}"),
                );
                if let Some(ref cid) = conv_id {
                    clear_sticky_account_if_matches(cid, &cred.label);
                }
                lane.report(&cred, "auto", Outcome::Err(&up_err));
                failed_labels.push(cred.label.clone());
                if attempt + 1 < MAX_CURSOR_POOL_ATTEMPTS && !already_failed_same {
                    continue;
                }
                if let Some(ref b) = billing {
                    b.settle_err(&cred.label, &up_err);
                }
                return Some(StatusCode::BAD_GATEWAY.into_response());
            }
        };

        let code_u16 = upstream_res.status().as_u16();
        let resp_headers = copy_upstream_headers(upstream_res.headers());

        if let Some(http_err) = classify_http_failure(code_u16) {
            if let Some(ref cid) = conv_id {
                clear_sticky_account_if_matches(cid, &cred.label);
            }
            lane.report(&cred, "auto", Outcome::Err(&http_err));
            failed_labels.push(cred.label.clone());
            if attempt + 1 < MAX_CURSOR_POOL_ATTEMPTS && !already_failed_same {
                continue;
            }
            if let Some(ref b) = billing {
                b.settle_err(&cred.label, &http_err);
            }
            return Some(build_response_with_headers(
                code_u16,
                &resp_headers,
                Body::from_stream(upstream_res.bytes_stream()),
            ));
        }

        let is_connect = is_connect_streaming_content_type(upstream_res.headers());
        if !(200..300).contains(&code_u16) || !is_connect {
            if (200..300).contains(&code_u16) {
                if let Some(ref cid) = conv_id {
                    bind_sticky_account_label(cid, &cred.label);
                }
                lane.report(&cred, "auto", Outcome::Ok(&Usage::default()));
                if let Some(ref b) = billing {
                    b.settle_ok(&cred.label, code_u16, Usage::default());
                }
            }
            return Some(build_response_with_headers(
                code_u16,
                &resp_headers,
                Body::from_stream(upstream_res.bytes_stream()),
            ));
        }

        // Connect 流式响应：在尚未吐出任何非空 0x00 数据帧前嗅探首帧，若立即返回 0x02 错误则自动切号重试！
        let mut byte_stream = upstream_res.bytes_stream();
        let mut sniffer = ConnectFrameSniffer::new(true);
        let mut pre_chunks: Vec<Bytes> = Vec::new();
        let mut pre_bytes_len = 0usize;
        let mut stream_read_err = false;

        while !sniffer.saw_non_empty_data_frame() && sniffer.detected_error.is_none() {
            match byte_stream.next().await {
                Some(Ok(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    pre_bytes_len += chunk.len();
                    sniffer.feed(&chunk);
                    pre_chunks.push(chunk);
                    if sniffer.saw_end_stream_frame() {
                        break;
                    }
                }
                Some(Err(_)) => {
                    stream_read_err = true;
                    break;
                }
                None => break,
            }
        }

        if stream_read_err && !sniffer.saw_non_empty_data_frame() {
            let up_err = crate::error::UpstreamError::new(
                crate::error::UpstreamKind::Upstream,
                502,
                "Cursor 上游首帧前断开连接",
            );
            if let Some(ref cid) = conv_id {
                clear_sticky_account_if_matches(cid, &cred.label);
            }
            lane.report(&cred, "auto", Outcome::Err(&up_err));
            failed_labels.push(cred.label.clone());
            if attempt + 1 < MAX_CURSOR_POOL_ATTEMPTS && !already_failed_same {
                continue;
            }
            if let Some(ref b) = billing {
                b.settle_err(&cred.label, &up_err);
            }
            return Some(StatusCode::BAD_GATEWAY.into_response());
        }

        if !sniffer.saw_non_empty_data_frame() {
            if let Some(conn_err) = sniffer.take_error() {
                if let Some(ref cid) = conv_id {
                    clear_sticky_account_if_matches(cid, &cred.label);
                }
                lane.report(&cred, "auto", Outcome::Err(&conn_err));
                failed_labels.push(cred.label.clone());
                if attempt + 1 < MAX_CURSOR_POOL_ATTEMPTS && !already_failed_same {
                    tracing::warn!(
                        attempt = attempt + 1,
                        account = %cred.label,
                        error = %conn_err.message,
                        "Cursor 号池账号首帧即返回 Connect 错误，自动切换下一账号重试"
                    );
                    continue;
                }
                if let Some(ref b) = billing {
                    b.settle_err(&cred.label, &conn_err);
                }
                let combined: Bytes = if pre_chunks.len() == 1 {
                    pre_chunks.into_iter().next().unwrap()
                } else {
                    let mut all = Vec::with_capacity(pre_bytes_len);
                    for c in pre_chunks {
                        all.extend_from_slice(&c);
                    }
                    Bytes::from(all)
                };
                return Some(build_response_with_headers(
                    code_u16,
                    &resp_headers,
                    Body::from(combined),
                ));
            }
        }

        if let Some(ref cid) = conv_id {
            bind_sticky_account_label(cid, &cred.label);
        }
        return Some(wrap_monitored_downstream(
            code_u16,
            resp_headers,
            pre_chunks,
            byte_stream,
            lane,
            cred,
            conv_id,
            sniffer,
            pre_bytes_len,
            billing,
        ));
    }

    None
}

/// 本地 Cursor 号池双向流请求（缓存初始入站帧，支持首帧前 HTTP 401/403/429/5xx 或 Connect `0x02` 错误最多 3 次切号重试）。
async fn relay_stream_with_pool_retry<S>(
    gw: &Gateway,
    headers: &HeaderMap,
    mut inbound_stream: S,
    target_url: &str,
    mut billing: Option<NativeBillingCtx>,
) -> Option<Response>
where
    S: futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + Unpin + 'static,
{
    let reg = gw.registry();
    let cursor_ch = reg.get(crate::channel::CURSOR)?;
    let lane = cursor_ch.lane.clone();
    let in_headers = header_map_to_vec(headers);

    // 1. 捕获初始入站帧（不等待双向流 EOF！）
    let mut initial_buf: Vec<u8> = Vec::new();
    let mut inbound_eof = false;
    let mut env_decoder = crate::connect::EnvelopeDecoder::default();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(item) = inbound_stream.next().await {
            match item {
                Ok(chunk) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    env_decoder.push(&chunk);
                    initial_buf.extend_from_slice(&chunk);
                    if matches!(env_decoder.next_envelope(), Ok(Some(_)))
                        || initial_buf.len() >= MAX_PRE_FRAME_RETRY_BUFFER
                    {
                        break;
                    }
                }
                Err(_) => {
                    inbound_eof = true;
                    break;
                }
            }
        }
        if initial_buf.is_empty() {
            inbound_eof = true;
        }
    })
    .await;

    let conv_id = extract_sticky_conversation_id(headers, &initial_buf);
    let sticky_label = conv_id.as_deref().and_then(get_sticky_account_label);
    let mut failed_labels: Vec<String> = Vec::new();
    let mut can_retry_further = initial_buf.len() <= MAX_PRE_FRAME_RETRY_BUFFER;

    for attempt in 0..MAX_CURSOR_POOL_ATTEMPTS {
        if let Some(ref mut b) = billing {
            b.attempt = (attempt + 1) as u8;
        }
        let preferred = if attempt == 0 {
            sticky_label.as_deref()
        } else {
            None
        };
        let Some(cred) = acquire_pooled_cursor_cred(&lane, preferred, &failed_labels).await else {
            break;
        };
        let already_failed_same = failed_labels.iter().any(|l| l == &cred.label);

        let (attempt_tx, attempt_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(256);
        if !initial_buf.is_empty() {
            let _ = attempt_tx.try_send(Ok(Bytes::copy_from_slice(&initial_buf)));
        }
        let mut attempt_tx_opt = if inbound_eof { None } else { Some(attempt_tx) };

        let client = relay_client_for(Some(&cred));
        let out_req =
            build_normalized_outbound_request(&client, target_url, &in_headers, Some(&cred))
                .body(reqwest::Body::wrap_stream(ReceiverStream::new(attempt_rx)));

        let send_fut = out_req.send();
        tokio::pin!(send_fut);

        let send_res = loop {
            tokio::select! {
                res = &mut send_fut => break res,
                maybe_in = inbound_stream.next(), if attempt_tx_opt.is_some() => {
                    match maybe_in {
                        Some(Ok(chunk)) => {
                            if !chunk.is_empty() {
                                if initial_buf.len() + chunk.len() <= MAX_PRE_FRAME_RETRY_BUFFER {
                                    initial_buf.extend_from_slice(&chunk);
                                } else {
                                    can_retry_further = false;
                                }
                                if let Some(ref tx) = attempt_tx_opt {
                                    let _ = tx.send(Ok(chunk)).await;
                                }
                            }
                        }
                        Some(Err(_)) | None => {
                            inbound_eof = true;
                            attempt_tx_opt = None;
                        }
                    }
                }
            }
        };

        let upstream_res = match send_res {
            Ok(r) => r,
            Err(err) => {
                let up_err = crate::error::UpstreamError::new(
                    crate::error::UpstreamKind::Upstream,
                    502,
                    format!("Cursor 双向中继连接失败：{err}"),
                );
                if let Some(ref cid) = conv_id {
                    clear_sticky_account_if_matches(cid, &cred.label);
                }
                lane.report(&cred, "auto", Outcome::Err(&up_err));
                failed_labels.push(cred.label.clone());
                drop(attempt_tx_opt);
                if attempt + 1 < MAX_CURSOR_POOL_ATTEMPTS
                    && can_retry_further
                    && !already_failed_same
                {
                    continue;
                }
                if let Some(ref b) = billing {
                    b.settle_err(&cred.label, &up_err);
                }
                return Some(StatusCode::BAD_GATEWAY.into_response());
            }
        };

        let code_u16 = upstream_res.status().as_u16();
        let resp_headers = copy_upstream_headers(upstream_res.headers());

        if let Some(http_err) = classify_http_failure(code_u16) {
            if let Some(ref cid) = conv_id {
                clear_sticky_account_if_matches(cid, &cred.label);
            }
            lane.report(&cred, "auto", Outcome::Err(&http_err));
            failed_labels.push(cred.label.clone());
            drop(attempt_tx_opt);
            if attempt + 1 < MAX_CURSOR_POOL_ATTEMPTS && can_retry_further && !already_failed_same {
                continue;
            }
            if let Some(ref b) = billing {
                b.settle_err(&cred.label, &http_err);
            }
            return Some(build_response_with_headers(
                code_u16,
                &resp_headers,
                Body::from_stream(upstream_res.bytes_stream()),
            ));
        }

        let is_connect = is_connect_streaming_content_type(upstream_res.headers());
        if !(200..300).contains(&code_u16) || !is_connect {
            if (200..300).contains(&code_u16) {
                if let Some(ref cid) = conv_id {
                    bind_sticky_account_label(cid, &cred.label);
                }
                lane.report(&cred, "auto", Outcome::Ok(&Usage::default()));
                if let Some(ref b) = billing {
                    b.settle_ok(&cred.label, code_u16, Usage::default());
                }
            }
            if let Some(tx) = attempt_tx_opt {
                tokio::spawn(async move {
                    while let Some(Ok(chunk)) = inbound_stream.next().await {
                        if !chunk.is_empty() && tx.send(Ok(chunk)).await.is_err() {
                            break;
                        }
                    }
                });
            }
            return Some(build_response_with_headers(
                code_u16,
                &resp_headers,
                Body::from_stream(upstream_res.bytes_stream()),
            ));
        }

        // 在吐出首个非空 0x00 数据帧前检查是否出现即时 0x02 EndStream 错误
        let mut byte_stream = upstream_res.bytes_stream();
        let mut sniffer = ConnectFrameSniffer::new(true);
        let mut pre_chunks: Vec<Bytes> = Vec::new();
        let mut pre_bytes_len = 0usize;
        let mut stream_read_err = false;

        while !sniffer.saw_non_empty_data_frame() && sniffer.detected_error.is_none() {
            tokio::select! {
                down_item = byte_stream.next() => {
                    match down_item {
                        Some(Ok(chunk)) => {
                            if chunk.is_empty() {
                                continue;
                            }
                            pre_bytes_len += chunk.len();
                            sniffer.feed(&chunk);
                            pre_chunks.push(chunk);
                            if sniffer.saw_end_stream_frame() {
                                break;
                            }
                        }
                        Some(Err(_)) => {
                            stream_read_err = true;
                            break;
                        }
                        None => break,
                    }
                }
                maybe_in = inbound_stream.next(), if attempt_tx_opt.is_some() => {
                    match maybe_in {
                        Some(Ok(chunk)) => {
                            if !chunk.is_empty() {
                                if initial_buf.len() + chunk.len() <= MAX_PRE_FRAME_RETRY_BUFFER {
                                    initial_buf.extend_from_slice(&chunk);
                                } else {
                                    can_retry_further = false;
                                }
                                if let Some(ref tx) = attempt_tx_opt {
                                    let _ = tx.send(Ok(chunk)).await;
                                }
                            }
                        }
                        Some(Err(_)) | None => {
                            inbound_eof = true;
                            attempt_tx_opt = None;
                        }
                    }
                }
            }
        }

        if stream_read_err && !sniffer.saw_non_empty_data_frame() {
            let up_err = crate::error::UpstreamError::new(
                crate::error::UpstreamKind::Upstream,
                502,
                "Cursor 上游双向流首帧前中断",
            );
            if let Some(ref cid) = conv_id {
                clear_sticky_account_if_matches(cid, &cred.label);
            }
            lane.report(&cred, "auto", Outcome::Err(&up_err));
            failed_labels.push(cred.label.clone());
            drop(attempt_tx_opt);
            if attempt + 1 < MAX_CURSOR_POOL_ATTEMPTS && can_retry_further && !already_failed_same {
                continue;
            }
            if let Some(ref b) = billing {
                b.settle_err(&cred.label, &up_err);
            }
            return Some(StatusCode::BAD_GATEWAY.into_response());
        }

        if !sniffer.saw_non_empty_data_frame() {
            if let Some(conn_err) = sniffer.take_error() {
                if let Some(ref cid) = conv_id {
                    clear_sticky_account_if_matches(cid, &cred.label);
                }
                lane.report(&cred, "auto", Outcome::Err(&conn_err));
                failed_labels.push(cred.label.clone());
                drop(attempt_tx_opt);
                if attempt + 1 < MAX_CURSOR_POOL_ATTEMPTS
                    && can_retry_further
                    && !already_failed_same
                {
                    tracing::warn!(
                        attempt = attempt + 1,
                        account = %cred.label,
                        error = %conn_err.message,
                        "Cursor 双向流首帧即返回 Connect 错误，自动切换下一号池账号重试"
                    );
                    continue;
                }
                if let Some(ref b) = billing {
                    b.settle_err(&cred.label, &conn_err);
                }
                let combined: Bytes = if pre_chunks.len() == 1 {
                    pre_chunks.into_iter().next().unwrap()
                } else {
                    let mut all = Vec::with_capacity(pre_bytes_len);
                    for c in pre_chunks {
                        all.extend_from_slice(&c);
                    }
                    Bytes::from(all)
                };
                return Some(build_response_with_headers(
                    code_u16,
                    &resp_headers,
                    Body::from(combined),
                ));
            }
        }

        // 首个真实数据帧已就绪：固定会话亲和性并将剩余入站流持续泵入当前账号上游！
        if let Some(ref cid) = conv_id {
            bind_sticky_account_label(cid, &cred.label);
        }
        if let Some(tx) = attempt_tx_opt {
            tokio::spawn(async move {
                while let Some(Ok(chunk)) = inbound_stream.next().await {
                    if !chunk.is_empty() && tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                }
            });
        }

        return Some(wrap_monitored_downstream(
            code_u16,
            resp_headers,
            pre_chunks,
            byte_stream,
            lane,
            cred,
            conv_id,
            sniffer,
            pre_bytes_len,
            billing,
        ));
    }

    None
}

///Connect-RPC 错误帧构造：当 Mesh 节点离线或拒绝时，给 Cursor IDE 返回可读的 Connect 错误而不是空 502。
fn connect_error_response(status: StatusCode, code: &str, message: &str) -> Response {
    let body = serde_json::json!({
        "code": code,
        "message": message,
    })
    .to_string();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .header("connect-protocol-version", "1")
        .body(Body::from(body))
        .unwrap_or_else(|_| status.into_response())
}

/// 经 Mesh 全双工加密隧道将单次缓冲请求转发至远端出借节点。
async fn relay_unary_via_mesh(
    mesh: &aetherhub_mesh::MeshService,
    peer_node_id: &str,
    headers: &HeaderMap,
    req_body: Bytes,
    path_and_query: &str,
    billing: Option<NativeBillingCtx>,
) -> Response {
    let clean_headers = sanitize_headers_for_mesh(headers);
    let bidi = match mesh
        .open_bidi_remote(peer_node_id, "cursor", "*", path_and_query, clean_headers)
        .await
    {
        Ok(s) => s,
        Err(err) => {
            if let Some(ref b) = billing {
                let up_err = crate::error::UpstreamError::new(
                    crate::error::UpstreamKind::Upstream,
                    502,
                    format!("Mesh Cursor 出借节点不可用：{err}"),
                );
                b.settle_err(peer_node_id, &up_err);
            }
            return connect_error_response(
                StatusCode::BAD_GATEWAY,
                "unavailable",
                &format!("Mesh Cursor 出借节点不可用：{err}"),
            );
        }
    };

    if !req_body.is_empty() {
        let _ = bidi.req_tx.send(req_body).await;
    }
    drop(bidi.req_tx);

    turn_bidi_events_into_response(bidi.resp_rx, peer_node_id.to_string(), billing).await
}

/// 经 Mesh 全双工加密隧道转发持续流式请求（如 `agent.v1.AgentService/Run` 双向流）。
async fn relay_stream_via_mesh<S>(
    mesh: &aetherhub_mesh::MeshService,
    peer_node_id: &str,
    headers: &HeaderMap,
    mut inbound_stream: S,
    path_and_query: &str,
    billing: Option<NativeBillingCtx>,
) -> Response
where
    S: futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + Unpin + 'static,
{
    let clean_headers = sanitize_headers_for_mesh(headers);
    let bidi = match mesh
        .open_bidi_remote(peer_node_id, "cursor", "*", path_and_query, clean_headers)
        .await
    {
        Ok(s) => s,
        Err(err) => {
            if let Some(ref b) = billing {
                let up_err = crate::error::UpstreamError::new(
                    crate::error::UpstreamKind::Upstream,
                    502,
                    format!("Mesh Cursor 出借节点不可用：{err}"),
                );
                b.settle_err(peer_node_id, &up_err);
            }
            return connect_error_response(
                StatusCode::BAD_GATEWAY,
                "unavailable",
                &format!("Mesh Cursor 出借节点不可用：{err}"),
            );
        }
    };

    let req_tx = bidi.req_tx;
    tokio::spawn(async move {
        while let Some(Ok(chunk)) = inbound_stream.next().await {
            if !chunk.is_empty() && req_tx.send(chunk).await.is_err() {
                break;
            }
        }
    });

    turn_bidi_events_into_response(bidi.resp_rx, peer_node_id.to_string(), billing).await
}

async fn turn_bidi_events_into_response(
    mut resp_rx: mpsc::Receiver<ConsumerBidiEvent>,
    peer_account: String,
    billing: Option<NativeBillingCtx>,
) -> Response {
    let first = resp_rx.recv().await;
    let (status, resp_headers) = match first {
        Some(ConsumerBidiEvent::ResponseHead { status, headers }) => (status, headers),
        Some(ConsumerBidiEvent::Error { code, message }) => {
            if let Some(ref b) = billing {
                let up_err = crate::error::UpstreamError::new(
                    crate::error::UpstreamKind::Upstream,
                    502,
                    format!("Mesh 出借节点拒绝：{message}"),
                );
                b.settle_err(&peer_account, &up_err);
            }
            return connect_error_response(
                StatusCode::BAD_GATEWAY,
                &code.to_ascii_lowercase(),
                &format!("Mesh 出借节点拒绝：{message}"),
            );
        }
        _ => {
            if let Some(ref b) = billing {
                let up_err = crate::error::UpstreamError::new(
                    crate::error::UpstreamKind::Upstream,
                    502,
                    "Mesh 出借节点在返回响应头前断开了连接",
                );
                b.settle_err(&peer_account, &up_err);
            }
            return connect_error_response(
                StatusCode::BAD_GATEWAY,
                "unavailable",
                "Mesh 出借节点在返回响应头前断开了连接",
            );
        }
    };

    let mut is_connect = false;
    let mut builder =
        Response::builder().status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY));
    if let Some(hmap) = builder.headers_mut() {
        for (k, v) in resp_headers {
            let kl = k.to_ascii_lowercase();
            if kl == "content-length" || kl == "transfer-encoding" {
                continue;
            }
            if kl == "content-type" && v.to_ascii_lowercase().contains("application/connect") {
                is_connect = true;
            }
            if let (Ok(hn), Ok(hv)) = (
                axum::http::HeaderName::from_bytes(kl.as_bytes()),
                HeaderValue::from_str(&v),
            ) {
                hmap.insert(hn, hv);
            }
        }
    }

    let (body_tx, body_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(128);
    tokio::spawn(async move {
        let mut sniffer = ConnectFrameSniffer::new(is_connect);
        let mut total_bytes = 0usize;
        while let Some(ev) = resp_rx.recv().await {
            match ev {
                ConsumerBidiEvent::Chunk(c) => {
                    total_bytes += c.len();
                    sniffer.feed(&c);
                    if body_tx.send(Ok(c)).await.is_err() {
                        break;
                    }
                }
                ConsumerBidiEvent::Error { message, .. } => {
                    let _ = body_tx
                        .send(Err(std::io::Error::other(message.clone())))
                        .await;
                    if let Some(ref b) = billing {
                        let up_err = crate::error::UpstreamError::new(
                            crate::error::UpstreamKind::Upstream,
                            502,
                            message,
                        );
                        b.settle_err(&peer_account, &up_err);
                    }
                    return;
                }
                ConsumerBidiEvent::Eof | ConsumerBidiEvent::ResponseHead { .. } => break,
            }
        }
        if let Some(ref b) = billing {
            if let Some(http_err) = classify_http_failure(status) {
                b.settle_err(&peer_account, &http_err);
            } else if let Some(ref conn_err) = sniffer.detected_error {
                b.settle_err(&peer_account, conn_err);
            } else if (200..300).contains(&status) {
                let usage = Usage {
                    output_tokens: (total_bytes / 4) as u32,
                    ..Usage::default()
                };
                b.settle_ok(&peer_account, status, usage);
            }
        }
    });

    builder
        .body(Body::from_stream(ReceiverStream::new(body_rx)))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// 处理来自 Cursor IDE 的原生缓冲请求（支持子密钥路由覆盖、通道权限门禁与用量记账）。
pub async fn handle_native_relay_for(
    State(gw): State<Arc<Gateway>>,
    principal: AuthPrincipal,
    headers: HeaderMap,
    req_body: Bytes,
    path_and_query: &str,
) -> Response {
    let is_server_cfg = super::control_plane::is_server_config_path(path_and_query);
    let is_statsig = super::control_plane::is_statsig_bootstrap_path(path_and_query);
    let is_relay_target = super::control_plane::is_relay_target_path(path_and_query);
    let is_billable = super::control_plane::is_billable_inference_path(path_and_query);

    // 若配置了远端 Mesh Cursor 出借节点，且属于对话/模型面 RPC，走 E2EE 全双工中继！
    if is_relay_target && !is_server_cfg && !is_statsig {
        if let (Some(mesh), Some(peer_node_id)) =
            (&gw.mesh, resolve_mesh_cursor_peer_for(&gw, &principal))
        {
            if is_billable {
                if let Some(sk) = principal.sub_key() {
                    if !sk.allows_channel(crate::channel::MESH)
                        && !sk.allows_channel(crate::channel::CURSOR)
                    {
                        return connect_error_response(
                            StatusCode::FORBIDDEN,
                            "permission_denied",
                            "该子密钥无权使用 Mesh / Cursor 通道",
                        );
                    }
                }
            }
            let billing = is_billable.then(|| NativeBillingCtx {
                gw: gw.clone(),
                principal,
                channel_id: crate::channel::MESH,
                requested_path: path_and_query.to_string(),
                started: Instant::now(),
                attempt: 1,
            });
            return relay_unary_via_mesh(
                mesh,
                &peer_node_id,
                &headers,
                req_body,
                path_and_query,
                billing,
            )
            .await;
        }
    }

    if is_billable {
        if let Some(sk) = principal.sub_key() {
            if !sk.allows_channel(crate::channel::CURSOR) {
                return connect_error_response(
                    StatusCode::FORBIDDEN,
                    "permission_denied",
                    "该子密钥无权使用 Cursor 原生通道",
                );
            }
        }
    }

    let billing = is_billable.then(|| NativeBillingCtx {
        gw: gw.clone(),
        principal,
        channel_id: crate::channel::CURSOR,
        requested_path: path_and_query.to_string(),
        started: Instant::now(),
        attempt: 1,
    });

    let base = upstream_base_for_path(path_and_query);
    let target_url = format!("{base}{path_and_query}");

    // 核心对话 / 模型面 RPC 且本地 Cursor 号池可用：启用会话粘性与首帧前多账号故障切换
    if is_relay_target && !is_server_cfg && !is_statsig {
        if let Some(pool_res) = relay_unary_with_pool_retry(
            &gw,
            &headers,
            req_body.clone(),
            &target_url,
            billing.clone(),
        )
        .await
        {
            return pool_res;
        }
    }

    let mut in_headers = header_map_to_vec(&headers);
    if is_server_cfg || is_statsig {
        // 控制面需要原地改写响应体：请求未压缩负载，防止向 gzip/br 压缩流尾部拼接明文字节导致客户端解压失败（120s 超时）
        in_headers.retain(|(k, _)| !k.eq_ignore_ascii_case("accept-encoding"));
    }
    let inbound_has_real_cursor_jwt = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.strip_prefix("Bearer ")
                .or_else(|| s.strip_prefix("bearer "))
        })
        .map(|tok| {
            let t = tok.trim();
            t.starts_with("eyJ")
                && t.split('.').count() == 3
                && !super::control_plane::is_nexus_issued_jwt(t)
        })
        .unwrap_or(false);
    let conv_id = extract_sticky_conversation_id(&headers, &req_body);
    let sticky_label = conv_id.as_deref().and_then(get_sticky_account_label);
    let need_pool_cred = is_relay_target || (is_server_cfg && !inbound_has_real_cursor_jwt);
    let cred_pair =
        acquire_local_cursor_cred(&gw, need_pool_cred, sticky_label.as_deref(), &[]).await;
    let client = relay_client_for(cred_pair.as_ref().map(|(_, c)| c));
    let out_req = build_normalized_outbound_request(
        &client,
        &target_url,
        &in_headers,
        cred_pair.as_ref().map(|(_, c)| c),
    )
    .body(req_body);

    let res = execute_outbound_request(out_req, &target_url, cred_pair, conv_id, billing).await;
    if !is_server_cfg && !is_statsig {
        return res;
    }

    // 控制面拦截改写：GetServerConfig（拢回对外/本地网关 URL + 强制 HTTP/2）与 BootstrapStatsig（关 local_loop）
    if !res.status().is_success() {
        return res;
    }
    let (mut parts, body) = res.into_parts();
    let Ok(raw_bytes) = axum::body::to_bytes(body, crate::server::MAX_BODY_BYTES).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let ce = parts
        .headers
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let decoded_bytes: Bytes = if ce.is_empty() || ce == "identity" {
        raw_bytes
    } else if ce == "gzip" {
        use std::io::Read as _;
        let mut dec = flate2::read::GzDecoder::new(&raw_bytes[..]);
        let mut out = Vec::new();
        if dec.read_to_end(&mut out).is_ok() {
            parts.headers.remove(axum::http::header::CONTENT_ENCODING);
            Bytes::from(out)
        } else {
            return Response::from_parts(parts, Body::from(raw_bytes));
        }
    } else {
        // 未知压缩编码原样透传，绝不破坏压缩流
        return Response::from_parts(parts, Body::from(raw_bytes));
    };
    let ct = parts
        .headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let rewritten = if is_server_cfg {
        let gateway_url = resolve_cursor_gateway_url(&gw, &headers)
            .unwrap_or_else(|| "http://localhost:8787".to_string());
        super::control_plane::rewrite_server_config_body(
            &decoded_bytes,
            ct.as_deref(),
            &gateway_url,
        )
    } else {
        super::control_plane::rewrite_statsig_bootstrap_body(&decoded_bytes, ct.as_deref())
    };
    parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(rewritten))
}

/// 处理来自 Cursor IDE 的原生缓冲请求（本地号池归一化 / 远端 Mesh 透传 + 控制面重写）。
pub async fn handle_native_relay(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    req_body: Bytes,
    path_and_query: &str,
) -> Response {
    handle_native_relay_for(
        State(gw),
        AuthPrincipal::Anonymous,
        headers,
        req_body,
        path_and_query,
    )
    .await
}

/// 处理以流式 Body 形式传入的原生 Connect-RPC 请求（支持子密钥路由覆盖、通道权限门禁与用量记账）。
pub async fn handle_native_relay_stream_for<S>(
    State(gw): State<Arc<Gateway>>,
    principal: AuthPrincipal,
    headers: HeaderMap,
    inbound_stream: S,
    path_and_query: &str,
) -> Response
where
    S: futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + Unpin + 'static,
{
    let is_relay_target = super::control_plane::is_relay_target_path(path_and_query);
    let is_billable = super::control_plane::is_billable_inference_path(path_and_query);
    if is_relay_target {
        if let (Some(mesh), Some(peer_node_id)) =
            (&gw.mesh, resolve_mesh_cursor_peer_for(&gw, &principal))
        {
            if is_billable {
                if let Some(sk) = principal.sub_key() {
                    if !sk.allows_channel(crate::channel::MESH)
                        && !sk.allows_channel(crate::channel::CURSOR)
                    {
                        return connect_error_response(
                            StatusCode::FORBIDDEN,
                            "permission_denied",
                            "该子密钥无权使用 Mesh / Cursor 通道",
                        );
                    }
                }
            }
            let billing = is_billable.then(|| NativeBillingCtx {
                gw: gw.clone(),
                principal,
                channel_id: crate::channel::MESH,
                requested_path: path_and_query.to_string(),
                started: Instant::now(),
                attempt: 1,
            });
            return relay_stream_via_mesh(
                mesh,
                &peer_node_id,
                &headers,
                inbound_stream,
                path_and_query,
                billing,
            )
            .await;
        }
    }

    if is_billable {
        if let Some(sk) = principal.sub_key() {
            if !sk.allows_channel(crate::channel::CURSOR) {
                return connect_error_response(
                    StatusCode::FORBIDDEN,
                    "permission_denied",
                    "该子密钥无权使用 Cursor 原生通道",
                );
            }
        }
    }

    let billing = is_billable.then(|| NativeBillingCtx {
        gw: gw.clone(),
        principal,
        channel_id: crate::channel::CURSOR,
        requested_path: path_and_query.to_string(),
        started: Instant::now(),
        attempt: 1,
    });

    let base = upstream_base_for_path(path_and_query);
    let target_url = format!("{base}{path_and_query}");

    if is_relay_target && gw.registry().get(crate::channel::CURSOR).is_some() {
        if let Some(pool_res) =
            relay_stream_with_pool_retry(&gw, &headers, inbound_stream, &target_url, billing).await
        {
            return pool_res;
        }
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    let in_headers = header_map_to_vec(&headers);
    let conv_id = extract_sticky_conversation_id(&headers, &[]);
    let sticky_label = conv_id.as_deref().and_then(get_sticky_account_label);
    let cred_pair =
        acquire_local_cursor_cred(&gw, is_relay_target, sticky_label.as_deref(), &[]).await;
    let client = relay_client_for(cred_pair.as_ref().map(|(_, c)| c));
    let reqwest_body = reqwest::Body::wrap_stream(inbound_stream);
    let out_req = build_normalized_outbound_request(
        &client,
        &target_url,
        &in_headers,
        cred_pair.as_ref().map(|(_, c)| c),
    )
    .body(reqwest_body);

    execute_outbound_request(out_req, &target_url, cred_pair, conv_id, billing).await
}

/// 处理以流式 Body 形式传入的原生 Connect-RPC 请求（如 `agent.v1.AgentService/Run` 双向长流）。
pub async fn handle_native_relay_stream<S>(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    inbound_stream: S,
    path_and_query: &str,
) -> Response
where
    S: futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + Unpin + 'static,
{
    handle_native_relay_stream_for(
        State(gw),
        AuthPrincipal::Anonymous,
        headers,
        inbound_stream,
        path_and_query,
    )
    .await
}

/// 兼容旧签名的 Body 包装入口。
pub async fn handle_native_relay_body(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    reqwest_body: reqwest::Body,
    path_and_query: &str,
) -> Response {
    let base = upstream_base_for_path(path_and_query);
    let target_url = format!("{base}{path_and_query}");
    let in_headers = header_map_to_vec(&headers);
    let is_relay_target = super::control_plane::is_relay_target_path(path_and_query);
    let conv_id = extract_sticky_conversation_id(&headers, &[]);
    let sticky_label = conv_id.as_deref().and_then(get_sticky_account_label);
    let cred_pair =
        acquire_local_cursor_cred(&gw, is_relay_target, sticky_label.as_deref(), &[]).await;
    let client = relay_client_for(cred_pair.as_ref().map(|(_, c)| c));
    let out_req = build_normalized_outbound_request(
        &client,
        &target_url,
        &in_headers,
        cred_pair.as_ref().map(|(_, c)| c),
    )
    .body(reqwest_body);

    execute_outbound_request(out_req, &target_url, cred_pair, conv_id, None).await
}

/// 出借方一侧的执行器：当远端已授权设备经 Mesh 双向流调用本机 `cursor` 通道时，
/// 从本机 Cursor `RelayLane` 取可用账号（凭证不出本机）、归一化 `x-cursor-checksum` 等指纹头，
/// 向官方 `api2.cursor.sh` 或 `agent.global.api5.cursor.sh` 发起真实的 HTTP/2 双向流（带首包前 3 次故障切换重试）。
pub async fn serve_lender_cursor_bidi(
    lane: Arc<dyn Lane>,
    ledger: Arc<crate::ledger::Ledger>,
    path_and_query: String,
    inbound_headers: Vec<(String, String)>,
    mut req_rx: mpsc::Receiver<Bytes>,
) -> Result<BidiUpstreamResponse, String> {
    let started = std::time::Instant::now();

    // 快速偷看首个入站块（如有）以提取会话粘性 ID，同时不阻塞空体一元请求
    let mut initial_buf = Vec::new();
    let mut inbound_eof = false;
    match tokio::time::timeout(Duration::from_millis(50), req_rx.recv()).await {
        Ok(Some(c)) => initial_buf.extend_from_slice(&c),
        Ok(None) => inbound_eof = true,
        Err(_) => {}
    }
    let conv_id = extract_sticky_conversation_id_from_vec(&inbound_headers, &initial_buf);
    let sticky_label = conv_id.as_deref().and_then(get_sticky_account_label);

    let base = upstream_base_for_path(&path_and_query);
    let target_url = format!("{base}{path_and_query}");
    let mut failed_labels: Vec<String> = Vec::new();
    let mut can_retry_further = initial_buf.len() <= MAX_PRE_FRAME_RETRY_BUFFER;

    type OutboundBodySender = mpsc::Sender<Result<Bytes, std::io::Error>>;
    let mut chosen: Option<(Credential, reqwest::Response, Option<OutboundBodySender>)> = None;
    let mut last_err_msg: Option<String> = None;

    for attempt in 0..MAX_CURSOR_POOL_ATTEMPTS {
        let preferred = if attempt == 0 {
            sticky_label.as_deref()
        } else {
            None
        };
        let cred = match acquire_pooled_cursor_cred(&lane, preferred, &failed_labels).await {
            Some(c) => c,
            None => match lane.acquire("auto").await {
                Ok(c) => apply_pinned_machine_id(c),
                Err(e) => {
                    if let Some(prev) = last_err_msg.take() {
                        return Err(prev);
                    }
                    return Err(format!("出借方 Cursor 号池暂无可用账号：{e}"));
                }
            },
        };
        let already_failed_same = failed_labels.iter().any(|l| l == &cred.label);

        let (attempt_tx, attempt_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(256);
        if !initial_buf.is_empty() {
            let _ = attempt_tx.try_send(Ok(Bytes::copy_from_slice(&initial_buf)));
        }
        let mut attempt_tx_opt = if inbound_eof { None } else { Some(attempt_tx) };

        let client = relay_client_for(Some(&cred));
        let out_req =
            build_normalized_outbound_request(&client, &target_url, &inbound_headers, Some(&cred))
                .body(reqwest::Body::wrap_stream(ReceiverStream::new(attempt_rx)));

        let send_fut = out_req.send();
        tokio::pin!(send_fut);
        let send_res = loop {
            tokio::select! {
                res = &mut send_fut => break res,
                maybe_chunk = req_rx.recv(), if attempt_tx_opt.is_some() => {
                    match maybe_chunk {
                        Some(chunk) => {
                            if !chunk.is_empty() {
                                if initial_buf.len() + chunk.len() <= MAX_PRE_FRAME_RETRY_BUFFER {
                                    initial_buf.extend_from_slice(&chunk);
                                } else {
                                    can_retry_further = false;
                                }
                                if let Some(ref tx) = attempt_tx_opt {
                                    let _ = tx.send(Ok(chunk)).await;
                                }
                            }
                        }
                        None => {
                            inbound_eof = true;
                            attempt_tx_opt = None;
                        }
                    }
                }
            }
        };

        match send_res {
            Ok(upstream_res) => {
                let status = upstream_res.status().as_u16();
                if let Some(up_err) = classify_http_failure(status) {
                    if let Some(ref cid) = conv_id {
                        clear_sticky_account_if_matches(cid, &cred.label);
                    }
                    lane.report(&cred, "auto", Outcome::Err(&up_err));
                    ledger.record_lent(
                        "cursor",
                        &cred.label,
                        "cursor-native",
                        crate::ledger::LentOutcome::Failed(&up_err),
                        started.elapsed().as_millis() as u64,
                    );
                    failed_labels.push(cred.label.clone());
                    drop(attempt_tx_opt);
                    if attempt + 1 < MAX_CURSOR_POOL_ATTEMPTS
                        && can_retry_further
                        && !already_failed_same
                    {
                        continue;
                    }
                    chosen = Some((cred, upstream_res, None));
                    break;
                }
                chosen = Some((cred, upstream_res, attempt_tx_opt));
                break;
            }
            Err(err) => {
                if let Some(ref cid) = conv_id {
                    clear_sticky_account_if_matches(cid, &cred.label);
                }
                let up_err = crate::error::UpstreamError::new(
                    crate::error::UpstreamKind::Upstream,
                    502,
                    format!("连接 Cursor 官方上游失败：{err}"),
                );
                lane.report(&cred, "auto", Outcome::Err(&up_err));
                ledger.record_lent(
                    "cursor",
                    &cred.label,
                    "cursor-native",
                    crate::ledger::LentOutcome::Failed(&up_err),
                    started.elapsed().as_millis() as u64,
                );
                last_err_msg = Some(up_err.message.clone());
                failed_labels.push(cred.label.clone());
                drop(attempt_tx_opt);
                if attempt + 1 < MAX_CURSOR_POOL_ATTEMPTS
                    && can_retry_further
                    && !already_failed_same
                {
                    continue;
                }
                return Err(up_err.message);
            }
        }
    }

    let Some((cred, upstream_res, attempt_tx_opt)) = chosen else {
        return Err(last_err_msg.unwrap_or_else(|| "出借方 Cursor 号池暂无可用账号".to_string()));
    };

    if let Some(tx) = attempt_tx_opt {
        tokio::spawn(async move {
            while let Some(chunk) = req_rx.recv().await {
                if !chunk.is_empty() && tx.send(Ok(chunk)).await.is_err() {
                    break;
                }
            }
        });
    }

    let status = upstream_res.status().as_u16();
    let is_connect = is_connect_streaming_content_type(upstream_res.headers());
    let mut resp_headers = Vec::new();
    for (name, val) in upstream_res.headers() {
        let k = name.as_str().to_ascii_lowercase();
        if k == "content-length" || k == "transfer-encoding" {
            continue;
        }
        if let Ok(v) = val.to_str() {
            resp_headers.push((k, v.to_string()));
        }
    }

    if let Some(up_err) = classify_http_failure(status) {
        if let Some(ref cid) = conv_id {
            clear_sticky_account_if_matches(cid, &cred.label);
        }
        lane.report(&cred, "auto", Outcome::Err(&up_err));
        ledger.record_lent(
            "cursor",
            &cred.label,
            "cursor-native",
            crate::ledger::LentOutcome::Failed(&up_err),
            started.elapsed().as_millis() as u64,
        );
    }

    let (body_tx, body_rx) = mpsc::channel::<Result<Bytes, String>>(128);
    let label = cred.label.clone();
    let lane_for_stream = lane.clone();
    tokio::spawn(async move {
        let mut byte_stream = upstream_res.bytes_stream();
        let mut sniffer = ConnectFrameSniffer::new(is_connect);
        let mut total_bytes = 0usize;
        while let Some(chunk_res) = byte_stream.next().await {
            match chunk_res {
                Ok(b) => {
                    total_bytes += b.len();
                    sniffer.feed(&b);
                    if body_tx.send(Ok(b)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = body_tx.send(Err(format!("上游流读取中断：{e}"))).await;
                    if (200..300).contains(&status) {
                        if let Some(up_err) = sniffer.take_error() {
                            if let Some(ref cid) = conv_id {
                                clear_sticky_account_if_matches(cid, &cred.label);
                            }
                            lane_for_stream.report(&cred, "auto", Outcome::Err(&up_err));
                            ledger.record_lent(
                                "cursor",
                                &label,
                                "cursor-native",
                                crate::ledger::LentOutcome::Failed(&up_err),
                                started.elapsed().as_millis() as u64,
                            );
                        }
                    }
                    return;
                }
            }
        }
        if (200..300).contains(&status) {
            let turn_ms = started.elapsed().as_millis() as u64;
            if let Some(up_err) = sniffer.take_error() {
                if let Some(ref cid) = conv_id {
                    clear_sticky_account_if_matches(cid, &cred.label);
                }
                lane_for_stream.report(&cred, "auto", Outcome::Err(&up_err));
                ledger.record_lent(
                    "cursor",
                    &label,
                    "cursor-native",
                    crate::ledger::LentOutcome::Failed(&up_err),
                    turn_ms,
                );
            } else {
                if let Some(ref cid) = conv_id {
                    bind_sticky_account_label(cid, &cred.label);
                }
                let done = crate::normalized::Completion {
                    text: String::new(),
                    thinking: String::new(),
                    tool_calls: Vec::new(),
                    finish_reason: crate::normalized::FinishReason::Stop,
                    usage: Usage {
                        output_tokens: (total_bytes / 4) as u32,
                        ..Usage::default()
                    },
                    usage_measured: false,
                    routed_model: Some("cursor-native".into()),
                    ttft_ms: None,
                    turn_ms,
                    raw_response: None,
                    thinking_signature: None,
                    redacted_thinking: None,
                };
                lane_for_stream.report(&cred, "auto", Outcome::Ok(&done.usage));
                ledger.record_lent(
                    "cursor",
                    &label,
                    "cursor-native",
                    crate::ledger::LentOutcome::Served(&done),
                    turn_ms,
                );
            }
        }
    });

    Ok(BidiUpstreamResponse {
        status,
        headers: resp_headers,
        body_rx,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_gateway() -> Gateway {
        struct DummyUpstream;
        impl crate::upstream::Upstream for DummyUpstream {
            fn stream<'a>(
                &'a self,
                _credential: &'a crate::lane::Credential,
                _request: &'a crate::normalized::ChatRequest,
                _on_delta: crate::upstream::DeltaSink<'a>,
            ) -> crate::lane::BoxFuture<
                'a,
                Result<crate::normalized::Completion, crate::error::UpstreamError>,
            > {
                Box::pin(async { unimplemented!() })
            }
        }
        let lane = Arc::new(crate::lane::StaticLane::new(Credential {
            label: "test".into(),
            access_token: "".into(),
            identity: DeviceIdentity::derived("tok"),
        }));
        Gateway::single(lane, Arc::new(DummyUpstream))
    }

    #[test]
    fn routes_agent_v1_to_api5_and_aiserver_to_api2() {
        assert_eq!(
            upstream_base_for_path("/agent.v1.AgentService/Run"),
            AGENT_GLOBAL_API5
        );
        assert_eq!(
            upstream_base_for_path("/aiserver.v1.BackgroundComposerService/List"),
            AGENT_GLOBAL_API5
        );
        assert_eq!(
            upstream_base_for_path("/aiserver.v1.AiService/AvailableModels"),
            DEFAULT_CURSOR_API2
        );
        assert_eq!(
            upstream_base_for_path("/aiserver.v1.RepositoryService/SyncMerkleSubtreeV2"),
            DEFAULT_CURSOR_API2
        );
    }

    #[test]
    fn resolves_cursor_gateway_url_for_cloud_lan_and_loopback() {
        let gw = dummy_gateway();

        // 1. x-forwarded-host + x-forwarded-proto (反向代理 / Cloudflare 云池)
        let mut h1 = HeaderMap::new();
        h1.insert(
            "x-forwarded-host",
            HeaderValue::from_static("pool.example.com, edge.internal"),
        );
        h1.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        h1.insert("host", HeaderValue::from_static("127.0.0.1:8787"));
        assert_eq!(
            resolve_cursor_gateway_url(&gw, &h1).as_deref(),
            Some("https://pool.example.com")
        );

        // 2. 直连域名 Host（未带 x-forwarded-proto 时默认 https）
        let mut h2 = HeaderMap::new();
        h2.insert("host", HeaderValue::from_static("cursor-pool.company.io"));
        assert_eq!(
            resolve_cursor_gateway_url(&gw, &h2).as_deref(),
            Some("https://cursor-pool.company.io")
        );

        // 3. 局域网裸私网 IPv4 + 非 443 显式端口 -> 默认 http
        let mut h3 = HeaderMap::new();
        h3.insert("host", HeaderValue::from_static("192.168.1.50:8787"));
        assert_eq!(
            resolve_cursor_gateway_url(&gw, &h3).as_deref(),
            Some("http://192.168.1.50:8787")
        );

        // 4. 官方域名与回环地址一律忽略并回退到 gw.local_cursor_url()
        for ignored in [
            "api2.cursor.sh",
            "agent.global.api5.cursor.sh",
            "www.cursor.com",
            "localhost:8787",
            "127.0.0.1:8787",
            "[::1]:8787",
        ] {
            let mut h = HeaderMap::new();
            h.insert("host", HeaderValue::from_str(ignored).unwrap());
            assert_eq!(
                resolve_cursor_gateway_url(&gw, &h),
                gw.local_cursor_url(),
                "host {ignored} must fall back to local_cursor_url"
            );
        }
    }

    #[test]
    fn classifies_connect_end_stream_errors_and_streams_across_split_chunks() {
        // 1. Quota: resource_exhausted / usage limit
        let quota_json =
            br#"{"error":{"code":"resource_exhausted","message":"You have hit your usage limit"}}"#;
        let (kind_q, _, _) = classify_connect_error_kind(CONNECT_FLAG_END_STREAM, quota_json)
            .expect("quota error classified");
        assert!(matches!(kind_q, crate::error::UpstreamKind::Quota));

        // 2. RateLimit: rate_limit / too_many_requests
        let rl_json = br#"{"error":{"code":"too_many_requests","message":"rate_limit exceeded"}}"#;
        let (kind_r, _, _) = classify_connect_error_kind(CONNECT_FLAG_END_STREAM, rl_json)
            .expect("rate limit classified");
        assert!(matches!(kind_r, crate::error::UpstreamKind::RateLimit));

        // 3. Auth: unauthenticated / permission_denied / Too many computers
        for auth_json in [
            &br#"{"error":{"code":"unauthenticated","message":"Invalid session"}}"#[..],
            &br#"{"error":{"code":"permission_denied","message":"Forbidden"}}"#[..],
            &br#"{"error":{"code":"resource_exhausted","message":"Too many computers used on this account"}}"#[..],
        ] {
            let (kind_a, _, _) =
                classify_connect_error_kind(CONNECT_FLAG_END_STREAM, auth_json).unwrap();
            assert!(matches!(kind_a, crate::error::UpstreamKind::Auth));
        }

        // 4. 正常空结束帧 `{}` 不报错
        assert!(classify_connect_error_kind(CONNECT_FLAG_END_STREAM, b"{}").is_none());

        // 5. ConnectFrameSniffer 逐字节切分流式解析验证（零数据帧 + 0x02 错误帧 vs 有数据帧 + 0x02 错误帧）
        let mut frame = Vec::new();
        frame.push(CONNECT_FLAG_END_STREAM);
        frame.extend_from_slice(&(quota_json.len() as u32).to_be_bytes());
        frame.extend_from_slice(quota_json);

        let mut sniffer = ConnectFrameSniffer::new(true);
        for b in frame.chunks(3) {
            sniffer.feed(b);
        }
        assert!(!sniffer.saw_non_empty_data_frame());
        assert!(sniffer.saw_end_stream_frame());
        assert!(sniffer.take_error().is_some());

        // 先有一帧 0x00 数据再跟正常 0x02 `{}`
        let mut ok_stream = vec![
            0x00,
            0,
            0,
            0,
            4,
            1,
            2,
            3,
            4,
            CONNECT_FLAG_END_STREAM,
            0,
            0,
            0,
            2,
        ];
        ok_stream.extend_from_slice(b"{}");
        let mut sniffer2 = ConnectFrameSniffer::new(true);
        for b in ok_stream.chunks(2) {
            sniffer2.feed(b);
        }
        assert!(sniffer2.saw_non_empty_data_frame());
        assert!(sniffer2.saw_end_stream_frame());
        assert!(sniffer2.take_error().is_none());
    }

    #[test]
    fn sticky_conversation_affinity_tracks_and_clears_failed_account() {
        let cid = "conv-sticky-unit-test-1";
        bind_sticky_account_label(cid, "acct-alpha@example.com");
        assert_eq!(
            get_sticky_account_label(cid).as_deref(),
            Some("acct-alpha@example.com")
        );
        clear_sticky_account_if_matches(cid, "other@example.com");
        assert_eq!(
            get_sticky_account_label(cid).as_deref(),
            Some("acct-alpha@example.com")
        );
        clear_sticky_account_if_matches(cid, "acct-alpha@example.com");
        assert!(get_sticky_account_label(cid).is_none());

        // 从 AgentClientMessage(RunRequest) 首包自动提取 conversation_id
        use super::super::proto::agent::v1 as agent;
        let run_req = agent::AgentRunRequest {
            conversation_id: Some("conv-proto-peek-42".into()),
            requested_model: Some(agent::RequestedModel {
                model_id: "claude-3.7-sonnet".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let client_msg = agent::AgentClientMessage {
            message: Some(agent::agent_client_message::Message::RunRequest(run_req)),
        };
        let encoded = crate::connect::Envelope::message(client_msg.encode_to_vec()).encode();
        let empty_headers = HeaderMap::new();
        assert_eq!(
            extract_sticky_conversation_id(&empty_headers, &encoded).as_deref(),
            Some("conv-proto-peek-42")
        );
    }

    #[test]
    fn normalizes_device_fingerprint_headers_for_pooled_account() {
        let jwt =
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhdXRoa2l0fHVzZXJfUE9PTDEiLCJleHAiOjk5OTk5OTk5OTl9.sig";
        let cred = Credential {
            label: "pool@example.com".into(),
            access_token: jwt.into(),
            identity: DeviceIdentity::derived(jwt),
        };
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let inbound = vec![
            (
                "authorization".to_string(),
                "Bearer borrower_secret".to_string(),
            ),
            (
                "x-cursor-checksum".to_string(),
                "borrower_checksum".to_string(),
            ),
            (
                "x-client-key".to_string(),
                "borrower_client_key".to_string(),
            ),
            ("x-session-id".to_string(), "borrower_session".to_string()),
            (
                "content-type".to_string(),
                "application/connect+proto".to_string(),
            ),
        ];
        let req = build_normalized_outbound_request(
            &client,
            "https://agent.global.api5.cursor.sh/agent.v1.AgentService/Run",
            &inbound,
            Some(&cred),
        )
        .build()
        .unwrap();

        let h = req.headers();
        assert_eq!(
            h.get("authorization").unwrap().to_str().unwrap(),
            format!("Bearer {jwt}")
        );
        assert_eq!(
            h.get("x-client-key").unwrap().to_str().unwrap(),
            cred.identity.client_key()
        );
        assert_eq!(
            h.get("x-session-id").unwrap().to_str().unwrap(),
            cred.identity.session_id()
        );
        assert!(
            h.get("x-cursor-checksum")
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with(&cred.identity.machine_id),
            "checksum 必须绑定出借方账号的静态 machine_id，而不是借用方的"
        );
    }

    #[test]
    fn strips_nexus_keys_placeholder_jwts_and_normalizes_environment_headers() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let nexus_jwt =
            crate::sub_keys::mint_cursor_jwt_token("nx_master", "admin", None, "master-secret-key")
                .unwrap();

        for secret_hdr in [
            "Bearer nx-subkey-secret-123".to_string(),
            "Bearer nxk-master-secret-456".to_string(),
            "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJyZWxheUBuZXh1cy5sb2NhbCJ9.nexus_local_relay_placeholder".to_string(),
            format!("Bearer {nexus_jwt}"),
        ] {
            let req = build_normalized_outbound_request(
                &client,
                "https://api2.cursor.sh/aiserver.v1.AiService/AvailableModels",
                &[
                    ("authorization".to_string(), secret_hdr.clone()),
                    ("x-api-key".to_string(), "nx-subkey-secret-123".to_string()),
                ],
                None,
            )
            .build()
            .unwrap();

            assert!(
                req.headers().get("x-api-key").is_none(),
                "x-api-key 绝不能泄露到官方上游"
            );
            if let Some(out_auth) = req.headers().get("authorization").and_then(|v| v.to_str().ok())
            {
                assert_ne!(
                    out_auth, secret_hdr,
                    "Nexus 子密钥或本机占位假 JWT 绝不能透传给 *.cursor.sh: {secret_hdr}"
                );
            }
        }

        let pool_jwt =
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhdXRoa2l0fHVzZXJfUE9PTDIiLCJleHAiOjk5OTk5OTk5OTl9.sig";
        let cred = Credential {
            label: "pool2@example.com".into(),
            access_token: pool_jwt.into(),
            identity: DeviceIdentity::derived(pool_jwt),
        };
        let req = build_normalized_outbound_request(
            &client,
            "https://agent.global.api5.cursor.sh/agent.v1.AgentService/Run",
            &[
                ("x-cursor-client-os".into(), "win32".into()),
                ("x-cursor-client-arch".into(), "x64".into()),
                ("x-cursor-timezone".into(), "America/New_York".into()),
                ("user-agent".into(), "BorrowerCustomUA/1.0".into()),
                ("x-amzn-trace-id".into(), "Root=borrower-trace".into()),
                ("x-request-id".into(), "req-fixed-99".into()),
            ],
            Some(&cred),
        )
        .build()
        .unwrap();
        let h = req.headers();
        assert_eq!(h.get("x-cursor-client-os").unwrap(), "darwin");
        assert_eq!(h.get("x-cursor-client-arch").unwrap(), "arm64");
        assert_eq!(h.get("x-cursor-timezone").unwrap(), "Asia/Shanghai");
        assert_eq!(
            h.get("user-agent").unwrap(),
            crate::headers::CONNECT_USER_AGENT
        );
        assert_eq!(h.get("x-amzn-trace-id").unwrap(), "Root=req-fixed-99");
    }
}
