//! Amazon Quick（AWS Quick / QuickWork）原生双向 WebSocket + AWS EventStream 协议、
//! >55 KB 附件旁路上传管道与本机 Outpost 凭证一键收割。
//!
//! 核心协议（零新增 Cargo 依赖）：
//! 1. **模型与思考路由**（[`resolve_model_route`]）：将 `quick-fast` / `quick-balanced` /
//!    `quick-balanced-think` / `quick-smart` / `quick-smart-think` / `quick-advanced` / `quick-opus55`
//!    映射为 `(agent_mode, thinking_effort)`，并遵守 `fast` 恒 `off`、`advanced` 永不 `off` 约束；
//! 2. **OAuth2 单飞刷新**：到期前 300 秒向 `https://oidc.{region}.amazonaws.com/token` 执行单飞刷新，
//!    严禁对已轮换的 single-use `refresh_token` 自动重试；
//! 3. **>55 KB 旁路附件管道**：正文超过 `INLINE_LIMIT_BYTES`（55,000 B）时自动经
//!    `upload-attachment` → 轮询 `attachment-dlp-status`（≤45s）→ `qbs-event`（`files/upload/{thread_id}`）
//!    转为 `serverPath` 附挂到 `user_message`；
//! 4. **原生 RFC 6455 Binary WebSocket + AWS EventStream**：严格遵守账号级代理隔离
//!    （`crate::outbound::resolve_proxy_for_scope`，支持直连 / HTTP CONNECT / SOCKS5 + `tokio-rustls`），
//!    上行仅发 Binary 掩码帧（`session_connect` → `session_create` → `user_message`），
//!    下行解码 AWS EventStream 帧（含 CRC32-IEEE 校验与跨帧半包缓冲）、重组 `_chunked_frame` 分片，
//!    并实时回写 WS `Pong` 保持长思考连接活跃；
//! 5. **本机 Outpost 凭证一键收割**（[`probe_local_amazon_quick`] / [`import_local_amazon_quick`]）：
//!    拉起官方 `quickwork-agent --outpost-only` 一次性实例，通过 stdin 注入 64 位 hex `instanceToken`，
//!    轮询 `/health` 后读取 `/auth/sncs-session` 与 `/local/outpost-id`，清理子进程并写入号池。

use super::common::{
    async_lock_for, hex_lower, jwt_claim_identity, now_unix_secs, provider_matches_local_identity,
    sha256_hex, short_identity_suffix, strip_bearer, upsert_local_pool_provider_with_identity,
};
use crate::error::{is_context_overflow, UpstreamError, UpstreamKind};
use crate::normalized::{
    estimate_tokens, ChatRequest, Completion, Delta, FinishReason, InputBasis, Role, Usage,
};
use crate::outbound;
use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{ApiFormat, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use base64::Engine as _;
use rand::Rng as _;
use rustls::ClientConfig;
use rustls_pki_types::ServerName;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use uuid::Uuid;

pub const DEFAULT_BASE_URL: &str =
    "https://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev";
pub const WEBSITE: &str = "https://aws.amazon.com/quick/";
pub const APP_VERSION: &str = "1.2.4759";
pub const LOCAL_PROVIDER_NAME: &str = "Amazon Quick 桌面端";
pub const INLINE_LIMIT_BYTES: usize = 55_000;

pub const SEED_MODELS: &[&str] = &[
    "quick-balanced",
    "quick-balanced-think",
    "quick-smart",
    "quick-smart-think",
    "quick-fast",
    "quick-advanced",
    "quick-opus55",
];

const QUICK_ORIGIN: &str = "https://quick.aws.com";
const SURFACE_TYPE: &str = "QUICK_WORK_DESKTOP";
const AGENT_SERVICE_TYPE: &str = "UNIFIED_QUICK";
const TOKEN_REFRESH_MARGIN_SECS: i64 = 300;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_STEP_TIMEOUT: Duration = Duration::from_secs(20);
const TURN_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const TURN_OVERALL_TIMEOUT: Duration = Duration::from_secs(300);
const CLIENT_WS_PING_INTERVAL: Duration = Duration::from_secs(25);
const DLP_POLL_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MIN_EVENTSTREAM_FRAME_LEN: usize = 16;
const MAX_EVENTSTREAM_FRAME_LEN: usize = 16 * 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

fn quick_user_agent() -> String {
    format!("AmazonQuick/{APP_VERSION} Electron/35.0.0 Chrome/134.0.0.0 Safari/537.36")
}

fn default_idc_region() -> String {
    "us-east-1".to_string()
}

/// Amazon Quick 账号凭据（支持完整 JSON 与裸 Bearer/JWT Token）。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmazonQuickCredentials {
    #[serde(alias = "accessToken", alias = "id_token", alias = "idToken")]
    pub access_token: String,
    #[serde(
        default,
        alias = "refreshToken",
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh_token: Option<String>,
    #[serde(default, alias = "clientId", skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(
        default,
        alias = "clientSecret",
        skip_serializing_if = "Option::is_none"
    )]
    pub client_secret: Option<String>,
    #[serde(default = "default_idc_region", alias = "idcRegion", alias = "region")]
    pub idc_region: String,
    #[serde(
        default,
        alias = "wsHost",
        alias = "tenant_url",
        alias = "tenantUrl",
        skip_serializing_if = "Option::is_none"
    )]
    pub ws_host: Option<String>,
    #[serde(default, alias = "actorArn", skip_serializing_if = "Option::is_none")]
    pub actor_arn: Option<String>,
    #[serde(default, alias = "outpostId", skip_serializing_if = "Option::is_none")]
    pub outpost_id: Option<String>,
    #[serde(
        default,
        alias = "expiresAt",
        alias = "usable_until",
        alias = "usableUntil",
        skip_serializing_if = "Option::is_none"
    )]
    pub expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

impl fmt::Debug for AmazonQuickCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AmazonQuickCredentials")
            .field("access_token", &"[REDACTED]")
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("idc_region", &self.idc_region)
            .field("ws_host", &self.ws_host)
            .field("outpost_id", &self.outpost_id)
            .field("expires_at", &self.expires_at)
            .field("email", &self.email)
            .finish()
    }
}

impl AmazonQuickCredentials {
    /// 解析 JSON 凭证或裸 Bearer/JWT 令牌；自动规整 `ws_host` 与确定性 UUIDv4 `outpost_id`。
    pub fn parse(raw: &str, fallback_base_url: Option<&str>) -> std::result::Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Amazon Quick 凭证为空".into());
        }

        if trimmed.starts_with('{') {
            let v: Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("Amazon Quick JSON 凭证解析失败：{e}"))?;
            let root = v
                .get("sncsSession")
                .or_else(|| v.get("session"))
                .filter(|n| n.is_object())
                .unwrap_or(&v);

            let pick_str = |keys: &[&str]| -> Option<String> {
                for k in keys {
                    if let Some(s) = root
                        .get(*k)
                        .or_else(|| v.get(*k))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return Some(s.to_string());
                    }
                }
                None
            };

            let access_token = pick_str(&[
                "access_token",
                "accessToken",
                "id_token",
                "idToken",
                "token",
            ])
            .map(|s| strip_bearer(&s))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Amazon Quick JSON 凭证缺少 access_token".to_string())?;

            let refresh_token = pick_str(&["refresh_token", "refreshToken"]);
            let client_id = pick_str(&["client_id", "clientId"]);
            let client_secret = pick_str(&["client_secret", "clientSecret"]);
            let idc_region =
                pick_str(&["idc_region", "idcRegion", "region"]).unwrap_or_else(default_idc_region);
            let raw_host = pick_str(&[
                "ws_host",
                "wsHost",
                "tenant_url",
                "tenantUrl",
                "endpoint",
                "base_url",
                "baseUrl",
            ]);
            let ws_host = raw_host
                .as_deref()
                .and_then(extract_host_port)
                .or_else(|| fallback_base_url.and_then(extract_host_port))
                .or_else(|| extract_host_port(DEFAULT_BASE_URL));
            let actor_arn = pick_str(&["actor_arn", "actorArn"]);
            let outpost_id = pick_str(&["outpost_id", "outpostId"]);
            let email = pick_str(&["email", "userEmail", "user_email"]);
            let expires_at = crate::bundle_guard::extract_jwt_exp_unix(&access_token)
                .or_else(|| extract_expires_at(root))
                .or_else(|| extract_expires_at(&v));

            return Ok(Self {
                access_token,
                refresh_token,
                client_id,
                client_secret,
                idc_region,
                ws_host,
                actor_arn,
                outpost_id,
                expires_at,
                email,
            });
        }

        let token = strip_bearer(trimmed);
        if token.is_empty() {
            return Err("Amazon Quick 令牌为空".into());
        }
        let ws_host = fallback_base_url
            .and_then(extract_host_port)
            .or_else(|| extract_host_port(DEFAULT_BASE_URL));
        let outpost_id = None;
        let expires_at = crate::bundle_guard::extract_jwt_exp_unix(&token);
        Ok(Self {
            access_token: token,
            refresh_token: None,
            client_id: None,
            client_secret: None,
            idc_region: default_idc_region(),
            ws_host,
            actor_arn: None,
            outpost_id,
            expires_at,
            email: None,
        })
    }

    pub fn can_refresh(&self) -> bool {
        self.refresh_token
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && self
                .client_id
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            && self
                .client_secret
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn effective_ws_host(&self, fallback_base_url: Option<&str>) -> String {
        self.ws_host
            .as_deref()
            .and_then(extract_host_port)
            .or_else(|| fallback_base_url.and_then(extract_host_port))
            .or_else(|| extract_host_port(DEFAULT_BASE_URL))
            .unwrap_or_else(|| {
                "cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev".to_string()
            })
    }

    pub fn effective_outpost_id(&self) -> String {
        self.outpost_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| deterministic_uuid_v4(&self.access_token))
    }
}

fn extract_host_port(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .or_else(|| s.strip_prefix("wss://"))
        .or_else(|| s.strip_prefix("ws://"))
        .unwrap_or(s);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    if authority.is_empty() {
        None
    } else {
        Some(authority.to_string())
    }
}

fn extract_expires_at(v: &Value) -> Option<i64> {
    for key in ["expires_at", "expiresAt", "usable_until", "usableUntil"] {
        let Some(node) = v.get(key) else {
            continue;
        };
        if let Some(n) = node.as_i64() {
            if n > 10_000_000_000 {
                return Some(n / 1000);
            }
            if n > 0 {
                return Some(n);
            }
        } else if let Some(s) = node.as_str() {
            let t = s.trim();
            if let Ok(n) = t.parse::<i64>() {
                if n > 10_000_000_000 {
                    return Some(n / 1000);
                }
                if n > 0 {
                    return Some(n);
                }
            }
            if let Ok(dt) =
                time::OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339)
            {
                return Some(dt.unix_timestamp());
            }
        }
    }
    None
}

/// 基于凭证 SHA-256 派生确定性 RFC 4122 UUIDv4（版本位 `4`，变体 `10xx`）。
pub fn deterministic_uuid_v4(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Uuid::from_bytes(b).to_string()
}

// ---------- 模型与思考强度路由 ----------

/// 严格匹配已知 Amazon Quick 模型名，返回 `(agent_mode, default_thinking_effort)`；
/// 仅接受 `quick-*`、`amazon-quick/*`（含 `amazon_quick/*` / `quick/*`）、`fast` / `balanced` /
/// `smart` / `advanced`（以及带前缀的 `auto`），绝不劫持裸 `gpt-5`、`deepseek-chat`、
/// `gemini-2.5-pro`、裸 `claude-*` 或裸 `auto`。
pub fn match_known_model_route(model: &str) -> Option<(&'static str, &'static str)> {
    let mut m = model.trim().to_ascii_lowercase();
    if let Some(rest) = m.strip_prefix("provider/") {
        m = rest.to_string();
    }
    let mut quick_prefixed = false;
    for prefix in ["amazon-quick/", "amazon_quick/", "quick/"] {
        if let Some(rest) = m.strip_prefix(prefix) {
            m = rest.to_string();
            quick_prefixed = true;
            break;
        }
    }
    if let Some(stripped) = m.strip_suffix("[1m]") {
        m = stripped.trim_end().to_string();
    }
    if m.is_empty() {
        return None;
    }

    match m.as_str() {
        "quick-fast" | "fast" => return Some(("fast", "off")),
        "quick-balanced-think" | "quick-balanced-thinking" | "balanced-think" => {
            return Some(("balanced", "medium"))
        }
        "quick-balanced" | "balanced" | "quick-auto" => return Some(("balanced", "off")),
        "quick-smart-think" | "quick-smart-thinking" | "smart-think" => {
            return Some(("smart", "high"))
        }
        "quick-smart" | "smart" | "quick-opus55" => return Some(("smart", "off")),
        "quick-advanced" | "advanced" => return Some(("advanced", "high")),
        _ => {}
    }

    if quick_prefixed || m.starts_with("quick-") {
        if m == "auto" {
            return Some(("balanced", "off"));
        }
        if m.contains("fast") || m.contains("haiku") {
            return Some(("fast", "off"));
        }
        if m.contains("balanced") && m.contains("think") {
            return Some(("balanced", "medium"));
        }
        if m.contains("balanced") || m.contains("sonnet") {
            return Some(("balanced", "off"));
        }
        if m.contains("smart") && m.contains("think") {
            return Some(("smart", "high"));
        }
        if m.contains("smart") || m.contains("opus") {
            return Some(("smart", "off"));
        }
        if m.contains("advanced") {
            return Some(("advanced", "high"));
        }
        if quick_prefixed {
            return Some(("balanced", "off"));
        }
    }

    None
}

/// 将客户端请求的模型名与可选 `reasoning_effort` 映射为 Amazon Quick 的 `(agent_mode, thinking_effort)`。
///
/// 不变量：
/// - `fast` 永远强制 `thinking_effort = "off"`；
/// - `advanced` 永不允许关闭思考（收到 `"off"` 时保持 `"high"`）。
pub fn resolve_model_route(
    model: &str,
    reasoning_effort: Option<&str>,
) -> (&'static str, &'static str) {
    let (agent_mode, default_effort) =
        match_known_model_route(model).unwrap_or(("balanced", "off"));

    let override_eff =
        reasoning_effort.and_then(|raw| match raw.trim().to_ascii_lowercase().as_str() {
            "low" | "minimal" => Some("low"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "max" | "xhigh" => Some("max"),
            "off" | "none" | "disabled" => Some("off"),
            _ => None,
        });

    let final_effort = if agent_mode == "fast" {
        "off"
    } else if agent_mode == "advanced" {
        match override_eff {
            Some("off") | None => default_effort,
            Some(eff) => eff,
        }
    } else {
        override_eff.unwrap_or(default_effort)
    };

    (agent_mode, final_effort)
}

// ---------- AWS EventStream 二进制编解码器 ----------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventStreamMessage {
    pub headers: HashMap<String, String>,
    pub payload: Vec<u8>,
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

/// 编码一条标准 AWS EventStream 二进制帧（字符串头 + 负载 + 双 CRC32-IEEE），用于协议发送与回环测试。
pub fn encode_eventstream_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut hdr_bytes = Vec::new();
    for &(name, val) in headers {
        let nb = name.as_bytes();
        let vb = val.as_bytes();
        hdr_bytes.push(nb.len().min(255) as u8);
        hdr_bytes.extend_from_slice(&nb[..nb.len().min(255)]);
        hdr_bytes.push(7u8); // String header type
        let vlen = vb.len().min(u16::MAX as usize) as u16;
        hdr_bytes.extend_from_slice(&vlen.to_be_bytes());
        hdr_bytes.extend_from_slice(&vb[..vlen as usize]);
    }

    let headers_len = hdr_bytes.len() as u32;
    let total_len = (12 + hdr_bytes.len() + payload.len() + 4) as u32;

    let mut frame = Vec::with_capacity(total_len as usize);
    frame.extend_from_slice(&total_len.to_be_bytes());
    frame.extend_from_slice(&headers_len.to_be_bytes());
    let prelude_crc = crc32_ieee(&frame[0..8]);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(&hdr_bytes);
    frame.extend_from_slice(payload);
    let msg_crc = crc32_ieee(&frame);
    frame.extend_from_slice(&msg_crc.to_be_bytes());
    frame
}

/// 从跨 WS 读取累积的字节缓冲中解码全部完整 AWS EventStream 帧，残余半帧保留在 `buf` 中。
/// 校验 `prelude_crc` 与 `message_crc`，完整支持头值类型 `0..=9`。
pub fn decode_eventstream_frames(
    buf: &mut Vec<u8>,
) -> std::result::Result<Vec<EventStreamMessage>, String> {
    let mut out = Vec::new();
    loop {
        if buf.len() < 12 {
            break;
        }
        let total_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
        let headers_len = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        let prelude_crc = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);

        if !(MIN_EVENTSTREAM_FRAME_LEN..=MAX_EVENTSTREAM_FRAME_LEN).contains(&total_len) {
            return Err(format!(
                "AWS EventStream total_len 非法：{total_len}（合法范围 {MIN_EVENTSTREAM_FRAME_LEN}..={MAX_EVENTSTREAM_FRAME_LEN}）"
            ));
        }
        if 12usize
            .checked_add(headers_len)
            .and_then(|v| v.checked_add(4))
            .is_none_or(|min_total| min_total > total_len)
        {
            return Err(format!(
                "AWS EventStream headers_len={headers_len} 超出 total_len={total_len}"
            ));
        }
        let expected_prelude = crc32_ieee(&buf[0..8]);
        if expected_prelude != prelude_crc {
            return Err(format!(
                "AWS EventStream prelude CRC32 不匹配（got={prelude_crc:#010x}, want={expected_prelude:#010x}）"
            ));
        }
        if buf.len() < total_len {
            break;
        }

        let msg_crc_offset = total_len - 4;
        let message_crc = u32::from_be_bytes([
            buf[msg_crc_offset],
            buf[msg_crc_offset + 1],
            buf[msg_crc_offset + 2],
            buf[msg_crc_offset + 3],
        ]);
        let expected_msg = crc32_ieee(&buf[0..msg_crc_offset]);
        if expected_msg != message_crc {
            return Err(format!(
                "AWS EventStream message CRC32 不匹配（got={message_crc:#010x}, want={expected_msg:#010x}）"
            ));
        }

        let headers_slice = &buf[12..12 + headers_len];
        let headers = decode_eventstream_headers(headers_slice)?;
        let payload = buf[12 + headers_len..msg_crc_offset].to_vec();
        buf.drain(..total_len);
        out.push(EventStreamMessage { headers, payload });
    }
    Ok(out)
}

fn decode_eventstream_headers(data: &[u8]) -> std::result::Result<HashMap<String, String>, String> {
    let mut headers = HashMap::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let name_len = data[pos] as usize;
        pos += 1;
        if pos + name_len > data.len() {
            return Err("AWS EventStream 头名称截断".into());
        }
        let name = String::from_utf8_lossy(&data[pos..pos + name_len]).into_owned();
        pos += name_len;
        if pos >= data.len() {
            return Err("AWS EventStream 缺少头值类型字节".into());
        }
        let val_type = data[pos];
        pos += 1;
        let val = match val_type {
            0 => "true".to_string(),
            1 => "false".to_string(),
            2 => {
                if pos + 1 > data.len() {
                    return Err("AWS EventStream Byte 头截断".into());
                }
                let v = data[pos] as i8;
                pos += 1;
                v.to_string()
            }
            3 => {
                if pos + 2 > data.len() {
                    return Err("AWS EventStream Short 头截断".into());
                }
                let v = i16::from_be_bytes([data[pos], data[pos + 1]]);
                pos += 2;
                v.to_string()
            }
            4 => {
                if pos + 4 > data.len() {
                    return Err("AWS EventStream Int 头截断".into());
                }
                let v =
                    i32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
                pos += 4;
                v.to_string()
            }
            5 => {
                if pos + 8 > data.len() {
                    return Err("AWS EventStream Long 头截断".into());
                }
                let mut b = [0u8; 8];
                b.copy_from_slice(&data[pos..pos + 8]);
                pos += 8;
                i64::from_be_bytes(b).to_string()
            }
            6 => {
                if pos + 2 > data.len() {
                    return Err("AWS EventStream Bytes 头长度截断".into());
                }
                let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                pos += 2;
                if pos + len > data.len() {
                    return Err("AWS EventStream Bytes 头负载截断".into());
                }
                let encoded =
                    base64::engine::general_purpose::STANDARD.encode(&data[pos..pos + len]);
                pos += len;
                encoded
            }
            7 => {
                if pos + 2 > data.len() {
                    return Err("AWS EventStream String 头长度截断".into());
                }
                let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                pos += 2;
                if pos + len > data.len() {
                    return Err("AWS EventStream String 头负载截断".into());
                }
                let s = String::from_utf8_lossy(&data[pos..pos + len]).into_owned();
                pos += len;
                s
            }
            8 => {
                if pos + 8 > data.len() {
                    return Err("AWS EventStream Timestamp 头截断".into());
                }
                let mut b = [0u8; 8];
                b.copy_from_slice(&data[pos..pos + 8]);
                pos += 8;
                i64::from_be_bytes(b).to_string()
            }
            9 => {
                if pos + 16 > data.len() {
                    return Err("AWS EventStream UUID 头截断".into());
                }
                let mut b = [0u8; 16];
                b.copy_from_slice(&data[pos..pos + 16]);
                pos += 16;
                Uuid::from_bytes(b).to_string()
            }
            other => {
                return Err(format!("AWS EventStream 未知头值类型：{other}"));
            }
        };
        headers.insert(name, val);
    }
    Ok(headers)
}

// ---------- `_chunked_frame` 分片重组器 ----------

#[derive(Default)]
pub struct ChunkedFrameAssembler {
    buckets: HashMap<String, (usize, BTreeMap<usize, String>)>,
}

impl ChunkedFrameAssembler {
    /// 若 `event` 是 `_chunked_frame` 分片，则收入缓存；凑齐全部总片数后返回重组并解析好的业务 JSON。
    /// 若 `event` 不是分片事件，直接返回 `Ok(Some(event))`。
    pub fn push(&mut self, event: Value) -> std::result::Result<Option<Value>, String> {
        let ev_type = event
            .get("type")
            .or_else(|| event.get("event_type"))
            .or_else(|| event.get("eventType"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if ev_type != "_chunked_frame" {
            return Ok(Some(event));
        }

        let chunk_id = event
            .get("chunk_id")
            .or_else(|| event.get("chunkId"))
            .or_else(|| event.get("frame_id"))
            .or_else(|| event.get("frameId"))
            .or_else(|| event.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_string();
        let index = event
            .get("chunk_index")
            .or_else(|| event.get("chunkIndex"))
            .or_else(|| event.get("index"))
            .and_then(Value::as_u64)
            .ok_or_else(|| "_chunked_frame 缺少 chunk_index".to_string())?
            as usize;
        let total = event
            .get("total_chunks")
            .or_else(|| event.get("totalChunks"))
            .or_else(|| event.get("total"))
            .and_then(Value::as_u64)
            .ok_or_else(|| "_chunked_frame 缺少 total_chunks".to_string())?
            as usize;
        if total == 0 || index >= total {
            return Err(format!("_chunked_frame 索引越界：{index}/{total}"));
        }
        let data = event
            .get("data")
            .or_else(|| event.get("chunk"))
            .or_else(|| event.get("payload"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let entry = self
            .buckets
            .entry(chunk_id.clone())
            .or_insert_with(|| (total, BTreeMap::new()));
        entry.0 = total;
        entry.1.insert(index, data);

        if entry.1.len() < total {
            return Ok(None);
        }

        let (_, map) = self.buckets.remove(&chunk_id).expect("chunk bucket exists");
        let mut combined = String::new();
        for idx in 0..total {
            if let Some(part) = map.get(&idx) {
                combined.push_str(part);
            }
        }
        let trimmed = combined.trim();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            let parsed: Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("_chunked_frame 明文 JSON 解析失败：{e}"))?;
            return Ok(Some(parsed));
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(trimmed)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
            .map_err(|e| format!("_chunked_frame Base64 解码失败：{e}"))?;
        let parsed: Value = serde_json::from_slice(&decoded)
            .map_err(|e| format!("_chunked_frame 解码后 JSON 解析失败：{e}"))?;
        Ok(Some(parsed))
    }
}

// ---------- OAuth2 单飞令牌刷新（禁止轮换重放） ----------

#[derive(Clone)]
struct CachedQuickToken {
    source_hash: String,
    persisted_hash: Option<String>,
    access_token: String,
    refresh_token: Option<String>,
    expires_at: i64,
}

impl CachedQuickToken {
    fn matches_hash(&self, hash: &str) -> bool {
        self.source_hash == hash || self.persisted_hash.as_deref() == Some(hash)
    }
}

fn creds_version_hash(creds: &AmazonQuickCredentials) -> String {
    let raw = format!(
        "{}|{}|{}|{}|{}",
        creds.access_token.trim(),
        creds.refresh_token.as_deref().unwrap_or("").trim(),
        creds.client_id.as_deref().unwrap_or("").trim(),
        creds.idc_region.trim(),
        creds.expires_at.unwrap_or(0),
    );
    sha256_hex(raw.as_bytes())
}

fn is_valid_aws_region(region: &str) -> bool {
    let r = region.trim();
    !r.is_empty()
        && r.len() <= 64
        && !r.starts_with('-')
        && !r.ends_with('-')
        && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

static TOKEN_CACHE: OnceLock<Mutex<HashMap<String, CachedQuickToken>>> = OnceLock::new();

fn token_cache() -> &'static Mutex<HashMap<String, CachedQuickToken>> {
    TOKEN_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 驱逐指定账号在内存中的 OIDC 访问令牌缓存（401/403 后触发强制刷新前调用）。
pub fn evict_cached_token(scope_key: &str) {
    let key = scope_key.trim();
    if key.is_empty() {
        return;
    }
    let mut guard = token_cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.remove(key);
}

/// 解析可用访问令牌；到期前 300 秒单飞刷新（经账号级代理客户端），不自动重试避免烧毁轮换刷新令牌；
/// 轮换成功后在释放单飞锁前原子写回 SQLite，防止重启丢失单次 `refreshToken`。
pub async fn resolve_token(
    http: &reqwest::Client,
    scope_key: &str,
    creds: &AmazonQuickCredentials,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
) -> std::result::Result<String, UpstreamError> {
    let (tok, _) = resolve_token_inner(
        http,
        scope_key,
        creds,
        provider_id,
        secrets,
        TOKEN_REFRESH_MARGIN_SECS,
        false,
        None,
    )
    .await?;
    Ok(tok)
}

#[allow(clippy::too_many_arguments)]
async fn resolve_token_inner(
    http: &reqwest::Client,
    scope_key: &str,
    creds: &AmazonQuickCredentials,
    provider_id: Option<&str>,
    secrets: Option<&dyn SecretStore>,
    margin_secs: i64,
    force_refresh: bool,
    failed_access_token: Option<&str>,
) -> std::result::Result<(String, bool), UpstreamError> {
    let cache_key = if !scope_key.trim().is_empty() {
        scope_key.trim().to_string()
    } else if let Some(pid) = provider_id.map(str::trim).filter(|s| !s.is_empty()) {
        format!("amazon-quick:{pid}")
    } else {
        deterministic_uuid_v4(&creds.access_token)
    };
    let source_hash = creds_version_hash(creds);
    let now = now_unix_secs();

    // 1. 先查进程内缓存（可能已由前一次刷新轮换），严格比对凭证版本哈希防止覆写后命中陈旧缓存
    if !force_refresh {
        let guard = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.get(&cache_key) {
            if cached.matches_hash(&source_hash)
                && !cached.access_token.is_empty()
                && now.saturating_add(margin_secs) < cached.expires_at
            {
                return Ok((cached.access_token.clone(), false));
            }
        }
    }

    let can_refresh = creds.can_refresh();
    let needs_refresh = force_refresh
        || creds.access_token.trim().is_empty()
        || creds
            .expires_at
            .is_some_and(|exp| now.saturating_add(margin_secs) >= exp);

    if !needs_refresh {
        return Ok((creds.access_token.clone(), false));
    }
    let has_store_lookup = provider_id.is_some_and(|s| !s.trim().is_empty()) && secrets.is_some();
    if !can_refresh && !has_store_lookup {
        return Ok((creds.access_token.clone(), false));
    }

    // 2. 单飞互斥锁，防止并发请求同时消耗同一个单次轮换 refresh_token
    let lock = async_lock_for("amazon_quick", &cache_key);
    let _guard = lock.lock().await;

    let now_after_lock = now_unix_secs();
    let cached_rt = {
        let guard = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.get(&cache_key) {
            if cached.matches_hash(&source_hash) {
                let fresh_for_caller = !cached.access_token.is_empty()
                    && now_after_lock.saturating_add(margin_secs) < cached.expires_at
                    && (!force_refresh
                        || failed_access_token
                            .is_some_and(|failed| cached.access_token.as_str() != failed));
                if fresh_for_caller {
                    return Ok((cached.access_token.clone(), false));
                }
                cached.refresh_token.clone()
            } else {
                None
            }
        } else {
            None
        }
    };

    // 关键：拿锁后重读 SQLite 最新密文，若已有其他协程/本机同步轮换过令牌则直接复用，绝不重放已轮换的单次 RT！
    let mut active_creds = creds.clone();
    if let (Some(pid), Some(sec)) = (
        provider_id.map(str::trim).filter(|s| !s.is_empty()),
        secrets,
    ) {
        if let Ok(Some(latest_sec)) = sec.get(&aetherhub_store::keys::key_provider_secret(pid)) {
            if let Ok(latest) =
                AmazonQuickCredentials::parse(latest_sec.expose(), creds.ws_host.as_deref())
            {
                let latest_hash = creds_version_hash(&latest);
                let latest_not_empty = !latest.access_token.trim().is_empty();
                let latest_fresh = latest_not_empty
                    && latest
                        .expires_at
                        .is_some_and(|exp| now_after_lock.saturating_add(margin_secs) < exp);
                let latest_replaces_failed = force_refresh
                    && latest_not_empty
                    && failed_access_token
                        .is_some_and(|failed| latest.access_token.as_str() != failed)
                    && latest
                        .expires_at
                        .is_none_or(|exp| now_after_lock.saturating_add(margin_secs) < exp);
                if (!force_refresh && latest_fresh) || latest_replaces_failed {
                    if let Some(exp) = latest.expires_at {
                        let mut guard = token_cache().lock().unwrap_or_else(|e| e.into_inner());
                        guard.insert(
                            cache_key.clone(),
                            CachedQuickToken {
                                source_hash: source_hash.clone(),
                                persisted_hash: Some(latest_hash),
                                access_token: latest.access_token.clone(),
                                refresh_token: latest.refresh_token.clone(),
                                expires_at: exp,
                            },
                        );
                    }
                    return Ok((latest.access_token, false));
                }
                active_creds = latest;
            }
        }
    }

    let active_refresh_token = if active_creds.refresh_token != creds.refresh_token {
        active_creds.refresh_token.clone().or(cached_rt)
    } else {
        cached_rt.or_else(|| active_creds.refresh_token.clone())
    };

    let Some(refresh_token) = active_refresh_token.filter(|s| !s.trim().is_empty()) else {
        if force_refresh
            && failed_access_token
                .is_some_and(|failed| active_creds.access_token.as_str() == failed)
        {
            evict_cached_token(&cache_key);
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                "Amazon Quick 令牌已失效且缺少 refresh_token，无法自动刷新",
            ));
        }
        return Ok((active_creds.access_token.clone(), false));
    };
    let client_id = active_creds.client_id.as_deref().unwrap_or("");
    let client_secret = active_creds.client_secret.as_deref().unwrap_or("");
    if client_id.trim().is_empty() || client_secret.trim().is_empty() {
        if force_refresh
            && failed_access_token
                .is_some_and(|failed| active_creds.access_token.as_str() == failed)
        {
            evict_cached_token(&cache_key);
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                "Amazon Quick 令牌已失效且缺少 OIDC client_id/client_secret，无法自动刷新",
            ));
        }
        return Ok((active_creds.access_token.clone(), false));
    }
    let region = if active_creds.idc_region.trim().is_empty() {
        "us-east-1"
    } else {
        active_creds.idc_region.trim()
    };
    if !is_valid_aws_region(region) {
        return Err(UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("Amazon Quick idc_region 格式无效：{region}"),
        ));
    }

    let oidc_url = format!("https://oidc.{region}.amazonaws.com/token");
    let body = json!({
        "clientId": client_id,
        "clientSecret": client_secret,
        "grantType": "refresh_token",
        "refreshToken": refresh_token,
    });

    // 严禁对此调用做任何自动重试（AWS SSO OIDC refreshToken 单次轮换即失效）
    let resp = http
        .post(&oidc_url)
        .header("content-type", "application/json")
        .timeout(CONNECT_TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("Amazon Quick OIDC 刷新令牌网络错误：{e}"),
            )
        })?;

    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let kind = if matches!(status, 400 | 401 | 403) {
            evict_cached_token(&cache_key);
            UpstreamKind::Auth
        } else {
            UpstreamKind::Upstream
        };
        return Err(UpstreamError::new(
            kind,
            if kind == UpstreamKind::Auth { 401 } else { status },
            format!(
                "Amazon Quick OIDC 刷新令牌被拒（HTTP {status}）：{} — 请重新同步本机 Amazon Quick 登录态",
                snippet(&text)
            ),
        ));
    }

    let v: Value = serde_json::from_str(&text).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("Amazon Quick OIDC 刷新响应 JSON 解析失败：{e}"),
        )
    })?;
    let new_access = v
        .get("accessToken")
        .or_else(|| v.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            evict_cached_token(&cache_key);
            UpstreamError::new(
                UpstreamKind::Auth,
                401,
                "Amazon Quick OIDC 刷新响应缺少 accessToken",
            )
        })?
        .to_string();
    let new_refresh = v
        .get("refreshToken")
        .or_else(|| v.get("refresh_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(Some(refresh_token));
    let expires_in = v
        .get("expiresIn")
        .or_else(|| v.get("expires_in"))
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let new_expires_at = crate::bundle_guard::extract_jwt_exp_unix(&new_access)
        .unwrap_or_else(|| now_unix_secs().saturating_add(expires_in.max(60)));

    let mut updated_creds = active_creds;
    updated_creds.access_token = new_access.clone();
    updated_creds.refresh_token = new_refresh.clone();
    updated_creds.expires_at = Some(new_expires_at);
    let persisted_hash = creds_version_hash(&updated_creds);

    // 关键：在释放单飞互斥锁前，立即将轮换后的 accessToken + refreshToken + expiresAt 写回 SQLite！
    if let (Some(pid), Some(sec)) = (
        provider_id.map(str::trim).filter(|s| !s.is_empty()),
        secrets,
    ) {
        if let Ok(json_str) = serde_json::to_string(&updated_creds) {
            if let Err(err) = super::persist_provider_secret(sec, pid, &json_str) {
                tracing::warn!(
                    provider_id = pid,
                    %err,
                    "Amazon Quick 轮换 OIDC 令牌写回 SQLite 失败"
                );
            }
        }
    }

    {
        let mut guard = token_cache().lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            cache_key,
            CachedQuickToken {
                source_hash,
                persisted_hash: Some(persisted_hash),
                access_token: new_access.clone(),
                refresh_token: new_refresh,
                expires_at: new_expires_at,
            },
        );
    }

    Ok((new_access, true))
}

/// 统一保活入口：在令牌距过期不足 `margin_secs` 且具备 OIDC `refresh_token`/`client_id`/`client_secret`
/// 时执行单飞刷新并原子写回 SQLite，返回是否实际触发了刷新。
pub async fn keepalive_refresh_if_due(
    provider_id: &str,
    raw_key: &str,
    base_url: &str,
    secrets: &dyn SecretStore,
    margin_secs: i64,
) -> Result<bool> {
    let creds = AmazonQuickCredentials::parse(raw_key, Some(base_url))
        .map_err(|msg| AppError::invalid(format!("Amazon Quick 凭证解析失败：{msg}")))?;
    if !creds.can_refresh() {
        return Ok(false);
    }
    let scope = format!("amazon-quick:{provider_id}");
    let http = outbound::http_client_for_account(&scope);
    let (_, refreshed) = resolve_token_inner(
        &http,
        &scope,
        &creds,
        Some(provider_id),
        Some(secrets),
        margin_secs,
        false,
        None,
    )
    .await
    .map_err(|e| AppError::upstream(e.message))?;
    Ok(refreshed)
}

/// 提取 Amazon Quick 稳定账号身份（`account_id` / `email` / `user_id` / `actor_arn` / JWT / `region+profile` 哈希）。
pub fn extract_account_identity(secret_payload: &str) -> Option<String> {
    let trimmed = secret_payload.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            for key in [
                "account_id",
                "accountId",
                "email",
                "user_id",
                "userId",
                "actor_arn",
                "actorArn",
            ] {
                if let Some(s) = v
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(s.to_string());
                }
            }
            if let Some(profile) = v
                .get("profile")
                .or_else(|| v.get("profileName"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let region = v
                    .get("idc_region")
                    .or_else(|| v.get("idcRegion"))
                    .or_else(|| v.get("region"))
                    .and_then(Value::as_str)
                    .unwrap_or("us-east-1")
                    .trim();
                let hash = sha256_hex(format!("{region}:{profile}").as_bytes());
                return Some(format!("profile:{}", &hash[..12]));
            }
        }
    }
    if let Ok(creds) = AmazonQuickCredentials::parse(trimmed, None) {
        if let Some(em) = creds
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(em.to_string());
        }
        if let Some(arn) = creds
            .actor_arn
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(arn.to_string());
        }
        if let Some(claim) = jwt_claim_identity(&creds.access_token) {
            return Some(claim);
        }
    }
    jwt_claim_identity(trimmed)
}

fn amazon_quick_creds_identity(creds: &AmazonQuickCredentials) -> Option<String> {
    creds
        .email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            creds
                .actor_arn
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| jwt_claim_identity(&creds.access_token))
}

fn can_resync_local_amazon_quick(
    provider: &KeyProvider,
    current: &AmazonQuickCredentials,
    local: &AmazonQuickCredentials,
) -> bool {
    let cur_id = amazon_quick_creds_identity(current);
    let loc_id = amazon_quick_creds_identity(local);
    match (cur_id, loc_id) {
        (Some(cur), Some(loc)) => cur.eq_ignore_ascii_case(&loc),
        _ => provider.name.starts_with(LOCAL_PROVIDER_NAME),
    }
}

async fn try_resync_local_amazon_quick(
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    current: &AmazonQuickCredentials,
) -> bool {
    // 只有本地桌面端前缀账号或显式携带身份标识的账号才尝试拉起本地 Outpost，避免对无关多账号做无意义的进程探测。
    if !provider.name.starts_with(LOCAL_PROVIDER_NAME)
        && amazon_quick_creds_identity(current).is_none()
    {
        return false;
    }
    let Ok(local) = harvest_local_outpost_credentials().await else {
        return false;
    };
    if !can_resync_local_amazon_quick(provider, current, &local) {
        return false;
    }
    if local.access_token == current.access_token && local.refresh_token == current.refresh_token {
        return false;
    }
    let Ok(json_str) = serde_json::to_string(&local) else {
        return false;
    };
    if secrets
        .get(&aetherhub_store::keys::key_provider_secret(&provider.id))
        .ok()
        .flatten()
        .is_some()
        && !provider_matches_local_identity(secrets, provider, &json_str, extract_account_identity)
    {
        return false;
    }
    if super::persist_provider_secret(secrets, &provider.id, &json_str).is_err() {
        return false;
    }
    evict_cached_token(&format!("amazon-quick:{}", provider.id));
    true
}

/// 统一保活入口（含本机 Outpost 安全热同步回退）：
/// - 具备完整 OIDC 凭证时按 `margin_secs` 单飞轮换；
/// - OIDC 刷新失败或缺失 RT 且令牌临期/过期时，若 `auto_resync_local` 开启且匹配本地默认号或同 email，
///   则从本机 Outpost 收割新登录态并落库。
pub async fn keepalive_amazon_quick(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    margin_secs: i64,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    let raw_key = match secrets.get(&aetherhub_store::keys::key_provider_secret(&provider.id)) {
        Ok(Some(s)) => s.expose().to_string(),
        _ => return super::PoolKeepaliveOutcome::Skipped("Amazon Quick 凭证为空".into()),
    };
    let creds = match AmazonQuickCredentials::parse(&raw_key, Some(&provider.base_url)) {
        Ok(c) => c,
        Err(msg) => {
            return super::PoolKeepaliveOutcome::Skipped(format!(
                "Amazon Quick 凭证解析失败：{msg}"
            ))
        }
    };

    if creds.can_refresh() {
        match keepalive_refresh_if_due(
            &provider.id,
            &raw_key,
            &provider.base_url,
            secrets,
            margin_secs,
        )
        .await
        {
            Ok(true) => return super::PoolKeepaliveOutcome::Refreshed,
            Ok(false) => return super::PoolKeepaliveOutcome::NotDue,
            Err(err) => {
                if auto_resync_local
                    && try_resync_local_amazon_quick(secrets, provider, &creds).await
                {
                    return super::PoolKeepaliveOutcome::ResyncedLocal;
                }
                return super::PoolKeepaliveOutcome::Skipped(format!("OIDC 续期失败：{err}"));
            }
        }
    }

    let now = now_unix_secs();
    let due = creds.access_token.trim().is_empty()
        || creds
            .expires_at
            .is_some_and(|exp| now.saturating_add(margin_secs) >= exp);
    if !due {
        return super::PoolKeepaliveOutcome::NotDue;
    }

    if auto_resync_local && try_resync_local_amazon_quick(secrets, provider, &creds).await {
        return super::PoolKeepaliveOutcome::ResyncedLocal;
    }

    super::PoolKeepaliveOutcome::Skipped(format!(
        "Amazon Quick「{}」令牌已临期/过期且缺少完整 OIDC 刷新凭证",
        provider.name
    ))
}

// ---------- >55 KB 附件旁路上传管道 ----------

#[derive(Debug, Clone)]
pub struct UploadedAttachment {
    pub attachment_id: String,
    pub server_path: String,
    pub file_name: String,
    pub size_bytes: usize,
}

/// 超过 `INLINE_LIMIT_BYTES` 的长上下文走 3 步旁路上传管道：
/// 1. `POST /integration/quick-work/upload-attachment`
/// 2. 轮询 `GET /integration/quick-work/attachment-dlp-status`（≤45s）
/// 3. `POST /integration/quick-work/qbs-event`（`invokeAgent` / `files/upload/{thread_id}`）→ `serverPath`
pub async fn upload_context_attachment(
    http: &reqwest::Client,
    ws_host: &str,
    token: &str,
    thread_id: &str,
    content: &[u8],
    use_tls: bool,
) -> std::result::Result<UploadedAttachment, UpstreamError> {
    let scheme = if use_tls { "https" } else { "http" };
    let trace_id = Uuid::new_v4().to_string();
    let upload_url = format!(
        "{scheme}://{ws_host}/integration/quick-work/upload-attachment?name=context.txt&contentType=text%2Fplain&contentLength={}",
        content.len()
    );

    // Step 1: 上传二进制附件
    let up_resp = http
        .post(&upload_url)
        .header("content-type", "application/octet-stream")
        .header("authorization", format!("Bearer {token}"))
        .header("origin", QUICK_ORIGIN)
        .header("user-agent", quick_user_agent())
        .header("x-amzn-qs-internal-trace-id", &trace_id)
        .timeout(Duration::from_secs(30))
        .body(content.to_vec())
        .send()
        .await
        .map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("Amazon Quick 上传长上下文附件失败：{e}"),
            )
        })?;

    let up_status = up_resp.status().as_u16();
    let up_text = up_resp.text().await.unwrap_or_default();
    if !(200..300).contains(&up_status) {
        return Err(classify_http_status(up_status, &up_text, "上传附件"));
    }
    let up_json: Value = serde_json::from_str(&up_text).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("Amazon Quick upload-attachment 响应解析失败：{e}"),
        )
    })?;
    let attachment_id = extract_str_by_pointers(
        &up_json,
        &[
            "/attachmentId",
            "/attachment_id",
            "/id",
            "/data/attachmentId",
            "/data/id",
        ],
    )
    .ok_or_else(|| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "Amazon Quick upload-attachment 缺少 attachmentId：{}",
                snippet(&up_text)
            ),
        )
    })?;

    // Step 2: 轮询 DLP 审查状态（最长 45s）
    let dlp_deadline = Instant::now() + DLP_POLL_TIMEOUT;
    let dlp_url = format!(
        "{scheme}://{ws_host}/integration/quick-work/attachment-dlp-status?attachmentId={}",
        url_encode_component(&attachment_id)
    );
    loop {
        let dlp_resp = http
            .get(&dlp_url)
            .header("authorization", format!("Bearer {token}"))
            .header("origin", QUICK_ORIGIN)
            .header("user-agent", quick_user_agent())
            .header("x-amzn-qs-internal-trace-id", &trace_id)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("Amazon Quick 轮询附件 DLP 状态失败：{e}"),
                )
            })?;
        let dlp_status = dlp_resp.status().as_u16();
        let dlp_text = dlp_resp.text().await.unwrap_or_default();
        if !(200..300).contains(&dlp_status) {
            return Err(classify_http_status(
                dlp_status,
                &dlp_text,
                "查询附件 DLP 状态",
            ));
        }
        let dlp_json: Value = serde_json::from_str(&dlp_text).unwrap_or(Value::Null);
        let policy_action = extract_str_by_pointers(
            &dlp_json,
            &["/policyAction", "/policy_action", "/data/policyAction"],
        )
        .unwrap_or_default()
        .to_ascii_uppercase();
        let job_status = extract_str_by_pointers(
            &dlp_json,
            &[
                "/dlpJobStatus",
                "/dlp_job_status",
                "/status",
                "/data/dlpJobStatus",
            ],
        )
        .unwrap_or_default()
        .to_ascii_uppercase();

        if matches!(
            policy_action.as_str(),
            "BLOCK" | "DENY" | "REJECT" | "BLOCKED" | "DENIED"
        ) || matches!(
            job_status.as_str(),
            "FAILED" | "ERROR" | "BLOCKED" | "DENIED" | "REJECTED"
        ) {
            return Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                format!(
                    "Amazon Quick 附件安全扫描（DLP）拒绝放行：policyAction={policy_action}, status={job_status}"
                ),
            ));
        }
        if policy_action == "ALLOW"
            || matches!(
                job_status.as_str(),
                "COMPLETED" | "COMPLETE" | "SUCCESS" | "SKIPPED" | "NOT_APPLICABLE" | "DISABLED"
            )
        {
            break;
        }
        if Instant::now() >= dlp_deadline {
            return Err(UpstreamError::new(
                UpstreamKind::Timeout,
                504,
                "Amazon Quick 附件 DLP 扫描等待超时（45s）",
            ));
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
    }

    // Step 3: POST /integration/quick-work/qbs-event 挂载到会话目录，拿到 serverPath
    let qbs_url = format!("{scheme}://{ws_host}/integration/quick-work/qbs-event");
    let qbs_body = json!({
        "eventType": "invokeAgent",
        "path": format!("files/upload/{thread_id}"),
        "body": {
            "attachmentId": attachment_id,
        }
    });
    let qbs_resp = http
        .post(&qbs_url)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .header("origin", QUICK_ORIGIN)
        .header("user-agent", quick_user_agent())
        .header("x-amzn-qs-internal-trace-id", &trace_id)
        .timeout(Duration::from_secs(20))
        .json(&qbs_body)
        .send()
        .await
        .map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("Amazon Quick qbs-event 挂载附件失败：{e}"),
            )
        })?;
    let qbs_status = qbs_resp.status().as_u16();
    let qbs_text = qbs_resp.text().await.unwrap_or_default();
    if !(200..300).contains(&qbs_status) {
        return Err(classify_http_status(qbs_status, &qbs_text, "挂载会话附件"));
    }
    let qbs_json: Value = serde_json::from_str(&qbs_text).unwrap_or(Value::Null);
    let server_path = extract_server_path(&qbs_json).ok_or_else(|| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "Amazon Quick qbs-event 响应缺少 serverPath：{}",
                snippet(&qbs_text)
            ),
        )
    })?;

    Ok(UploadedAttachment {
        attachment_id,
        server_path,
        file_name: "context.txt".into(),
        size_bytes: content.len(),
    })
}

fn extract_server_path(v: &Value) -> Option<String> {
    if let Some(p) = extract_str_by_pointers(
        v,
        &[
            "/serverPath",
            "/server_path",
            "/path",
            "/filePath",
            "/data/serverPath",
            "/data/server_path",
            "/body/serverPath",
            "/body/server_path",
            "/response/serverPath",
        ],
    ) {
        return Some(p);
    }
    if let Some(body_str) = v.get("body").and_then(Value::as_str) {
        if let Ok(inner) = serde_json::from_str::<Value>(body_str) {
            return extract_str_by_pointers(
                &inner,
                &["/serverPath", "/server_path", "/path", "/filePath"],
            );
        }
    }
    None
}

fn extract_str_by_pointers(v: &Value, pointers: &[&str]) -> Option<String> {
    for ptr in pointers {
        if let Some(s) = v.pointer(ptr).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

// ---------- 原生 RFC 6455 Binary WebSocket 客户端（支持账号级代理 + tokio-rustls） ----------

enum ProxyTransport {
    Tcp(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for ProxyTransport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ProxyTransport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

enum QuickWsStream {
    Plain(ProxyTransport),
    Tls(Box<tokio_rustls::client::TlsStream<ProxyTransport>>),
}

impl AsyncRead for QuickWsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for QuickWsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

fn quick_tls_config() -> &'static Arc<ClientConfig> {
    static CFG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let mut root_store = rustls::RootCertStore::empty();
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = root_store.add(cert);
        }
        let mut cfg = ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        // RFC 6455 HTTP/1.1 Upgrade 禁止宣告 h2 ALPN
        cfg.alpn_protocols.clear();
        Arc::new(cfg)
    })
}

fn is_loopback_or_private(host: &str) -> bool {
    let h = host.trim().trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match h.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => v4.is_loopback() || v4.is_private(),
        Ok(std::net::IpAddr::V6(v6)) => v6.is_loopback(),
        Err(_) => false,
    }
}

async fn connect_tcp_for_scope(
    host: &str,
    port: u16,
    scope_key: &str,
) -> std::result::Result<ProxyTransport, String> {
    let proxy_opt = outbound::resolve_proxy_for_scope(scope_key);
    match proxy_opt {
        Some(proxy_raw) if !is_loopback_or_private(host) => {
            connect_via_proxy(&proxy_raw, host, port).await
        }
        _ => {
            let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
                .await
                .map_err(|_| format!("连接 {host}:{port} 超时"))?
                .map_err(|e| format!("连接 {host}:{port} 失败：{e}"))?;
            let _ = tcp.set_nodelay(true);
            Ok(ProxyTransport::Tcp(tcp))
        }
    }
}

fn percent_decode_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn parse_proxy_authority(authority: &str) -> (Option<(String, String)>, &str) {
    match authority.rsplit_once('@') {
        Some((u, hp)) => {
            let (user, pass) = u.split_once(':').unwrap_or((u, ""));
            (
                Some((
                    percent_decode_component(user),
                    percent_decode_component(pass),
                )),
                hp,
            )
        }
        None => (None, authority),
    }
}

async fn connect_via_proxy(
    proxy_raw: &str,
    target_host: &str,
    target_port: u16,
) -> std::result::Result<ProxyTransport, String> {
    let normalized = outbound::normalize_proxy_url(Some(proxy_raw))?
        .ok_or_else(|| "代理地址为空".to_string())?;
    let Some((scheme_raw, rest)) = normalized.split_once("://") else {
        return Err(format!("不支持的代理地址：{normalized}"));
    };
    let scheme = scheme_raw.to_ascii_lowercase();
    let proxy_mode = match scheme.as_str() {
        "socks5" | "socks5h" => "socks5",
        "http" => "http",
        "https" => "https",
        _ => return Err(format!("不支持的代理协议：{normalized}")),
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (auth, hostport) = parse_proxy_authority(authority);
    let (p_host, p_port) = split_host_port(hostport, 0)?;
    if p_port == 0 {
        return Err("代理缺少端口".into());
    }

    let mut tcp = tokio::time::timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect((p_host.as_str(), p_port)),
    )
    .await
    .map_err(|_| format!("连接出站代理 {p_host}:{p_port} 超时"))?
    .map_err(|e| format!("连接出站代理 {p_host}:{p_port} 失败：{e}"))?;
    let _ = tcp.set_nodelay(true);

    match proxy_mode {
        "socks5" => {
            socks5_handshake(&mut tcp, auth.as_ref(), target_host, target_port).await?;
            Ok(ProxyTransport::Tcp(tcp))
        }
        "http" => {
            http_connect_handshake(&mut tcp, auth.as_ref(), target_host, target_port).await?;
            Ok(ProxyTransport::Tcp(tcp))
        }
        _ => {
            let server_name = ServerName::try_from(p_host.clone())
                .map_err(|e| format!("HTTPS 代理主机名无效：{e}"))?;
            let connector = tokio_rustls::TlsConnector::from(quick_tls_config().clone());
            let mut tls_proxy =
                tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
                    .await
                    .map_err(|_| format!("HTTPS 出站代理 {p_host}:{p_port} TLS 握手超时"))?
                    .map_err(|e| format!("HTTPS 出站代理 {p_host}:{p_port} TLS 握手失败：{e}"))?;
            http_connect_handshake(&mut tls_proxy, auth.as_ref(), target_host, target_port).await?;
            Ok(ProxyTransport::Tls(Box::new(tls_proxy)))
        }
    }
}

async fn http_connect_handshake<S: AsyncRead + AsyncWrite + Unpin>(
    tcp: &mut S,
    auth: Option<&(String, String)>,
    target_host: &str,
    target_port: u16,
) -> std::result::Result<(), String> {
    if target_host.is_empty()
        || target_host
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || b == b'\r' || b == b'\n')
    {
        return Err("CONNECT 目标主机名包含非法控制字符或空白".to_string());
    }
    let authority = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some((u, p)) = auth {
        if u.bytes().any(|b| b == b'\r' || b == b'\n')
            || p.bytes().any(|b| b == b'\r' || b == b'\n')
        {
            return Err("代理鉴权凭据包含非法换行符".to_string());
        }
        let tok = base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}").as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {tok}\r\n"));
    }
    req.push_str("\r\n");

    tokio::time::timeout(CONNECT_TIMEOUT, async {
        tcp.write_all(req.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        tcp.flush().await.map_err(|e| e.to_string())?;
        let mut hdr = Vec::with_capacity(256);
        let mut b = [0u8; 1];
        while !hdr.ends_with(b"\r\n\r\n") {
            if hdr.len() >= 16 * 1024 {
                return Err("代理 CONNECT 响应头过大".to_string());
            }
            let n = tcp.read(&mut b).await.map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("代理在 CONNECT 完成前关闭连接".to_string());
            }
            hdr.push(b[0]);
        }
        let line = String::from_utf8_lossy(&hdr);
        let first = line.lines().next().unwrap_or("");
        let code = first
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        if !(200..300).contains(&code) {
            return Err(format!("代理拒绝 CONNECT：{first}"));
        }
        Ok(())
    })
    .await
    .map_err(|_| "代理 CONNECT 握手超时".to_string())?
}

async fn socks5_handshake(
    tcp: &mut TcpStream,
    auth: Option<&(String, String)>,
    target_host: &str,
    target_port: u16,
) -> std::result::Result<(), String> {
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        if let Some((u, p)) = auth {
            tcp.write_all(&[0x05, 0x02, 0x00, 0x02])
                .await
                .map_err(|e| e.to_string())?;
            let mut m = [0u8; 2];
            tcp.read_exact(&mut m).await.map_err(|e| e.to_string())?;
            if m[0] != 0x05 {
                return Err("SOCKS5 协议版本错误".to_string());
            }
            if m[1] == 0x02 {
                let ub = u.as_bytes();
                let pb = p.as_bytes();
                if ub.len() > 255 || pb.len() > 255 {
                    return Err("SOCKS5 凭据过长".to_string());
                }
                let mut pkt = Vec::with_capacity(3 + ub.len() + pb.len());
                pkt.push(0x01);
                pkt.push(ub.len() as u8);
                pkt.extend_from_slice(ub);
                pkt.push(pb.len() as u8);
                pkt.extend_from_slice(pb);
                tcp.write_all(&pkt).await.map_err(|e| e.to_string())?;
                let mut res = [0u8; 2];
                tcp.read_exact(&mut res).await.map_err(|e| e.to_string())?;
                if res[1] != 0x00 {
                    return Err("SOCKS5 认证失败".to_string());
                }
            } else if m[1] != 0x00 {
                return Err("SOCKS5 认证方式不支持".to_string());
            }
        } else {
            tcp.write_all(&[0x05, 0x01, 0x00])
                .await
                .map_err(|e| e.to_string())?;
            let mut m = [0u8; 2];
            tcp.read_exact(&mut m).await.map_err(|e| e.to_string())?;
            if m != [0x05, 0x00] {
                return Err("SOCKS5 代理要求认证".to_string());
            }
        }

        let clean = target_host.trim_start_matches('[').trim_end_matches(']');
        let mut req = Vec::with_capacity(7 + clean.len());
        req.extend_from_slice(&[0x05, 0x01, 0x00]);
        if let Ok(ip) = clean.parse::<std::net::IpAddr>() {
            match ip {
                std::net::IpAddr::V4(v4) => {
                    req.push(0x01);
                    req.extend_from_slice(&v4.octets());
                }
                std::net::IpAddr::V6(v6) => {
                    req.push(0x04);
                    req.extend_from_slice(&v6.octets());
                }
            }
        } else {
            let hb = clean.as_bytes();
            if hb.len() > 255 {
                return Err("目标主机名过长".to_string());
            }
            req.push(0x03);
            req.push(hb.len() as u8);
            req.extend_from_slice(hb);
        }
        req.extend_from_slice(&target_port.to_be_bytes());
        tcp.write_all(&req).await.map_err(|e| e.to_string())?;

        let mut head = [0u8; 4];
        tcp.read_exact(&mut head).await.map_err(|e| e.to_string())?;
        if head[0] != 0x05 || head[1] != 0x00 {
            return Err(format!("SOCKS5 连接目标失败（code={}）", head[1]));
        }
        match head[3] {
            0x01 => {
                let mut skip = [0u8; 6];
                tcp.read_exact(&mut skip).await.map_err(|e| e.to_string())?;
            }
            0x04 => {
                let mut skip = [0u8; 18];
                tcp.read_exact(&mut skip).await.map_err(|e| e.to_string())?;
            }
            0x03 => {
                let mut len = [0u8; 1];
                tcp.read_exact(&mut len).await.map_err(|e| e.to_string())?;
                let mut skip = vec![0u8; len[0] as usize + 2];
                tcp.read_exact(&mut skip).await.map_err(|e| e.to_string())?;
            }
            other => return Err(format!("SOCKS5 未知地址类型：{other}")),
        }
        Ok(())
    })
    .await
    .map_err(|_| "SOCKS5 握手超时".to_string())?
}

fn split_host_port(
    authority: &str,
    default_port: u16,
) -> std::result::Result<(String, u16), String> {
    if let Some(v6) = authority.strip_prefix('[') {
        let (h, tail) = v6.split_once(']').ok_or("IPv6 地址格式错误")?;
        let p = match tail.strip_prefix(':') {
            Some(ps) => ps.parse::<u16>().map_err(|_| format!("端口无效：{ps}"))?,
            None => default_port,
        };
        return Ok((h.to_string(), p));
    }
    if let Some((h, ps)) = authority.rsplit_once(':') {
        let p = ps.parse::<u16>().map_err(|_| format!("端口无效：{ps}"))?;
        return Ok((h.to_string(), p));
    }
    Ok((authority.to_string(), default_port))
}

fn ws_accept_for(key: &str) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(key.as_bytes());
    ctx.update(WS_GUID.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(ctx.finish().as_ref())
}

fn encode_masked_ws_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut mask = [0u8; 4];
    rand::rng().fill_bytes(&mut mask);
    let len = payload.len();
    let mut out = Vec::with_capacity(len + 14);
    out.push(0x80 | (opcode & 0x0f));
    if len < 126 {
        out.push(0x80 | (len as u8));
    } else if len <= 65535 {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        out.push(b ^ mask[i & 3]);
    }
    out
}

struct QuickWsClient {
    stream: QuickWsStream,
    prebuffer: Vec<u8>,
    eventstream_buf: Vec<u8>,
    pending_events: Vec<Value>,
    assembler: ChunkedFrameAssembler,
    /// 分片消息重组缓冲：保留首帧 opcode（`0x01` Text 或 `0x02` Binary），供后续 `0x00` 续帧使用。
    assembling: Option<(u8, Vec<u8>)>,
}

impl QuickWsClient {
    async fn connect(
        ws_host: &str,
        token: &str,
        outpost_id: &str,
        working_session_id: &str,
        scope_key: &str,
        tls: bool,
    ) -> std::result::Result<Self, UpstreamError> {
        let default_port = if tls { 443 } else { 80 };
        let (host, port) = split_host_port(ws_host, default_port).map_err(|msg| {
            UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                format!("Amazon Quick ws_host 无效：{msg}"),
            )
        })?;
        let tcp = connect_tcp_for_scope(&host, port, scope_key)
            .await
            .map_err(|msg: String| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("Amazon Quick WebSocket TCP 建连失败：{msg}"),
                )
            })?;

        let mut stream = if tls {
            let server_name = ServerName::try_from(host.clone()).map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    format!("Amazon Quick TLS 主机名无效：{e}"),
                )
            })?;
            let connector = tokio_rustls::TlsConnector::from(quick_tls_config().clone());
            let tls_stream =
                tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
                    .await
                    .map_err(|_| {
                        UpstreamError::new(
                            UpstreamKind::Timeout,
                            504,
                            "Amazon Quick WebSocket TLS 握手超时",
                        )
                    })?
                    .map_err(|e| {
                        UpstreamError::new(
                            UpstreamKind::Upstream,
                            502,
                            format!("Amazon Quick WebSocket TLS 握手失败：{e}"),
                        )
                    })?;
            QuickWsStream::Tls(Box::new(tls_stream))
        } else {
            QuickWsStream::Plain(tcp)
        };

        let mut nonce = [0u8; 16];
        rand::rng().fill_bytes(&mut nonce);
        let ws_key = base64::engine::general_purpose::STANDARD.encode(nonce);
        let expected_accept = ws_accept_for(&ws_key);
        let trace_id = Uuid::new_v4().to_string();

        let path_and_query = format!(
            "/streaming/quickwork-chat-bidirectional-stream?surfaceType={}&token={}&outpostId={}&workingSessionId={}&channel=prod",
            url_encode_component(SURFACE_TYPE),
            url_encode_component(token),
            url_encode_component(outpost_id),
            url_encode_component(working_session_id),
        );
        let host_hdr = if (tls && port == 443) || (!tls && port == 80) {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        let ua = quick_user_agent();
        if [
            host_hdr.as_str(),
            token,
            outpost_id,
            working_session_id,
            ua.as_str(),
        ]
        .iter()
        .any(|v| v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0))
        {
            return Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                "Amazon Quick WebSocket 请求头包含非法换行或控制字符",
            ));
        }
        let req = format!(
            "GET {path_and_query} HTTP/1.1\r\n\
             Host: {host_hdr}\r\n\
             Connection: Upgrade\r\n\
             Upgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Authorization: Bearer {token}\r\n\
             Origin: {QUICK_ORIGIN}\r\n\
             User-Agent: {ua}\r\n\
             x-amzn-qs-internal-trace-id: {trace_id}\r\n\
             X-Surface-Type: {SURFACE_TYPE}\r\n\
             X-Outpost-Id: {outpost_id}\r\n\
             X-Agent-Service-Type: {AGENT_SERVICE_TYPE}\r\n\
             X-Working-Session-Id: {working_session_id}\r\n\
             \r\n"
        );

        let (raw_head, leftover) = tokio::time::timeout(CONNECT_TIMEOUT, async {
            stream
                .write_all(req.as_bytes())
                .await
                .map_err(|e| format!("写出 WS Upgrade 请求失败：{e}"))?;
            stream
                .flush()
                .await
                .map_err(|e| format!("刷新 WS Upgrade 请求失败：{e}"))?;
            let mut buf = Vec::with_capacity(1024);
            let mut chunk = [0u8; 2048];
            loop {
                if let Some(idx) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    return Ok((buf[..idx].to_vec(), buf[idx + 4..].to_vec()));
                }
                if buf.len() > 64 * 1024 {
                    return Err("WS Upgrade 响应头超过 64KB".into());
                }
                let n = stream
                    .read(&mut chunk)
                    .await
                    .map_err(|e| format!("读取 WS Upgrade 响应失败：{e}"))?;
                if n == 0 {
                    return Err("对端在 WS 握手完成前关闭连接".into());
                }
                buf.extend_from_slice(&chunk[..n]);
            }
        })
        .await
        .map_err(|_| {
            UpstreamError::new(
                UpstreamKind::Timeout,
                504,
                "等待 Amazon Quick WebSocket 101 握手响应超时",
            )
        })?
        .map_err(|msg: String| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("Amazon Quick WebSocket 握手失败：{msg}"),
            )
        })?;

        let head_str = String::from_utf8_lossy(&raw_head);
        let mut lines = head_str.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);

        let mut accept_header: Option<String> = None;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                    accept_header = Some(v.trim().to_string());
                }
            }
        }

        if status != 101 {
            let body_hint = String::from_utf8_lossy(&leftover);
            return Err(classify_http_status(
                if status == 0 { 502 } else { status },
                &body_hint,
                "WebSocket 握手",
            ));
        }

        if accept_header.as_deref() != Some(expected_accept.as_str()) {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "Amazon Quick WebSocket Sec-WebSocket-Accept 校验失败",
            ));
        }

        Ok(Self {
            stream,
            prebuffer: leftover,
            eventstream_buf: Vec::new(),
            pending_events: Vec::new(),
            assembler: ChunkedFrameAssembler::default(),
            assembling: None,
        })
    }

    /// 严格发送 Binary 掩码帧（`opcode = 0x2`），包装为 `rawInputEvent` + Base64 内层 JSON。
    async fn send_raw_input_event(
        &mut self,
        inner: &Value,
    ) -> std::result::Result<(), UpstreamError> {
        let inner_bytes = serde_json::to_vec(inner).map_err(|e| {
            UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                format!("序列化 Quick 内层消息失败：{e}"),
            )
        })?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&inner_bytes);
        let envelope = json!({
            "eventType": "rawInputEvent",
            "payload": {
                "payload": b64,
            }
        });
        let wire_payload = serde_json::to_vec(&envelope).map_err(|e| {
            UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                format!("序列化 Quick rawInputEvent 失败：{e}"),
            )
        })?;
        let frame = encode_masked_ws_frame(0x02, &wire_payload);
        self.stream.write_all(&frame).await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("发送 Quick Binary WS 帧失败：{e}"),
            )
        })?;
        self.stream.flush().await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("刷新 Quick Binary WS 帧失败：{e}"),
            )
        })
    }

    async fn send_pong(&mut self, payload: &[u8]) -> std::result::Result<(), UpstreamError> {
        let frame = encode_masked_ws_frame(0x0a, payload);
        self.stream.write_all(&frame).await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("回复 Quick WebSocket Pong 失败：{e}"),
            )
        })?;
        let _ = self.stream.flush().await;
        Ok(())
    }

    async fn send_ping(&mut self, payload: &[u8]) -> std::result::Result<(), UpstreamError> {
        let frame = encode_masked_ws_frame(0x09, payload);
        self.stream.write_all(&frame).await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("发送 Quick WebSocket Ping 保活帧失败：{e}"),
            )
        })?;
        let _ = self.stream.flush().await;
        Ok(())
    }

    /// 尝试从 `prebuffer` 中零拷贝解析一条完整 RFC 6455 帧；字节不足时保持缓冲原样并返回 `Ok(None)`，
    /// 使上层 `stream.read()` 可安全被 25s 客户端 Ping 定时器中断而不破坏帧边界。
    fn try_parse_buffered_ws_frame(
        buf: &mut Vec<u8>,
    ) -> std::result::Result<Option<(bool, u8, Vec<u8>)>, UpstreamError> {
        if buf.len() < 2 {
            return Ok(None);
        }
        let fin = (buf[0] & 0x80) != 0;
        let opcode = buf[0] & 0x0f;
        let masked = (buf[1] & 0x80) != 0;
        let mut offset = 2usize;
        let mut len = (buf[1] & 0x7f) as usize;
        if len == 126 {
            if buf.len() < offset + 2 {
                return Ok(None);
            }
            len = u16::from_be_bytes([buf[offset], buf[offset + 1]]) as usize;
            offset += 2;
        } else if len == 127 {
            if buf.len() < offset + 8 {
                return Ok(None);
            }
            let len64 = u64::from_be_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
                buf[offset + 4],
                buf[offset + 5],
                buf[offset + 6],
                buf[offset + 7],
            ]);
            if len64 > MAX_WS_FRAME_BYTES as u64 {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("Quick WS 单帧超出 16 MiB 上限：{len64}"),
                ));
            }
            len = len64 as usize;
            offset += 8;
        }
        if len > MAX_WS_FRAME_BYTES {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("Quick WS 帧长度超限：{len}"),
            ));
        }
        let mask_len = if masked { 4 } else { 0 };
        let total = offset.saturating_add(mask_len).saturating_add(len);
        if buf.len() < total {
            return Ok(None);
        }
        let mut mask = [0u8; 4];
        if masked {
            mask.copy_from_slice(&buf[offset..offset + 4]);
            offset += 4;
        }
        let mut payload = buf[offset..offset + len].to_vec();
        if masked {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i & 3];
            }
        }
        buf.drain(..total);
        Ok(Some((fin, opcode, payload)))
    }

    /// 读取下一条解包并完成 `_chunked_frame` 重组后的内层业务事件。
    /// 自动回复 `Ping` → `Pong`，并在长思考静默期每 25s 主动发送 RFC 6455 掩码 `Ping`（`0x89`）保活。
    async fn next_event(
        &mut self,
        idle_timeout: Duration,
        overall_deadline: Instant,
    ) -> std::result::Result<Option<Value>, UpstreamError> {
        if !self.pending_events.is_empty() {
            return Ok(Some(self.pending_events.remove(0)));
        }

        let mut idle_deadline = Instant::now() + idle_timeout;
        let mut next_ping_at = Instant::now() + CLIENT_WS_PING_INTERVAL;
        let mut read_tmp = [0u8; 8192];

        loop {
            let frame =
                if let Some(parsed) = Self::try_parse_buffered_ws_frame(&mut self.prebuffer)? {
                    parsed
                } else {
                    let now = Instant::now();
                    if now >= overall_deadline {
                        return Err(UpstreamError::new(
                            UpstreamKind::Timeout,
                            504,
                            "Amazon Quick WebSocket 整轮等待超时",
                        ));
                    }
                    if now >= idle_deadline {
                        return Err(UpstreamError::new(
                            UpstreamKind::Timeout,
                            504,
                            "Amazon Quick WebSocket 空闲读超时",
                        ));
                    }
                    let next_wakeup = overall_deadline.min(idle_deadline).min(next_ping_at);
                    let wait = next_wakeup.saturating_duration_since(now);
                    match tokio::time::timeout(wait, self.stream.read(&mut read_tmp)).await {
                        Ok(Ok(0)) => return Ok(None),
                        Ok(Ok(n)) => {
                            self.prebuffer.extend_from_slice(&read_tmp[..n]);
                            let refreshed_now = Instant::now();
                            idle_deadline = refreshed_now + idle_timeout;
                            next_ping_at = refreshed_now + CLIENT_WS_PING_INTERVAL;
                            continue;
                        }
                        Ok(Err(e)) => {
                            return Err(UpstreamError::new(
                                UpstreamKind::Upstream,
                                502,
                                format!("读取 Quick WebSocket 数据失败：{e}"),
                            ))
                        }
                        Err(_) => {
                            let woke_at = Instant::now();
                            if woke_at >= overall_deadline {
                                return Err(UpstreamError::new(
                                    UpstreamKind::Timeout,
                                    504,
                                    "Amazon Quick WebSocket 整轮等待超时",
                                ));
                            }
                            if woke_at >= idle_deadline {
                                return Err(UpstreamError::new(
                                    UpstreamKind::Timeout,
                                    504,
                                    "Amazon Quick WebSocket 空闲读超时",
                                ));
                            }
                            if woke_at >= next_ping_at {
                                self.send_ping(b"hb").await?;
                                next_ping_at = Instant::now() + CLIENT_WS_PING_INTERVAL;
                            }
                            continue;
                        }
                    }
                };

            let (fin, opcode, payload) = frame;
            match opcode {
                0x09 => {
                    // Ping -> 立即回 Pong 并继续循环（自动刷新 idle_deadline）
                    self.send_pong(&payload).await?;
                    let refreshed_now = Instant::now();
                    idle_deadline = refreshed_now + idle_timeout;
                    next_ping_at = refreshed_now + CLIENT_WS_PING_INTERVAL;
                    continue;
                }
                0x0a => {
                    // Pong -> 刷新 idle_deadline
                    let refreshed_now = Instant::now();
                    idle_deadline = refreshed_now + idle_timeout;
                    next_ping_at = refreshed_now + CLIENT_WS_PING_INTERVAL;
                    continue;
                }
                0x08 => {
                    // Close
                    return Ok(None);
                }
                0x01 | 0x02 => {
                    let message_bytes = if fin {
                        self.assembling = None;
                        payload
                    } else {
                        self.assembling = Some((opcode, payload));
                        continue;
                    };
                    self.ingest_ws_message(opcode, message_bytes)?;
                }
                0x00 => {
                    if let Some((_, buf)) = self.assembling.as_mut() {
                        if buf.len() + payload.len() > MAX_WS_FRAME_BYTES {
                            return Err(UpstreamError::new(
                                UpstreamKind::Upstream,
                                502,
                                "Quick WS 分片重组超出 16 MiB 上限",
                            ));
                        }
                        buf.extend_from_slice(&payload);
                        if fin {
                            let (init_opcode, full) =
                                self.assembling.take().unwrap_or((0x02, Vec::new()));
                            self.ingest_ws_message(init_opcode, full)?;
                        } else {
                            continue;
                        }
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }

            if !self.pending_events.is_empty() {
                return Ok(Some(self.pending_events.remove(0)));
            }
        }
    }

    fn ingest_ws_message(
        &mut self,
        opcode: u8,
        bytes: Vec<u8>,
    ) -> std::result::Result<(), UpstreamError> {
        if bytes.is_empty() {
            return Ok(());
        }
        // Binary 帧按 AWS EventStream 解码；若上游偶发纯 JSON Text 帧则直接解包兼容。
        if opcode == 0x01 && bytes.first() == Some(&b'{') {
            if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                self.push_unwrapped_event(v)?;
            }
            return Ok(());
        }

        self.eventstream_buf.extend_from_slice(&bytes);
        let frames = decode_eventstream_frames(&mut self.eventstream_buf).map_err(|msg| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("解码 Amazon Quick EventStream 帧失败：{msg}"),
            )
        })?;

        for msg in frames {
            let msg_type = msg
                .headers
                .get(":message-type")
                .map(String::as_str)
                .unwrap_or("event");
            if msg_type.eq_ignore_ascii_case("exception") || msg_type.eq_ignore_ascii_case("error")
            {
                let err_code = msg
                    .headers
                    .get(":exception-type")
                    .or_else(|| msg.headers.get(":error-code"))
                    .cloned()
                    .unwrap_or_else(|| "EventStreamError".into());
                let detail = String::from_utf8_lossy(&msg.payload).into_owned();
                return Err(classify_quick_error(&err_code, &detail));
            }
            if msg.payload.is_empty() {
                continue;
            }
            let Ok(outer) = serde_json::from_slice::<Value>(&msg.payload) else {
                continue;
            };
            self.push_unwrapped_event(outer)?;
        }
        Ok(())
    }

    fn push_unwrapped_event(&mut self, outer: Value) -> std::result::Result<(), UpstreamError> {
        let unwrapped = unwrap_quick_output_event(outer);
        match self.assembler.push(unwrapped) {
            Ok(Some(ev)) => self.pending_events.push(ev),
            Ok(None) => {}
            Err(msg) => {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("Amazon Quick 分片重组失败：{msg}"),
                ));
            }
        }
        Ok(())
    }
}

/// 拆解 AWS Quick 下行事件外层包装（`rawOutputEvent` / `payload.payload` Base64 或嵌套 JSON 字符串）。
fn unwrap_quick_output_event(outer: Value) -> Value {
    let candidate = outer
        .pointer("/payload/payload")
        .or_else(|| outer.pointer("/rawOutputEvent/payload"))
        .or_else(|| outer.get("payload"));

    if let Some(node) = candidate {
        if let Some(s) = node.as_str() {
            let trimmed = s.trim();
            if trimmed.starts_with('{') {
                if let Ok(inner) = serde_json::from_str::<Value>(trimmed) {
                    return inner;
                }
            }
            if let Ok(decoded) = base64::engine::general_purpose::STANDARD
                .decode(trimmed)
                .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
            {
                if let Ok(inner) = serde_json::from_slice::<Value>(&decoded) {
                    return inner;
                }
            }
        } else if node.is_object() && node.get("type").is_some() {
            return node.clone();
        }
    }
    outer
}

// ---------- 请求格式化与主执行入口 ----------

fn build_prompt_text(request: &ChatRequest) -> String {
    let mut sections: Vec<String> = Vec::new();
    for msg in &request.messages {
        match msg.role {
            Role::System => {
                let t = msg.text.trim();
                if !t.is_empty() {
                    sections.push(format!("[System]\n{t}"));
                }
            }
            Role::User => {
                let t = msg.text.trim();
                if !t.is_empty() {
                    sections.push(format!("[User]\n{t}"));
                }
            }
            Role::Assistant => {
                let mut part = msg.text.trim().to_string();
                for tc in &msg.tool_calls {
                    if !part.is_empty() {
                        part.push('\n');
                    }
                    part.push_str(&format!("[ToolCall {}({})]", tc.name, tc.arguments));
                }
                if !part.is_empty() {
                    sections.push(format!("[Assistant]\n{part}"));
                }
            }
            Role::Tool => {
                for tr in &msg.tool_results {
                    sections.push(format!("[ToolResult {}]\n{}", tr.tool_name, tr.text));
                }
                if msg.tool_results.is_empty() && !msg.text.trim().is_empty() {
                    sections.push(format!("[ToolResult]\n{}", msg.text.trim()));
                }
            }
        }
    }

    // 单轮纯用户消息时省去多余标签
    if request.messages.len() == 1 && request.messages[0].role == Role::User {
        return request.messages[0].text.clone();
    }
    if sections.is_empty() {
        " ".to_string()
    } else {
        sections.join("\n\n")
    }
}

fn resolve_outpost_id(creds: &AmazonQuickCredentials, scope: &str) -> String {
    if let Some(oid) = creds
        .outpost_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return oid.to_string();
    }
    outbound::pinned_uuid_for_scope(scope).unwrap_or_else(|| creds.effective_outpost_id())
}

/// Amazon Quick 原生双向 WebSocket 执行入口。
pub async fn execute(
    target: &super::wire::Target,
    request: &ChatRequest,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> std::result::Result<Completion, UpstreamError> {
    let started = Instant::now();
    let creds =
        AmazonQuickCredentials::parse(&target.api_key, Some(&target.base_url)).map_err(|msg| {
            UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("Amazon Quick「{}」凭证无效：{msg}", target.name),
            )
        })?;

    let scope = target
        .scope_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("amazon-quick:{}", target.name));
    let http = outbound::http_client_for_account(&scope);

    let mut access_token = resolve_token(
        &http,
        &scope,
        &creds,
        target.provider_id.as_deref(),
        target.secrets.as_deref(),
    )
    .await?;
    let ws_host = creds.effective_ws_host(Some(&target.base_url));
    let outpost_id = resolve_outpost_id(&creds, &scope);
    let working_session_id = Uuid::new_v4().to_string();
    let thread_id = request
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let explicit_effort = if request.is_thinking_disabled() {
        Some("off")
    } else {
        request.requested_reasoning_effort()
    };
    let (agent_mode, thinking_effort) =
        resolve_model_route(&target.upstream_model, explicit_effort);

    let full_prompt = build_prompt_text(request);
    let use_tls = !target.base_url.trim().starts_with("http://")
        && !target.base_url.trim().starts_with("ws://");

    // 建连 / 附件上传遇到 401/403 且具备 refresh_token 或绑定密文库时，强制刷新/重读重试 1 次；
    // 跨重试缓存已上传的附件元数据，避免 WS 建连 401 重试时重复上传 context.txt。
    let can_retry_auth = creds.can_refresh()
        || (target
            .provider_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            && target.secrets.is_some());
    let mut retried_auth = false;
    let mut cached_attachment: Option<UploadedAttachment> = None;
    let (uploaded_attachment, mut ws) = loop {
        if full_prompt.len() > INLINE_LIMIT_BYTES && cached_attachment.is_none() {
            match upload_context_attachment(
                &http,
                &ws_host,
                &access_token,
                &thread_id,
                full_prompt.as_bytes(),
                use_tls,
            )
            .await
            {
                Ok(att) => {
                    cached_attachment = Some(att);
                }
                Err(err)
                    if !retried_auth
                        && can_retry_auth
                        && (err.kind == UpstreamKind::Auth
                            || err.status == 401
                            || err.status == 403) =>
                {
                    retried_auth = true;
                    let (refreshed, _) = resolve_token_inner(
                        &http,
                        &scope,
                        &creds,
                        target.provider_id.as_deref(),
                        target.secrets.as_deref(),
                        TOKEN_REFRESH_MARGIN_SECS,
                        true,
                        Some(access_token.as_str()),
                    )
                    .await?;
                    access_token = refreshed;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }

        match QuickWsClient::connect(
            &ws_host,
            &access_token,
            &outpost_id,
            &working_session_id,
            &scope,
            use_tls,
        )
        .await
        {
            Ok(ws) => break (cached_attachment, ws),
            Err(err)
                if !retried_auth
                    && can_retry_auth
                    && (err.kind == UpstreamKind::Auth
                        || err.status == 401
                        || err.status == 403) =>
            {
                retried_auth = true;
                let (refreshed, _) = resolve_token_inner(
                    &http,
                    &scope,
                    &creds,
                    target.provider_id.as_deref(),
                    target.secrets.as_deref(),
                    TOKEN_REFRESH_MARGIN_SECS,
                    true,
                    Some(access_token.as_str()),
                )
                .await?;
                access_token = refreshed;
                continue;
            }
            Err(err) => return Err(err),
        }
    };

    // 1. session_connect（携带全部 6 项必需能力标志）→ 等待 session_established / connected
    let connect_msg = json!({
        "type": "session_connect",
        "outpost_id": outpost_id,
        "working_session_id": working_session_id,
        "app_version": APP_VERSION,
        "surface_type": SURFACE_TYPE,
        "capabilities": {
            "acp_first_text": 1,
            "user_notification": 1,
            "subtask_progress": 1,
            "external_agent_sign_in": 1,
            "recents_promotion": 1,
            "self_registering_connectors": 1,
        }
    });
    ws.send_raw_input_event(&connect_msg).await?;
    wait_for_handshake_event(
        &mut ws,
        &["session_established", "connected"],
        "session_connect",
    )
    .await?;

    // 2. session_create (session_id = thread_id) → 等待 session_created
    let create_msg = json!({
        "type": "session_create",
        "session_id": thread_id,
        "agent_mode": agent_mode,
        "thinking_effort": thinking_effort,
    });
    ws.send_raw_input_event(&create_msg).await?;
    wait_for_handshake_event(&mut ws, &["session_created"], "session_create").await?;

    // 3. user_message（若超 55 KB 则附挂已上传的 context.txt）
    let mut user_msg = json!({
        "type": "user_message",
        "session_id": thread_id,
        "message_id": Uuid::new_v4().to_string(),
        "agent_mode": agent_mode,
        "thinking_effort": thinking_effort,
    });
    if let Some(att) = uploaded_attachment {
        user_msg["content"] = json!(
            "Please read the attached file context.txt in full and respond to the conversation/instructions inside it."
        );
        user_msg["attachments"] = json!([
            {
                "attachmentId": att.attachment_id,
                "name": att.file_name,
                "contentType": "text/plain",
                "size": att.size_bytes,
                "serverPath": att.server_path,
            }
        ]);
    } else {
        user_msg["content"] = json!(full_prompt);
    }
    ws.send_raw_input_event(&user_msg).await?;

    // 4. 读取下行 EventStream 事件流
    let overall_deadline = Instant::now() + TURN_OVERALL_TIMEOUT;
    let mut text = String::new();
    let mut thinking = String::new();
    let mut ttft_ms: Option<u64> = None;
    let mut usage = Usage::default();
    let mut usage_measured = false;
    let mut finish_reason = FinishReason::Stop;

    while let Some(ev) = ws.next_event(TURN_IDLE_TIMEOUT, overall_deadline).await? {
        let ev_type = ev
            .get("type")
            .or_else(|| ev.get("event_type"))
            .or_else(|| ev.get("eventType"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();

        match ev_type {
            "thinking_delta" => {
                if let Some(chunk) = extract_delta_str(&ev) {
                    if !chunk.is_empty() {
                        if ttft_ms.is_none() {
                            ttft_ms = Some(started.elapsed().as_millis() as u64);
                        }
                        thinking.push_str(chunk);
                        on_delta(Delta::Thinking(chunk.to_string()));
                    }
                }
            }
            "text_delta" => {
                if let Some(chunk) = extract_delta_str(&ev) {
                    if !chunk.is_empty() {
                        if ttft_ms.is_none() {
                            ttft_ms = Some(started.elapsed().as_millis() as u64);
                        }
                        text.push_str(chunk);
                        on_delta(Delta::Text(chunk.to_string()));
                    }
                }
            }
            "text_complete" => {
                if let Some(full) = extract_delta_str(&ev) {
                    if !full.is_empty() {
                        if text.is_empty() {
                            if ttft_ms.is_none() {
                                ttft_ms = Some(started.elapsed().as_millis() as u64);
                            }
                            text.push_str(full);
                            on_delta(Delta::Text(full.to_string()));
                        } else if full.starts_with(text.as_str()) && full.len() > text.len() {
                            let tail = &full[text.len()..];
                            text.push_str(tail);
                            on_delta(Delta::Text(tail.to_string()));
                        }
                    }
                }
            }
            "turn_usage" => {
                apply_quick_usage(&ev, &mut usage, &mut usage_measured);
            }
            "message_complete" => {
                let continuation = ev
                    .get("continuation_expected")
                    .or_else(|| ev.get("continuationExpected"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !continuation {
                    break;
                }
            }
            "turn_completed" | "stream_ended" => {
                break;
            }
            "guardrail_blocked" => {
                finish_reason = FinishReason::ContentFilter;
                let reason = ev
                    .get("message")
                    .or_else(|| ev.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("内容触发 Amazon Quick 安全护栏拦截");
                if text.is_empty() && thinking.is_empty() {
                    return Err(UpstreamError::new(
                        UpstreamKind::BadRequest,
                        400,
                        format!("Amazon Quick 安全护栏拦截：{reason}"),
                    ));
                }
                break;
            }
            "error" => {
                let code = ev
                    .get("code")
                    .or_else(|| ev.get("error_code"))
                    .and_then(Value::as_str)
                    .unwrap_or("QUICK_ERROR");
                let msg = ev
                    .get("message")
                    .or_else(|| ev.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                return Err(classify_quick_error(code, msg));
            }
            _ => {}
        }
    }

    if text.is_empty() && thinking.is_empty() {
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "Amazon Quick「{}」WebSocket 关闭前未返回任何正文或思考内容",
                target.name
            ),
        ));
    }

    if !usage_measured {
        usage.input_tokens = estimate_tokens(&full_prompt).max(1);
        usage.output_tokens = estimate_tokens(&text).saturating_add(estimate_tokens(&thinking));
    }

    Ok(Completion {
        text,
        thinking,
        tool_calls: Vec::new(),
        finish_reason,
        usage,
        usage_measured,
        routed_model: Some(format!("{agent_mode}:{thinking_effort}")),
        ttft_ms,
        turn_ms: started.elapsed().as_millis() as u64,
        raw_response: None,
        thinking_signature: None,
        redacted_thinking: None,
    })
}

async fn wait_for_handshake_event(
    ws: &mut QuickWsClient,
    expected_types: &[&str],
    phase: &str,
) -> std::result::Result<(), UpstreamError> {
    let deadline = Instant::now() + HANDSHAKE_STEP_TIMEOUT;
    while let Some(ev) = ws.next_event(HANDSHAKE_STEP_TIMEOUT, deadline).await? {
        let ev_type = ev
            .get("type")
            .or_else(|| ev.get("event_type"))
            .or_else(|| ev.get("eventType"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if expected_types.contains(&ev_type) {
            return Ok(());
        }
        if ev_type == "error" {
            let code = ev
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("HANDSHAKE_ERROR");
            let msg = ev
                .get("message")
                .or_else(|| ev.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("握手被上游拒绝");
            return Err(classify_quick_error(code, msg));
        }
    }
    Err(UpstreamError::new(
        UpstreamKind::Upstream,
        502,
        format!("Amazon Quick 在 {phase} 阶段完成前关闭了 WebSocket 连接"),
    ))
}

fn extract_delta_str(ev: &Value) -> Option<&str> {
    ev.get("delta")
        .or_else(|| ev.get("text"))
        .or_else(|| ev.get("content"))
        .or_else(|| ev.get("thinking"))
        .and_then(Value::as_str)
}

fn apply_quick_usage(ev: &Value, usage: &mut Usage, measured: &mut bool) {
    let src = ev.get("usage").filter(|u| u.is_object()).unwrap_or(ev);
    let pick = |keys: &[&str]| -> Option<u32> {
        for k in keys {
            if let Some(n) = src.get(*k).and_then(Value::as_u64) {
                return Some(n.min(u32::MAX as u64) as u32);
            }
        }
        None
    };
    let mut touched = false;
    if let Some(n) = pick(&["input_tokens", "inputTokens", "prompt_tokens"]) {
        usage.input_tokens = usage.input_tokens.saturating_add(n);
        touched = true;
    }
    if let Some(n) = pick(&["output_tokens", "outputTokens", "completion_tokens"]) {
        usage.output_tokens = usage.output_tokens.saturating_add(n);
        touched = true;
    }
    if let Some(n) = pick(&[
        "cache_read_tokens",
        "cacheReadTokens",
        "cache_read_input_tokens",
    ]) {
        usage.cache_read_tokens = usage.cache_read_tokens.saturating_add(n);
        touched = true;
    }
    if let Some(n) = pick(&[
        "cache_write_tokens",
        "cacheWriteTokens",
        "cache_creation_input_tokens",
    ]) {
        usage.cache_write_tokens = usage.cache_write_tokens.saturating_add(n);
        touched = true;
    }
    if let Some(n) = pick(&["reasoning_tokens", "reasoningTokens", "thinking_tokens"]) {
        usage.reasoning_tokens = usage.reasoning_tokens.saturating_add(n);
        touched = true;
    }
    if touched {
        usage.input_basis = InputBasis::Unspecified;
        *measured = true;
    }
}

fn classify_http_status(status: u16, body: &str, action: &str) -> UpstreamError {
    let detail = snippet(body);
    match status {
        401 => UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("Amazon Quick {action} 鉴权失败（HTTP 401）：{detail}"),
        ),
        402 => UpstreamError::new(
            UpstreamKind::Quota,
            402,
            format!("Amazon Quick {action} 额度不足（HTTP 402）：{detail}"),
        ),
        403 => UpstreamError::new(
            UpstreamKind::Forbidden,
            403,
            format!("Amazon Quick {action} 无权访问（HTTP 403）：{detail}"),
        ),
        429 => UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!("Amazon Quick {action} 触发限流（HTTP 429）：{detail}"),
        ),
        400 => UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("Amazon Quick {action} 请求无效（HTTP 400）：{detail}"),
        ),
        _ => UpstreamError::new(
            UpstreamKind::Upstream,
            status,
            format!("Amazon Quick {action} 失败（HTTP {status}）：{detail}"),
        ),
    }
}

fn classify_quick_error(code: &str, msg: &str) -> UpstreamError {
    let combined = format!("{code} {msg}").to_ascii_lowercase();
    if combined.contains("unauthorized")
        || combined.contains("unauthenticated")
        || combined.contains("expired")
        || combined.contains("invalidtoken")
        || combined.contains("accessdenied")
    {
        return UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("Amazon Quick 鉴权失效（{code}）：{msg}"),
        );
    }
    if combined.contains("throttl") || combined.contains("rate") || combined.contains("too_many") {
        return UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!("Amazon Quick 触发限流（{code}）：{msg}"),
        );
    }
    if combined.contains("quota") || combined.contains("limit_exceeded") {
        return UpstreamError::new(
            UpstreamKind::Quota,
            402,
            format!("Amazon Quick 配额受限（{code}）：{msg}"),
        );
    }
    if is_context_overflow(msg) || combined.contains("validation") {
        return UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("Amazon Quick 请求无效（{code}）：{msg}"),
        );
    }
    UpstreamError::new(
        UpstreamKind::Upstream,
        502,
        format!("Amazon Quick 上游错误（{code}）：{msg}"),
    )
}

fn url_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn snippet(raw: &str) -> String {
    let s = raw.trim().replace('\n', " ");
    let mut out = String::new();
    for ch in s.chars().take(180) {
        out.push(ch);
    }
    if s.chars().count() > 180 {
        out.push_str("...");
    }
    out
}

// ---------- 本机 Amazon Quick Desktop Outpost 探测与一键收割 ----------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AmazonQuickLocalProbe {
    pub present: bool,
    pub binary_path: Option<String>,
    pub message: String,
}

#[cfg(any(target_os = "windows", test))]
fn windows_quickwork_agent_candidates(local_app_data: &std::path::Path) -> Vec<PathBuf> {
    vec![
        local_app_data
            .join("Programs")
            .join("Amazon Quick")
            .join("resources")
            .join("agent")
            .join("quickwork-agent.exe"),
        local_app_data
            .join("quickwork")
            .join("agent")
            .join("quickwork-agent.exe"),
    ]
}

fn find_quickwork_agent_binary() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from(
            "/Applications/Amazon Quick.app/Contents/Resources/agent/quickwork-agent",
        ));
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                candidates.push(PathBuf::from(home).join(
                    "Applications/Amazon Quick.app/Contents/Resources/agent/quickwork-agent",
                ));
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            if !local_app_data.trim().is_empty() {
                candidates.extend(windows_quickwork_agent_candidates(std::path::Path::new(
                    &local_app_data,
                )));
            }
        }
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                candidates
                    .push(PathBuf::from(home).join(".local/share/quickwork/agent/quickwork-agent"));
            }
        }
    }

    candidates.into_iter().find(|p| p.is_file())
}

/// 探测本机是否安装官方 `quickwork-agent` 桌面客户端组件。
pub fn probe_local_amazon_quick() -> AmazonQuickLocalProbe {
    match find_quickwork_agent_binary() {
        Some(path) => AmazonQuickLocalProbe {
            present: true,
            binary_path: Some(path.display().to_string()),
            message: "已检测到本机 Amazon Quick 桌面端，可一键启动本地 Outpost 收割登录态".into(),
        },
        None => AmazonQuickLocalProbe {
            present: false,
            binary_path: None,
            message: "未检测到本机 Amazon Quick 桌面端（缺少 quickwork-agent 可执行文件），请先安装并登录 Amazon Quick".into(),
        },
    }
}

async fn harvest_local_outpost_credentials() -> Result<AmazonQuickCredentials> {
    let binary = find_quickwork_agent_binary().ok_or_else(|| {
        AppError::invalid("未找到本机 Amazon Quick 客户端的 quickwork-agent 二进制。")
            .with_hint("请先安装并登录 Amazon Quick 桌面客户端后重试一键同步。")
    })?;

    // 分配空闲回环端口
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .map_err(|e| AppError::internal(format!("分配本地 Outpost 端口失败：{e}")))?;
        listener
            .local_addr()
            .map_err(|e| AppError::internal(format!("读取本地 Outpost 端口失败：{e}")))?
            .port()
    };

    // 生成 64 位小写 hex instanceToken
    let mut tok_bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut tok_bytes);
    let instance_token = hex_lower(&tok_bytes);

    let mut cmd = tokio::process::Command::new(&binary);
    cmd.args([
        "--outpost-only",
        "--manifest",
        "desktop",
        "--port",
        &port.to_string(),
    ])
    .env("QUICKWORK_BUILD_STAGE", "prod")
    .env("QUICKWORK_CLOUD_MODE", "1")
    .env("QUICKWORK_OUTPOST_PORT", port.to_string())
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(0x0800_0000);
    let mut child = cmd.spawn().map_err(|e| {
        AppError::internal(format!(
            "启动 quickwork-agent ({}) 失败：{e}",
            binary.display()
        ))
    })?;

    // 写入 instanceToken 并保持 stdin 开启（部分版本检测到 stdin EOF 会提前退出）
    let mut child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| AppError::internal("无法获取 quickwork-agent stdin 管道"))?;
    if let Err(e) = child_stdin
        .write_all(format!("{instance_token}\n").as_bytes())
        .await
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(AppError::internal(format!(
            "向 quickwork-agent 写入 instanceToken 失败：{e}"
        )));
    }
    let _ = child_stdin.flush().await;

    let harvest_result = harvest_from_local_outpost(port, &instance_token).await;

    // 无论成功或失败均干净关闭 stdin 并回收子进程
    drop(child_stdin);
    let _ = child.kill().await;
    let _ = child.wait().await;

    harvest_result
}

/// 通过本机 `quickwork-agent --outpost-only` 临时回环实例一键收割 Amazon Quick 会话凭据并入库。
pub async fn import_local_amazon_quick(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let creds = harvest_local_outpost_credentials().await?;
    let ws_host = creds.effective_ws_host(None);
    let base_url = format!("https://{ws_host}");
    let creds_json = serde_json::to_string(&creds)?;
    let identity = extract_account_identity(&creds_json);
    let suffix = creds
        .email
        .as_deref()
        .or(identity.as_deref())
        .and_then(short_identity_suffix);

    let saved = upsert_local_pool_provider_with_identity(
        db,
        secrets,
        LOCAL_PROVIDER_NAME,
        suffix.as_deref(),
        WEBSITE,
        &base_url,
        ApiFormat::AmazonQuick,
        creds_json,
        SEED_MODELS,
        identity.as_deref(),
        extract_account_identity,
    )?;
    evict_cached_token(&format!("amazon-quick:{}", saved.id));
    evict_cached_token(&format!("amazon-quick:{}", saved.name));
    Ok(saved)
}

async fn harvest_from_local_outpost(
    port: u16,
    instance_token: &str,
) -> Result<AmazonQuickCredentials> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| AppError::internal(format!("初始化回环 HTTP 客户端失败：{e}")))?;

    let base = format!("http://127.0.0.1:{port}");
    let health_url = format!("{base}/health");
    let health_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(resp) = client.get(&health_url).send().await {
            if resp.status().is_success() {
                break;
            }
        }
        if Instant::now() >= health_deadline {
            return Err(AppError::upstream(
                "等待本机 quickwork-agent Outpost 就绪超时（/health 未响应 200）。",
            )
            .with_hint("请确认本机 Amazon Quick 桌面端可正常启动并已完成登录。"));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let auth_header = format!("Bearer {instance_token}");
    let session_resp = client
        .get(format!("{base}/auth/sncs-session"))
        .header("authorization", &auth_header)
        .send()
        .await
        .map_err(|e| AppError::network(format!("请求本地 Outpost /auth/sncs-session 失败：{e}")))?;
    let sess_status = session_resp.status().as_u16();
    let sess_text = session_resp.text().await.unwrap_or_default();
    if !(200..300).contains(&sess_status) {
        return Err(AppError::unauthorized(format!(
            "本地 Outpost 未返回有效登录态（HTTP {sess_status}）：{}",
            snippet(&sess_text)
        ))
        .with_hint("请先打开 Amazon Quick 桌面客户端登录 AWS 账号，再重试一键同步。"));
    }

    let mut creds = AmazonQuickCredentials::parse(&sess_text, None).map_err(|e| {
        AppError::unauthorized(format!("解析本地 Outpost 登录态失败：{e}"))
            .with_hint("请确认已在 Amazon Quick 桌面客户端完成登录。")
    })?;

    // 补充查询 /local/outpost-id（尽力而为）
    if let Ok(outpost_resp) = client
        .get(format!("{base}/local/outpost-id"))
        .header("authorization", &auth_header)
        .send()
        .await
    {
        if outpost_resp.status().is_success() {
            if let Ok(v) = outpost_resp.json::<Value>().await {
                if let Some(oid) = extract_str_by_pointers(
                    &v,
                    &["/outpostId", "/outpost_id", "/id", "/data/outpostId"],
                ) {
                    creds.outpost_id = Some(oid);
                }
            }
        }
    }

    Ok(creds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eventstream_round_trip_and_multi_frame_partial_streaming() {
        let f1 = encode_eventstream_frame(
            &[
                (":message-type", "event"),
                (":event-type", "rawOutputEvent"),
            ],
            br#"{"hello":"world"}"#,
        );
        let f2 = encode_eventstream_frame(
            &[
                (":message-type", "event"),
                (":content-type", "application/json"),
            ],
            br#"{"seq":2}"#,
        );
        let mut wire = Vec::new();
        wire.extend_from_slice(&f1);
        wire.extend_from_slice(&f2);

        // 每次只喂 5 字节，验证跨帧/半帧边界完全无损
        let mut buf = Vec::new();
        let mut decoded = Vec::new();
        for chunk in wire.chunks(5) {
            buf.extend_from_slice(chunk);
            decoded.extend(decode_eventstream_frames(&mut buf).unwrap());
        }
        assert!(buf.is_empty());
        assert_eq!(decoded.len(), 2);
        assert_eq!(
            decoded[0].headers.get(":event-type").map(String::as_str),
            Some("rawOutputEvent")
        );
        assert_eq!(decoded[0].payload, br#"{"hello":"world"}"#);
        assert_eq!(decoded[1].payload, br#"{"seq":2}"#);
    }

    #[test]
    fn eventstream_decodes_all_header_value_types_and_rejects_bad_crc() {
        // 手工拼装包含 0..=9 全部头类型的 EventStream 帧
        let mut hdr = Vec::new();
        let push_name = |buf: &mut Vec<u8>, name: &str, ty: u8| {
            buf.push(name.len() as u8);
            buf.extend_from_slice(name.as_bytes());
            buf.push(ty);
        };
        push_name(&mut hdr, "b_true", 0);
        push_name(&mut hdr, "b_false", 1);
        push_name(&mut hdr, "i8", 2);
        hdr.push((-5i8) as u8);
        push_name(&mut hdr, "i16", 3);
        hdr.extend_from_slice(&(-1234i16).to_be_bytes());
        push_name(&mut hdr, "i32", 4);
        hdr.extend_from_slice(&42_000i32.to_be_bytes());
        push_name(&mut hdr, "i64", 5);
        hdr.extend_from_slice(&9_000_000_000i64.to_be_bytes());
        push_name(&mut hdr, "bytes", 6);
        hdr.extend_from_slice(&3u16.to_be_bytes());
        hdr.extend_from_slice(b"abc");
        push_name(&mut hdr, "str", 7);
        hdr.extend_from_slice(&2u16.to_be_bytes());
        hdr.extend_from_slice(b"ok");
        push_name(&mut hdr, "ts", 8);
        hdr.extend_from_slice(&1_700_000_000_000i64.to_be_bytes());
        push_name(&mut hdr, "uuid", 9);
        let u = Uuid::nil();
        hdr.extend_from_slice(u.as_bytes());

        let payload = b"body";
        let total_len = (12 + hdr.len() + payload.len() + 4) as u32;
        let headers_len = hdr.len() as u32;
        let mut frame = Vec::new();
        frame.extend_from_slice(&total_len.to_be_bytes());
        frame.extend_from_slice(&headers_len.to_be_bytes());
        let p_crc = crc32_ieee(&frame[0..8]);
        frame.extend_from_slice(&p_crc.to_be_bytes());
        frame.extend_from_slice(&hdr);
        frame.extend_from_slice(payload);
        let m_crc = crc32_ieee(&frame);
        frame.extend_from_slice(&m_crc.to_be_bytes());

        let mut buf = frame.clone();
        let msgs = decode_eventstream_frames(&mut buf).unwrap();
        assert_eq!(msgs.len(), 1);
        let h = &msgs[0].headers;
        assert_eq!(h.get("b_true").map(String::as_str), Some("true"));
        assert_eq!(h.get("b_false").map(String::as_str), Some("false"));
        assert_eq!(h.get("i8").map(String::as_str), Some("-5"));
        assert_eq!(h.get("i16").map(String::as_str), Some("-1234"));
        assert_eq!(h.get("i32").map(String::as_str), Some("42000"));
        assert_eq!(h.get("i64").map(String::as_str), Some("9000000000"));
        assert_eq!(h.get("bytes").map(String::as_str), Some("YWJj"));
        assert_eq!(h.get("str").map(String::as_str), Some("ok"));
        assert_eq!(h.get("ts").map(String::as_str), Some("1700000000000"));
        assert_eq!(
            h.get("uuid").map(String::as_str),
            Some("00000000-0000-0000-0000-000000000000")
        );
        assert_eq!(msgs[0].payload, b"body");

        // 破坏 message CRC 必须报错
        let mut corrupted = frame;
        let last = corrupted.len() - 1;
        corrupted[last] ^= 0xff;
        assert!(decode_eventstream_frames(&mut corrupted).is_err());
    }

    #[test]
    fn chunked_frame_assembler_reassembles_out_of_order_base64_chunks() {
        let mut asm = ChunkedFrameAssembler::default();
        let full_json = r#"{"type":"text_delta","delta":"hello from reassembled chunk!"}"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(full_json.as_bytes());
        let mid = b64.len() / 2;

        // 乱序到达：先收第 1 片，再收第 0 片
        let c1 = json!({
            "type": "_chunked_frame",
            "chunk_id": "chk_1",
            "chunk_index": 1,
            "total_chunks": 2,
            "data": &b64[mid..],
        });
        let c0 = json!({
            "type": "_chunked_frame",
            "chunk_id": "chk_1",
            "chunk_index": 0,
            "total_chunks": 2,
            "data": &b64[..mid],
        });
        assert!(asm.push(c1).unwrap().is_none());
        let done = asm.push(c0).unwrap().unwrap();
        assert_eq!(done["type"], "text_delta");
        assert_eq!(done["delta"], "hello from reassembled chunk!");
    }

    #[test]
    fn resolves_model_routes_and_effort_invariants() {
        assert_eq!(match_known_model_route("quick-fast"), Some(("fast", "off")));
        assert_eq!(
            match_known_model_route("amazon-quick/claude-haiku-4-5"),
            Some(("fast", "off"))
        );
        assert_eq!(
            match_known_model_route("amazon-quick/auto"),
            Some(("balanced", "off"))
        );
        assert_eq!(
            match_known_model_route("quick/auto"),
            Some(("balanced", "off"))
        );
        assert_eq!(match_known_model_route("fast"), Some(("fast", "off")));
        assert_eq!(
            match_known_model_route("balanced"),
            Some(("balanced", "off"))
        );
        assert_eq!(match_known_model_route("smart"), Some(("smart", "off")));
        assert_eq!(
            match_known_model_route("advanced"),
            Some(("advanced", "high"))
        );
        // 严格防劫持：非 Quick 裸模型一律返回 None
        for foreign in [
            "gpt-5",
            "deepseek-chat",
            "gemini-2.5-pro",
            "claude-haiku-4-5",
            "claude-sonnet-4-5",
            "claude-opus-4-6",
            "sonnet",
            "auto",
            "grok-4-fast",
            "provider/gpt-5",
            "provider/auto",
        ] {
            assert_eq!(
                match_known_model_route(foreign),
                None,
                "foreign model must not match Amazon Quick: {foreign}"
            );
        }

        assert_eq!(resolve_model_route("quick-fast", None), ("fast", "off"));
        assert_eq!(
            resolve_model_route("quick-fast", Some("high")),
            ("fast", "off")
        );
        assert_eq!(
            resolve_model_route("amazon-quick/claude-haiku-4-5", Some("high")),
            ("fast", "off")
        );
        assert_eq!(
            resolve_model_route("quick-balanced", None),
            ("balanced", "off")
        );
        assert_eq!(
            resolve_model_route("quick-balanced-think", None),
            ("balanced", "medium")
        );
        assert_eq!(
            resolve_model_route("balanced", Some("low")),
            ("balanced", "low")
        );
        assert_eq!(resolve_model_route("quick-smart", None), ("smart", "off"));
        assert_eq!(resolve_model_route("quick-opus55", None), ("smart", "off"));
        assert_eq!(
            resolve_model_route("quick-smart-think", None),
            ("smart", "high")
        );
        assert_eq!(
            resolve_model_route("quick-smart-think", Some("off")),
            ("smart", "off")
        );
        assert_eq!(
            resolve_model_route("quick-advanced", None),
            ("advanced", "high")
        );
        assert_eq!(
            resolve_model_route("quick-advanced", Some("off")),
            ("advanced", "high")
        );
        assert_eq!(
            resolve_model_route("quick-advanced", Some("max")),
            ("advanced", "max")
        );
    }

    #[test]
    fn parses_json_and_raw_credentials_with_deterministic_outpost() {
        let json_raw = r#"{
            "accessToken": "eyJ.abc.def",
            "refreshToken": "rt_123",
            "clientId": "cid_1",
            "clientSecret": "csec_1",
            "region": "us-west-2",
            "tenantUrl": "https://cell009.dp.appintegrations.us-west-2.prod.plato.ai.aws.dev/",
            "actorArn": "arn:aws:sts::123:assumed-role/r/u",
            "outpostId": "11111111-2222-4333-8444-555555555555",
            "expiresAt": 1900000000,
            "email": "dev@example.com"
        }"#;
        let c = AmazonQuickCredentials::parse(json_raw, None).unwrap();
        assert_eq!(c.access_token, "eyJ.abc.def");
        assert_eq!(c.refresh_token.as_deref(), Some("rt_123"));
        assert_eq!(c.idc_region, "us-west-2");
        assert_eq!(
            c.ws_host.as_deref(),
            Some("cell009.dp.appintegrations.us-west-2.prod.plato.ai.aws.dev")
        );
        assert_eq!(
            c.outpost_id.as_deref(),
            Some("11111111-2222-4333-8444-555555555555")
        );
        assert_eq!(c.expires_at, Some(1_900_000_000));

        // 裸 JWT -> 从 fallback_base_url 提取 ws_host，并派生确定性 UUIDv4 outpost_id
        let r1 = AmazonQuickCredentials::parse(
            "Bearer raw_jwt_token_xyz",
            Some("https://cell002.example.aws.dev/path"),
        )
        .unwrap();
        let r2 = AmazonQuickCredentials::parse(
            "raw_jwt_token_xyz",
            Some("https://cell002.example.aws.dev"),
        )
        .unwrap();
        assert_eq!(r1.access_token, "raw_jwt_token_xyz");
        assert_eq!(r1.ws_host.as_deref(), Some("cell002.example.aws.dev"));
        assert!(
            r1.outpost_id.is_none() && r2.outpost_id.is_none(),
            "未显式提供 outpost_id 时必须保持 None，确保 resolve_outpost_id 可达 pinned_uuid_for_scope"
        );
        assert_eq!(r1.effective_outpost_id(), r2.effective_outpost_id());
        let parsed_uuid = Uuid::parse_str(&r1.effective_outpost_id()).unwrap();
        assert_eq!(parsed_uuid.get_version_num(), 4);

        // 缺少 expires_at 时自动回退解析 access_token 中的 JWT exp；同时 JWT exp 必须优先于陈旧 JSON expires_at
        let jwt_hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let jwt_payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"sub":"u1","exp":4102444800}"#);
        let jwt = format!("{jwt_hdr}.{jwt_payload}.sig");
        let parsed_jwt = AmazonQuickCredentials::parse(
            &json!({"access_token": jwt, "refresh_token": "rt", "expires_at": 1000}).to_string(),
            None,
        )
        .unwrap();
        assert_eq!(
            parsed_jwt.expires_at,
            Some(4_102_444_800),
            "JWT exp 必须优先于陈旧 JSON expires_at"
        );
    }

    #[tokio::test]
    async fn resolve_token_reuses_sqlite_rotated_secret_inside_single_flight_lock() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let pid = "aq-reread-test";

        let fresh_hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let fresh_payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"sub":"u1","exp":4102444800}"#);
        let fresh_jwt = format!("{fresh_hdr}.{fresh_payload}.sig");
        let fresh_json = json!({
            "access_token": fresh_jwt,
            "refresh_token": "rt_new",
            "client_id": "cid",
            "client_secret": "csec",
            "expires_at": 4_102_444_800i64
        })
        .to_string();
        super::super::persist_provider_secret(&secrets, pid, &fresh_json).unwrap();

        // 传入的旧凭证已经过期，但 SQLite 已由其他并发协程轮换完成；锁内重读必须直接复用新令牌而不触发网络刷新
        let stale_creds = AmazonQuickCredentials::parse(
            &json!({
                "access_token": "stale_tok",
                "refresh_token": "rt_old",
                "client_id": "cid",
                "client_secret": "csec",
                "expires_at": 1000i64
            })
            .to_string(),
            None,
        )
        .unwrap();
        let http = reqwest::Client::new();
        let (tok, refreshed) = resolve_token_inner(
            &http,
            "amazon-quick:aq-reread-test",
            &stale_creds,
            Some(pid),
            Some(&secrets),
            300,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(tok, fresh_jwt);
        assert!(!refreshed);

        // 401 强制刷新竞态：若并发协程已把新令牌写入 SQLite 且与 failed_access_token 不同，
        // 必须直接采用 SQLite 新令牌而不烧毁单次 OIDC refresh_token
        evict_cached_token("amazon-quick:aq-reread-test");
        let (adopted, refreshed_forced) = resolve_token_inner(
            &http,
            "amazon-quick:aq-reread-test",
            &stale_creds,
            Some(pid),
            Some(&secrets),
            300,
            true,
            Some("stale_tok"),
        )
        .await
        .unwrap();
        assert_eq!(adopted, fresh_jwt);
        assert!(!refreshed_forced);
    }

    #[test]
    fn amazon_quick_local_resync_guard_blocks_unrelated_accounts() {
        let local = AmazonQuickCredentials::parse(
            r#"{"access_token":"tok_new","email":"alice@example.com"}"#,
            None,
        )
        .unwrap();
        let bob = AmazonQuickCredentials::parse(
            r#"{"access_token":"tok_old","email":"bob@example.com"}"#,
            None,
        )
        .unwrap();
        let alice = AmazonQuickCredentials::parse(
            r#"{"access_token":"tok_old","email":"ALICE@example.com"}"#,
            None,
        )
        .unwrap();
        let unrelated = KeyProvider {
            id: "aq-2".into(),
            name: "Amazon Quick-2".into(),
            website: None,
            base_url: DEFAULT_BASE_URL.into(),
            api_format: ApiFormat::AmazonQuick,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        assert!(!can_resync_local_amazon_quick(&unrelated, &bob, &local));
        assert!(can_resync_local_amazon_quick(&unrelated, &alice, &local));
        let local_prov = KeyProvider {
            name: LOCAL_PROVIDER_NAME.into(),
            ..unrelated
        };
        assert!(!can_resync_local_amazon_quick(&local_prov, &bob, &local));
        let no_email =
            AmazonQuickCredentials::parse(r#"{"access_token":"old_tok"}"#, None).unwrap();
        assert!(can_resync_local_amazon_quick(
            &local_prov,
            &no_email,
            &local
        ));
    }

    #[test]
    fn turn_usage_sums_multiple_events_and_ws_ping_and_fragment_opcode() {
        // 1. 多个 turn_usage 事件按累加而非覆盖统计
        let mut usage = Usage::default();
        let mut measured = false;
        apply_quick_usage(
            &json!({
                "type": "turn_usage",
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 40,
                    "cache_read_tokens": 20,
                    "cache_write_tokens": 10,
                    "reasoning_tokens": 15
                }
            }),
            &mut usage,
            &mut measured,
        );
        apply_quick_usage(
            &json!({
                "type": "turn_usage",
                "usage": {
                    "input_tokens": 50,
                    "output_tokens": 60,
                    "cache_read_tokens": 5,
                    "cache_write_tokens": 2,
                    "reasoning_tokens": 25
                }
            }),
            &mut usage,
            &mut measured,
        );
        assert!(measured);
        assert_eq!(usage.input_tokens, 150);
        assert_eq!(usage.output_tokens, 100);
        assert_eq!(usage.cache_read_tokens, 25);
        assert_eq!(usage.cache_write_tokens, 12);
        assert_eq!(usage.reasoning_tokens, 40);

        // 2. RFC 6455 客户端 Ping 帧（0x89 + mask 位）
        let ping = encode_masked_ws_frame(0x09, b"hb");
        assert_eq!(ping[0], 0x89);
        assert_eq!(ping[1], 0x82);
        let mut buf = ping;
        let (fin, op, payload) = QuickWsClient::try_parse_buffered_ws_frame(&mut buf)
            .unwrap()
            .unwrap();
        assert!(fin);
        assert_eq!(op, 0x09);
        assert_eq!(payload, b"hb");
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn empty_ws_close_returns_502_and_fragmented_text_preserves_opcode() {
        use tokio::net::TcpListener;

        fn server_ws_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0f));
            let len = payload.len();
            if len < 126 {
                out.push(len as u8);
            } else {
                out.push(126);
                out.extend_from_slice(&(len as u16).to_be_bytes());
            }
            out.extend_from_slice(payload);
            out
        }

        async fn handshake(sock: &mut TcpStream) {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 2048];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let head = String::from_utf8_lossy(&buf);
            let key = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| v.trim().to_string())
                })
                .unwrap();
            let accept = ws_accept_for(&key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }

        // 1. 分片 Text 帧（opcode=0x01 fin=0 后接 opcode=0x00 fin=1）必须保留初始 0x01 并解包 JSON
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            handshake(&mut sock).await;
            let json_bytes = br#"{"type":"text_delta","delta":"split-ok"}"#;
            let f1 = server_ws_frame(false, 0x01, &json_bytes[..15]);
            let f2 = server_ws_frame(true, 0x00, &json_bytes[15..]);
            sock.write_all(&f1).await.unwrap();
            sock.write_all(&f2).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        });

        let mut ws = QuickWsClient::connect(
            &addr.to_string(),
            "tok",
            "outpost-1",
            "ws-1",
            "amazon-quick:test",
            false,
        )
        .await
        .unwrap();
        let ev = ws
            .next_event(
                Duration::from_secs(2),
                Instant::now() + Duration::from_secs(2),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev["type"], "text_delta");
        assert_eq!(ev["delta"], "split-ok");
        srv.await.unwrap();

        // 2. 服务端完成握手后直接关闭（零文本、零思考）必须返回 502 错误
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            let (mut sock, _) = listener2.accept().await.unwrap();
            handshake(&mut sock).await;
            let ev1 = encode_eventstream_frame(
                &[(":message-type", "event")],
                br#"{"type":"session_established"}"#,
            );
            let ev2 = encode_eventstream_frame(
                &[(":message-type", "event")],
                br#"{"type":"session_created"}"#,
            );
            sock.write_all(&server_ws_frame(true, 0x02, &ev1))
                .await
                .unwrap();
            sock.write_all(&server_ws_frame(true, 0x02, &ev2))
                .await
                .unwrap();
            // 立即发送 Close 帧（无任何文本/思考事件）
            sock.write_all(&server_ws_frame(true, 0x08, b""))
                .await
                .unwrap();
        });

        let target = super::super::wire::Target {
            name: "aq-empty".into(),
            provider_id: None,
            secrets: None,
            scope_key: None,
            base_url: format!("http://{addr2}"),
            api_key: "bare_tok".into(),
            format: ApiFormat::AmazonQuick,
            auth: aetherhub_store::key_providers::AuthField::AuthToken,
            upstream_model: "quick-balanced".into(),
            extra_headers: Vec::new(),
            claude_oauth: None,
        };
        let req = ChatRequest {
            model: "quick-balanced".into(),
            messages: vec![crate::normalized::Message::text(Role::User, "hi")],
            ..Default::default()
        };
        let mut noop = |_d: Delta| {};
        let err = execute(&target, &req, &mut noop)
            .await
            .expect_err("empty WS close must return 502 error");
        assert_eq!(err.status, 502);
        srv2.await.unwrap();
    }

    #[tokio::test]
    async fn outpost_id_prefers_credential_and_rereads_sqlite_without_refresh_token() {
        // 1. 真实收割的 creds.outpost_id 必须优先于 pinned_uuid_for_scope
        let mut creds = AmazonQuickCredentials::parse(
            r#"{"access_token":"tok_1","outpost_id":"real-outpost-uuid-999"}"#,
            None,
        )
        .unwrap();
        assert_eq!(
            resolve_outpost_id(&creds, "amazon-quick:test-scope"),
            "real-outpost-uuid-999"
        );
        creds.outpost_id = None;
        let fallback = resolve_outpost_id(&creds, "amazon-quick:test-scope");
        assert!(!fallback.is_empty());

        // 2. Windows 候选路径包含 Electron 安装目录
        let win_paths = windows_quickwork_agent_candidates(std::path::Path::new(
            r"C:\Users\alice\AppData\Local",
        ));
        assert!(win_paths.iter().any(|p| {
            let s = p.to_string_lossy();
            s.contains("Programs")
                && s.contains("Amazon Quick")
                && s.ends_with("quickwork-agent.exe")
        }));

        // 3. !can_refresh 且已过期时，若绑定 SQLite 必须先重读最新令牌
        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db);
        let pid = "aq-no-rt-reread";
        let fresh_exp = now_unix_secs() + 3600;
        super::super::persist_provider_secret(
            &secrets,
            pid,
            &json!({
                "access_token": "aq_fresh_from_outpost_resync",
                "expires_at": fresh_exp
            })
            .to_string(),
        )
        .unwrap();

        let expired_creds = AmazonQuickCredentials::parse(
            &json!({
                "access_token": "aq_stale_no_rt",
                "expires_at": 1000
            })
            .to_string(),
            None,
        )
        .unwrap();
        assert!(!expired_creds.can_refresh());
        let http = reqwest::Client::new();
        let (tok, refreshed) = resolve_token_inner(
            &http,
            "amazon-quick:aq-no-rt-reread",
            &expired_creds,
            Some(pid),
            Some(&secrets),
            TOKEN_REFRESH_MARGIN_SECS,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(tok, "aq_fresh_from_outpost_resync");
        assert!(!refreshed);
    }

    #[test]
    fn extract_account_identity_does_not_collide_on_shared_ws_host_and_proxy_auth_decodes_rfc3986()
    {
        // 1. 两个没有 email / actor_arn / JWT sub 的账号共用默认 ws_host 时必须返回 None，避免错误合并
        assert_eq!(
            extract_account_identity(r#"{"access_token":"opaque_tok_a"}"#),
            None
        );
        assert_eq!(
            extract_account_identity(r#"{"access_token":"opaque_tok_b"}"#),
            None
        );
        assert_eq!(
            extract_account_identity(r#"{"access_token":"opaque_tok_a","email":"a@example.com"}"#),
            Some("a@example.com".to_string())
        );

        // 2. JSON 省略 outpost_id 时 parse() 保持 None（确保 pinned_uuid_for_scope 可达）
        let no_oid = AmazonQuickCredentials::parse(r#"{"access_token":"tok_abc"}"#, None).unwrap();
        assert!(no_oid.outpost_id.is_none());
        assert!(!no_oid.effective_outpost_id().is_empty());

        // 3. RFC 3986 代理账号密码百分号解码（含 @ : / + % 及 UTF-8）
        let (auth, hp) =
            parse_proxy_authority("user%40corp.io:p%3As%2Fw%2B1%2520%E4%B8%AD@proxy.local:8080");
        assert_eq!(hp, "proxy.local:8080");
        assert_eq!(
            auth,
            Some(("user@corp.io".to_string(), "p:s/w+1%20中".to_string()))
        );
        // 非法百分号序列原样保留，不把 '+' 转为空格
        assert_eq!(percent_decode_component("a+b%ZZ%2"), "a+b%ZZ%2");
    }

    #[test]
    fn amazon_quick_validates_idc_region_and_versioned_cache_hash() {
        assert!(is_valid_aws_region("us-east-1"));
        assert!(is_valid_aws_region("ap-northeast-1"));
        assert!(!is_valid_aws_region(""));
        assert!(!is_valid_aws_region("-us-east-1"));
        assert!(!is_valid_aws_region("us-east-1.evil.com"));
        assert!(!is_valid_aws_region("us-east-1\r\nHost: evil"));

        let c1 = AmazonQuickCredentials::parse(
            r#"{"access_token":"tok_1","refresh_token":"rt_1","expires_at":4102444800}"#,
            None,
        )
        .unwrap();
        let c2 = AmazonQuickCredentials::parse(
            r#"{"access_token":"tok_2","refresh_token":"rt_2","expires_at":4102444800}"#,
            None,
        )
        .unwrap();
        assert_ne!(creds_version_hash(&c1), creds_version_hash(&c2));
    }
}
