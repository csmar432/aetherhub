//! 本机 Grok Bot 反代原生通道（`grokbot/`）。
//!
//! 协议源自 `csmar432/grokbot2api`（Sand 0.70.x `aiserver.v1.GrokBotService`）：
//! - 复用本机已导入的 Cursor / Grok Build 账号池（`access_token` + `machine_id`），无需单独运行 Node 服务；
//! - 内置 Opus 5.5 系统提示词三档保真引擎（`native` / `passthrough` / `strip`，支持 `x-grok-system-mode` 覆盖）；
//! - 走网关统一的 `RelayLane` 号池接力与出站代理，支持并发多号轮换、单号冷却与跨通道自动容灾。

use crate::channel::{Capability, ChannelGate};
use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{BoxFuture, Credential, RelayLane};
use crate::normalized::{ChatRequest, Completion, Delta, FinishReason, Role, Usage};
use crate::outbound;
use crate::upstream::{DeltaSink, Upstream};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
const POLL_DEADLINE: Duration = Duration::from_secs(600);
const SILENCE_COMPLETE_SECS: u64 = 8;

pub const ROUTE_PREFIXES: &[&str] = &["grokbot/", "gb/"];

const DEFAULT_BACKEND: &str = "https://api2.cursor.sh";

fn sand_os_and_ua(target_os: &str) -> (&'static str, &'static str) {
    match target_os {
        "macos" => (
            "darwin",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Sand/0.70.2 Safari/537.36",
        ),
        "linux" => (
            "linux",
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Sand/0.70.2 Safari/537.36",
        ),
        _ => (
            "win32",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Sand/0.70.2 Safari/537.36",
        ),
    }
}

/// Grok Bot 反代对外暴露的模型清单（支持同名模型参与统一单 Key 优先级路由）。
pub const GROKBOT_MODELS: &[&str] = &["claude-opus-5-5", "grok-bot-new", "opus", "claude-opus-4-6"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptMode {
    /// 默认：保留调用方 system 与完整多轮历史，仅剔除 IDE 噪声标签（`<system-reminder>` 等）。
    Native,
    /// 原样透传全部 system 与历史。
    Passthrough,
    /// 静默剥离所有 system，只保留对话。
    Strip,
}

impl PromptMode {
    pub fn from_headers(headers: &HashMap<String, String>) -> Self {
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("x-grok-system-mode") {
                return match v.trim().to_ascii_lowercase().as_str() {
                    "passthrough" => Self::Passthrough,
                    "strip" => Self::Strip,
                    _ => Self::Native,
                };
            }
        }
        Self::Native
    }
}

/// 剔除 IDE Harness 注入的噪声标签（`<system-reminder>` / `<system-ping>`）。
pub fn strip_harness_tags(input: &str) -> String {
    let mut out = input.to_string();
    for tag in ["system-reminder", "system-ping"] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        loop {
            let lower = out.to_ascii_lowercase();
            let Some(start) = lower.find(&open) else {
                break;
            };
            let after_open = start + open.len();
            if let Some(rel_end) = lower[after_open..].find(&close) {
                let end = after_open + rel_end + close.len();
                out.replace_range(start..end, "");
            } else {
                out.truncate(start);
                break;
            }
        }
    }
    out.trim().to_string()
}

fn is_env_noise(text: &str) -> bool {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("workspace is")
        || lower.starts_with("current runtime context")
        || lower.starts_with("runtime-context snapshot")
        || trimmed.starts_with("工作区")
    {
        return true;
    }
    trimmed.len() < 320
        && (lower.contains("write is allowed")
            || lower.contains("write is not allowed")
            || lower.contains("approvals on")
            || lower.contains("approvals off"))
}

/// 将标准 `ChatRequest` 渲染为发往 Grok Bot 沙盒的高保真提示词。
pub fn render_prompt(request: &ChatRequest, mode: PromptMode) -> String {
    let mut sys_blocks: Vec<String> = Vec::new();
    let mut turns: Vec<String> = Vec::new();
    for msg in &request.messages {
        if msg.role == Role::System {
            if mode == PromptMode::Strip {
                continue;
            }
            let cleaned = match mode {
                PromptMode::Passthrough => msg.text.trim().to_string(),
                PromptMode::Native => strip_harness_tags(&msg.text),
                PromptMode::Strip => String::new(),
            };
            if !cleaned.is_empty() && (mode == PromptMode::Passthrough || !is_env_noise(&cleaned)) {
                sys_blocks.push(cleaned);
            }
            continue;
        }
        let role_label = match msg.role {
            Role::System => "System",
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::Tool => "ToolResult",
        };
        let mut parts: Vec<String> = Vec::new();
        if !msg.text.trim().is_empty() {
            let cleaned = match mode {
                PromptMode::Passthrough => msg.text.clone(),
                PromptMode::Native | PromptMode::Strip => strip_harness_tags(&msg.text),
            };
            if !cleaned.is_empty() && (mode == PromptMode::Passthrough || !is_env_noise(&cleaned)) {
                parts.push(cleaned);
            }
        }
        for tc in &msg.tool_calls {
            parts.push(format!(
                "[ToolCall {} ({}): {}]",
                tc.name, tc.id, tc.arguments
            ));
        }
        for tr in &msg.tool_results {
            parts.push(format!("[ToolResult ({}): {}]", tr.tool_call_id, tr.text));
        }
        if !parts.is_empty() {
            turns.push(format!("{role_label}:\n{}", parts.join("\n")));
        }
    }

    let mut sections: Vec<String> = Vec::new();
    if !sys_blocks.is_empty() {
        sections.push(format!(
            "[System Instructions]\n{}",
            sys_blocks.join("\n\n")
        ));
    }
    if turns.len() == 1 && sections.is_empty() {
        // 单轮纯用户消息，直接去掉 "User:\n" 前缀保持最自然。
        if let Some(body) = turns[0].strip_prefix("User:\n") {
            return body.to_string();
        }
    }
    if !turns.is_empty() {
        sections.push(turns.join("\n\n"));
    }
    sections.join("\n\n---\n\n")
}

// ---------- 轻量 Protobuf 编解码（与 grokbot2api/src/proto.mjs 字节级对齐） ----------

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn pb_str(field: u32, s: &str, out: &mut Vec<u8>) {
    encode_varint(((field as u64) << 3) | 2, out);
    encode_varint(s.len() as u64, out);
    out.extend_from_slice(s.as_bytes());
}

fn pb_num(field: u32, v: u64, out: &mut Vec<u8>) {
    encode_varint((field as u64) << 3, out);
    encode_varint(v, out);
}

#[derive(Debug, Clone)]
struct PbField {
    field: u32,
    varint: Option<u64>,
    bytes: Option<Vec<u8>>,
}

impl PbField {
    fn as_str(&self) -> Option<&str> {
        self.bytes
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
    }
}

fn decode_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() && shift < 64 {
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(val);
        }
        shift += 7;
    }
    None
}

fn decode_pb(buf: &[u8]) -> Vec<PbField> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let Some(tag) = decode_varint(buf, &mut pos) else {
            break;
        };
        let field = (tag >> 3) as u32;
        let wt = (tag & 7) as u8;
        match wt {
            0 => {
                let Some(v) = decode_varint(buf, &mut pos) else {
                    break;
                };
                out.push(PbField {
                    field,
                    varint: Some(v),
                    bytes: None,
                });
            }
            1 => {
                if pos + 8 > buf.len() {
                    break;
                }
                pos += 8;
            }
            2 => {
                let Some(len) = decode_varint(buf, &mut pos) else {
                    break;
                };
                let len = len as usize;
                if pos + len > buf.len() {
                    break;
                }
                let slice = buf[pos..pos + len].to_vec();
                pos += len;
                out.push(PbField {
                    field,
                    varint: None,
                    bytes: Some(slice),
                });
            }
            5 => {
                if pos + 4 > buf.len() {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }
    out
}

// ---------- Gate & Upstream ----------

pub struct GrokBotGate {
    lane: Arc<RelayLane>,
}

impl GrokBotGate {
    pub fn new(lane: Arc<RelayLane>) -> Self {
        Self { lane }
    }
}

impl ChannelGate for GrokBotGate {
    fn ready(&self) -> bool {
        self.lane.has_candidates()
    }

    fn owns(&self, cap: Capability, base_model: &str) -> bool {
        if cap != Capability::Chat {
            return false;
        }
        let m = base_model.trim();
        GROKBOT_MODELS.iter().any(|k| k.eq_ignore_ascii_case(m))
    }

    fn models(&self, cap: Capability) -> Vec<String> {
        if cap != Capability::Chat {
            return Vec::new();
        }
        GROKBOT_MODELS.iter().map(|s| (*s).to_string()).collect()
    }
}

pub struct GrokBotUpstream {
    backend: String,
    /// 按账号 label 缓存默认 `legacyAgentId`，避免每轮都多打一次 `ListGrokBotAgents`。
    agent_cache: Mutex<HashMap<String, String>>,
}

impl Default for GrokBotUpstream {
    fn default() -> Self {
        Self::new(DEFAULT_BACKEND)
    }
}

impl GrokBotUpstream {
    pub fn new(backend: impl Into<String>) -> Self {
        Self {
            backend: backend.into().trim_end_matches('/').to_string(),
            agent_cache: Mutex::new(HashMap::new()),
        }
    }

    fn build_headers(cred: &Credential, content_type: &str) -> Result<HeaderMap, UpstreamError> {
        let mut h = HeaderMap::new();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let (client_os, sand_ua) = sand_os_and_ua(std::env::consts::OS);
        let pairs = [
            ("authorization", format!("Bearer {}", cred.access_token)),
            ("user-agent", sand_ua.to_string()),
            ("connect-protocol-version", "1".to_string()),
            ("connect-timeout-ms", "20000".to_string()),
            ("content-type", content_type.to_string()),
            ("accept-encoding", "identity".to_string()),
            ("x-cursor-checksum", cred.identity.checksum(now_ms)),
            ("x-cursor-client-os", client_os.to_string()),
            ("x-cursor-client-source", "sand-desktop".to_string()),
            ("x-cursor-client-type", "sand".to_string()),
            ("x-cursor-client-version", "0.70.2".to_string()),
            ("x-ghost-mode", "true".to_string()),
            ("x-sand-box-namespace", "prod".to_string()),
            ("x-request-id", Uuid::new_v4().to_string()),
        ];
        for (k, v) in pairs {
            if let (Ok(name), Ok(val)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(&v),
            ) {
                h.insert(name, val);
            }
        }
        Ok(h)
    }

    fn map_http_error(status: u16, body: &str) -> UpstreamError {
        let lower = body.to_ascii_lowercase();
        let kind = match status {
            401 => UpstreamKind::Auth,
            // 403 / permission_denied 映射为 Forbidden，避免触发 RelayLane 驱逐正常 Cursor 会话缓存。
            403 => UpstreamKind::Forbidden,
            429 => UpstreamKind::RateLimit,
            402 => UpstreamKind::Quota,
            _ if lower.contains("resource_exhausted") || lower.contains("usage limit") => {
                UpstreamKind::Quota
            }
            408 | 504 => UpstreamKind::Timeout,
            400 => UpstreamKind::BadRequest,
            _ => UpstreamKind::Upstream,
        };
        let snippet: String = body.chars().take(240).collect();
        UpstreamError::new(
            kind,
            status,
            format!("GrokBot 上游返回 {status}: {snippet}"),
        )
    }

    fn evict_agent(&self, label: &str) {
        self.agent_cache.lock().expect("agent cache").remove(label);
    }

    async fn ensure_agent(
        &self,
        client: &reqwest::Client,
        cred: &Credential,
    ) -> Result<String, UpstreamError> {
        if let Some(cached) = self
            .agent_cache
            .lock()
            .expect("agent cache")
            .get(&cred.label)
            .cloned()
        {
            return Ok(cached);
        }
        let url = format!(
            "{}/aiserver.v1.GrokBotService/ListGrokBotAgents",
            self.backend
        );
        let resp = client
            .post(&url)
            .timeout(REQUEST_TIMEOUT)
            .headers(Self::build_headers(cred, "application/json")?)
            .body("{}")
            .send()
            .await
            .map_err(|e| {
                let kind = if e.is_timeout() {
                    UpstreamKind::Timeout
                } else {
                    UpstreamKind::Upstream
                };
                UpstreamError::new(
                    kind,
                    if e.is_timeout() { 504 } else { 502 },
                    format!("ListGrokBotAgents 网络错误: {e}"),
                )
            })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status != 200 {
            return Err(Self::map_http_error(status, &text));
        }
        let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let agents = val.get("agents").and_then(Value::as_array);
        let found = agents.and_then(|arr| {
            arr.iter()
                .find(|a| {
                    a.get("kind").and_then(Value::as_str) == Some("GROK_BOT_AGENT_KIND_AGENT")
                        && a.get("name").and_then(Value::as_str) == Some("Grok Bot")
                })
                .or_else(|| {
                    arr.iter().find(|a| {
                        a.get("kind").and_then(Value::as_str) == Some("GROK_BOT_AGENT_KIND_AGENT")
                    })
                })
                .and_then(|a| a.get("legacyAgentId").and_then(Value::as_str))
                .map(str::to_string)
        });
        let agent_id = match found {
            Some(id) if !id.is_empty() => id,
            _ => {
                // 自动创建一个默认 Agent
                let create_url = format!(
                    "{}/aiserver.v1.GrokBotService/CreateGrokBotTemporalAgent",
                    self.backend
                );
                let create_body = json!({
                    "name": "Grok Bot",
                    "title": "Grok Bot",
                    "introductionSuppressed": true,
                    "createdAutomatically": true,
                })
                .to_string();
                let c_resp = client
                    .post(&create_url)
                    .timeout(REQUEST_TIMEOUT)
                    .headers(Self::build_headers(cred, "application/json")?)
                    .body(create_body)
                    .send()
                    .await
                    .map_err(|e| {
                        let kind = if e.is_timeout() {
                            UpstreamKind::Timeout
                        } else {
                            UpstreamKind::Upstream
                        };
                        UpstreamError::new(
                            kind,
                            if e.is_timeout() { 504 } else { 502 },
                            format!("CreateGrokBotTemporalAgent 网络错误: {e}"),
                        )
                    })?;
                let c_status = c_resp.status().as_u16();
                let c_text = c_resp.text().await.unwrap_or_default();
                if c_status != 200 {
                    return Err(Self::map_http_error(c_status, &c_text));
                }
                let cj: Value = serde_json::from_str(&c_text).unwrap_or(Value::Null);
                cj.pointer("/agent/legacyAgentId")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        UpstreamError::new(
                            UpstreamKind::Upstream,
                            502,
                            "GrokBot 未返回有效的 legacyAgentId",
                        )
                    })?
            }
        };
        self.agent_cache
            .lock()
            .expect("agent cache")
            .insert(cred.label.clone(), agent_id.clone());
        Ok(agent_id)
    }

    async fn send_message(
        &self,
        client: &reqwest::Client,
        cred: &Credential,
        agent_id: &str,
        text: &str,
    ) -> Result<(), UpstreamError> {
        let url = format!(
            "{}/aiserver.v1.GrokBotService/SendGrokBotUserMessage",
            self.backend
        );
        let retry_delays_ms = [800u64, 1200, 1600, 2000, 2500];
        for attempt in 0..8usize {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let trace = format!(
                "00-{}-{}-01",
                Uuid::new_v4().simple(),
                &Uuid::new_v4().simple().to_string()[..16]
            );
            let rich = json!({
                "type": "doc",
                "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": text }] }]
            })
            .to_string();
            let mut body = Vec::with_capacity(text.len() + 256);
            pb_str(1, agent_id, &mut body);
            pb_str(2, &Uuid::new_v4().to_string(), &mut body);
            pb_str(3, text, &mut body);
            pb_num(4, now_ms, &mut body);
            pb_str(5, &rich, &mut body);
            pb_str(10, &trace, &mut body);
            pb_num(11, now_ms.saturating_sub(24), &mut body);
            pb_num(13, 1, &mut body);
            pb_str(16, &cred.identity.machine_id, &mut body);

            let resp = client
                .post(&url)
                .timeout(REQUEST_TIMEOUT)
                .headers(Self::build_headers(cred, "application/proto")?)
                .body(body)
                .send()
                .await
                .map_err(|e| {
                    let kind = if e.is_timeout() {
                        UpstreamKind::Timeout
                    } else {
                        UpstreamKind::Upstream
                    };
                    UpstreamError::new(
                        kind,
                        if e.is_timeout() { 504 } else { 502 },
                        format!("SendGrokBotUserMessage 网络错误: {e}"),
                    )
                })?;
            let status = resp.status().as_u16();
            let bytes = resp.bytes().await.unwrap_or_default();
            if status != 200 {
                if matches!(status, 403 | 404) {
                    self.evict_agent(&cred.label);
                }
                let text = String::from_utf8_lossy(&bytes);
                return Err(Self::map_http_error(status, &text));
            }
            let fields = decode_pb(&bytes);
            let dispatched = fields.iter().any(|f| f.field == 1 && f.varint == Some(1));
            let err_strings: Vec<&str> = fields
                .iter()
                .filter(|f| f.field >= 4)
                .filter_map(|f| f.as_str())
                .filter(|s| !s.trim().is_empty())
                .collect();
            let unavailable = err_strings
                .iter()
                .any(|s| s.to_ascii_lowercase().contains("unavailable"));
            if dispatched {
                return Ok(());
            }
            if !unavailable {
                if err_strings.is_empty() {
                    return Ok(());
                }
                self.evict_agent(&cred.label);
                let detail: String = err_strings.join("; ").chars().take(240).collect();
                let lower = detail.to_ascii_lowercase();
                let kind = if lower.contains("limit") || lower.contains("exhausted") {
                    UpstreamKind::Quota
                } else if lower.contains("permission") || lower.contains("denied") {
                    UpstreamKind::Forbidden
                } else {
                    UpstreamKind::Upstream
                };
                return Err(UpstreamError::new(
                    kind,
                    502,
                    format!("SendGrokBotUserMessage 发送失败: {detail}"),
                ));
            }
            let delay = retry_delays_ms[attempt.min(retry_delays_ms.len() - 1)];
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        self.evict_agent(&cred.label);
        Err(UpstreamError::new(
            UpstreamKind::Upstream,
            503,
            "GrokBot Agent 冷启动超时（agent-unavailable）",
        ))
    }

    async fn list_entries(
        &self,
        client: &reqwest::Client,
        cred: &Credential,
        agent_id: &str,
    ) -> Result<(Vec<Value>, u64), UpstreamError> {
        let url = format!(
            "{}/aiserver.v1.GrokBotService/ListGrokBotTranscriptEntries",
            self.backend
        );
        let mut body = Vec::with_capacity(64);
        pb_str(1, agent_id, &mut body);
        pb_num(4, 0, &mut body);
        let resp = client
            .post(&url)
            .timeout(REQUEST_TIMEOUT)
            .headers(Self::build_headers(cred, "application/proto")?)
            .body(body)
            .send()
            .await
            .map_err(|e| {
                let kind = if e.is_timeout() {
                    UpstreamKind::Timeout
                } else {
                    UpstreamKind::Upstream
                };
                UpstreamError::new(
                    kind,
                    if e.is_timeout() { 504 } else { 502 },
                    format!("ListGrokBotTranscriptEntries 网络错误: {e}"),
                )
            })?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.unwrap_or_default();
        if status != 200 {
            if matches!(status, 403 | 404) {
                self.evict_agent(&cred.label);
            }
            let text = String::from_utf8_lossy(&bytes);
            return Err(Self::map_http_error(status, &text));
        }
        let fields = decode_pb(&bytes);
        let generation = fields
            .iter()
            .find(|f| f.field == 2)
            .and_then(|f| f.varint)
            .unwrap_or(0);
        let mut entries = Vec::new();
        for f in &fields {
            if let Some(s) = f.as_str() {
                if let Ok(v) = serde_json::from_str::<Value>(s) {
                    if v.get("kind").is_some() {
                        entries.push(v);
                        continue;
                    }
                }
            }
            if let Some(raw) = &f.bytes {
                for inner in decode_pb(raw) {
                    if let Some(s) = inner.as_str() {
                        if let Ok(v) = serde_json::from_str::<Value>(s) {
                            if v.get("kind").is_some() {
                                entries.push(v);
                            }
                        }
                    }
                }
            }
        }
        Ok((entries, generation))
    }
}

impl Upstream for GrokBotUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(async move {
            let started = Instant::now();
            let scope_key = format!("cursor:{}", credential.label.trim().to_ascii_lowercase());
            let client = outbound::http_client_for_account(&scope_key);
            let mode = PromptMode::from_headers(&request.client_headers);
            let prompt = render_prompt(request, mode);
            let agent_id = self.ensure_agent(&client, credential).await?;

            let send_started_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            if let Err(err) = self
                .send_message(&client, credential, &agent_id, &prompt)
                .await
            {
                self.evict_agent(&credential.label);
                return Err(err);
            }

            let deadline = Instant::now() + POLL_DEADLINE;
            let mut seen_ids: HashMap<String, String> = HashMap::new();
            let mut emitted_text = String::new();
            let mut ttft_ms: Option<u64> = None;
            let mut last_change = Instant::now();
            let mut last_gen: Option<u64> = None;
            let mut consecutive_errors: u32 = 0;

            while Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(1600)).await;
                let (entries, gen) = match self.list_entries(&client, credential, &agent_id).await {
                    Ok(v) => {
                        consecutive_errors = 0;
                        v
                    }
                    Err(e) => {
                        if matches!(
                            e.kind,
                            UpstreamKind::Auth
                                | UpstreamKind::Quota
                                | UpstreamKind::Forbidden
                                | UpstreamKind::RateLimit
                        ) {
                            return Err(e);
                        }
                        consecutive_errors += 1;
                        if consecutive_errors >= 3 {
                            return Err(e);
                        }
                        continue;
                    }
                };
                if last_gen != Some(gen) {
                    last_gen = Some(gen);
                    last_change = Instant::now();
                }
                for entry in entries {
                    if entry.get("kind").and_then(Value::as_str) != Some("send-message") {
                        continue;
                    }
                    let id = entry.get("id").and_then(Value::as_str).unwrap_or("");
                    if id.starts_with("tb") {
                        continue;
                    }
                    let ts = entry
                        .get("timestampMs")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if ts > 0 && ts + 3000 < send_started_ms {
                        continue;
                    }
                    let msg_text = entry
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if msg_text.is_empty() {
                        continue;
                    }
                    let key = if id.is_empty() {
                        format!("ts-{ts}")
                    } else {
                        id.to_string()
                    };
                    let prev = seen_ids.get(&key).cloned().unwrap_or_default();
                    if msg_text != prev {
                        let delta_chunk = if prev.is_empty() {
                            if emitted_text.is_empty() {
                                msg_text.to_string()
                            } else {
                                format!("\n\n{msg_text}")
                            }
                        } else if let Some(rest) = msg_text.strip_prefix(&prev) {
                            rest.to_string()
                        } else {
                            // 非前缀变动时按公共字符前缀 diff，避免整段重复输出。
                            let common = prev
                                .char_indices()
                                .zip(msg_text.char_indices())
                                .take_while(|((_, a), (_, b))| a == b)
                                .last()
                                .map(|((_, a), (bi, _))| bi + a.len_utf8())
                                .unwrap_or(0);
                            msg_text[common..].to_string()
                        };
                        if !delta_chunk.is_empty() {
                            if ttft_ms.is_none() {
                                ttft_ms = Some(started.elapsed().as_millis() as u64);
                            }
                            emitted_text.push_str(&delta_chunk);
                            on_delta(Delta::Text(delta_chunk));
                        }
                        seen_ids.insert(key, msg_text.to_string());
                        last_change = Instant::now();
                    }
                }
                // 已收到回复且静默超过 8 秒，判定本轮回答完成（放宽阈值防止长思考中途截断）。
                if !emitted_text.is_empty()
                    && last_change.elapsed() >= Duration::from_secs(SILENCE_COMPLETE_SECS)
                {
                    break;
                }
            }

            if emitted_text.is_empty() {
                return Err(UpstreamError::new(
                    UpstreamKind::Timeout,
                    504,
                    "GrokBot 在超时时间内未返回回复内容",
                ));
            }
            let input_tokens = crate::normalized::estimate_tokens(&prompt);
            let output_tokens = crate::normalized::estimate_tokens(&emitted_text);
            Ok(Completion {
                text: emitted_text,
                thinking: String::new(),
                thinking_signature: None,
                redacted_thinking: None,
                tool_calls: Vec::new(),
                finish_reason: FinishReason::Stop,
                usage: Usage {
                    input_tokens,
                    output_tokens,
                    ..Usage::default()
                },
                usage_measured: false,
                routed_model: Some("grok-bot".to_string()),
                ttft_ms,
                turn_ms: started.elapsed().as_millis() as u64,
                raw_response: None,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_harness_tags_removes_reminders_only() {
        let raw =
            "Hello <system-reminder>noise</system-reminder> World <system-ping>p</system-ping>!";
        assert_eq!(strip_harness_tags(raw), "Hello  World !");
    }

    #[test]
    fn protobuf_roundtrip_encodes_string_and_varint() {
        let mut buf = Vec::new();
        pb_str(1, "agent-123", &mut buf);
        pb_num(4, 1700000000, &mut buf);
        let decoded = decode_pb(&buf);
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].field, 1);
        assert_eq!(decoded[0].as_str(), Some("agent-123"));
        assert_eq!(decoded[1].field, 4);
        assert_eq!(decoded[1].varint, Some(1700000000));
    }

    #[test]
    fn sand_os_and_ua_are_consistent_across_platforms() {
        let (mac_os, mac_ua) = sand_os_and_ua("macos");
        assert_eq!(mac_os, "darwin");
        assert!(mac_ua.contains("Macintosh; Intel Mac OS X 10_15_7"));

        let (win_os, win_ua) = sand_os_and_ua("windows");
        assert_eq!(win_os, "win32");
        assert!(win_ua.contains("Windows NT 10.0; Win64; x64"));

        let (lin_os, lin_ua) = sand_os_and_ua("linux");
        assert_eq!(lin_os, "linux");
        assert!(lin_ua.contains("X11; Linux x86_64"));
    }

    #[test]
    fn build_headers_uses_live_checksum_and_aligned_os_ua() {
        let mid = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
        let cred = Credential {
            label: "alice@example.com".into(),
            access_token: "tok_test".into(),
            identity: crate::identity::DeviceIdentity::pinned("tok_test", mid),
        };
        let hdrs = GrokBotUpstream::build_headers(&cred, "application/proto").unwrap();
        let checksum = hdrs.get("x-cursor-checksum").unwrap().to_str().unwrap();
        assert!(
            checksum.ends_with(mid),
            "checksum must end with pinned machine_id: {checksum}"
        );
        assert_eq!(checksum.len(), 8 + mid.len());
        assert!(
            !checksum.starts_with("8qKkwpnP"),
            "x-cursor-checksum 不得再使用写死的静态前缀 8qKkwpnP"
        );
        let os_hdr = hdrs.get("x-cursor-client-os").unwrap().to_str().unwrap();
        let ua_hdr = hdrs.get("user-agent").unwrap().to_str().unwrap();
        let (expected_os, expected_ua) = sand_os_and_ua(std::env::consts::OS);
        assert_eq!(os_hdr, expected_os);
        assert_eq!(ua_hdr, expected_ua);
    }
}
