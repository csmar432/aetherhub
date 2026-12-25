//! 入站协议与上游之间的中间表示。
//!
//! 移植自 `gateway/src/normalized.ts`，按本地网关裁剪：不做 N×M 的协议直转，OpenAI / Anthropic
//! 两种入站方言都先变成这一份，再喂给 Cursor 的 Stream。形状按 Anthropic Messages 建模——它有
//! 明确的内容块、tool_use / tool_result 配对、独立的 thinking，表达力最强，往 OpenAI 降级无损；
//! 反过来以 OpenAI Chat 为中心会丢掉 thinking 和多块结构，丢了就补不回来。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// 内联或远程媒体（图片 / PDF 文档）。
///
/// - 内联字节：`data` 存纯 base64（不含 `data:` 前缀），`mime_type` 如 `image/png`、`application/pdf`。
/// - 远程链接：`data` 存原始 `http://` / `https://` URL（`:` 不在 base64 字母表内，天然无歧义），
///   由 [`ImageInput::as_remote_url`] 识别；原生支持 URL 的上游直接透传，只收字节的上游经
///   [`ImageInput::fetch_remote_as_base64`] 安全拉取（SSRF 防护 + 10MB / 10s 上限）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImageInput {
    /// base64（不含 data URL 前缀），或 `http://` / `https://` 远程链接。
    pub data: String,
    pub mime_type: String,
}

impl ImageInput {
    /// 远程媒体拉取体积上限（10 MiB）。
    pub const REMOTE_URL_MAX_BYTES: usize = 10 * 1024 * 1024;

    /// 若 `data` 存的是 `http://` 或 `https://` 远程链接，返回去掉首尾空白后的 URL。
    pub fn as_remote_url(&self) -> Option<&str> {
        let trimmed = self.data.trim();
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            Some(trimmed)
        } else {
            None
        }
    }

    /// 是否为 PDF 文档（按 `mime_type` 或远程 URL 后缀识别）。
    pub fn is_pdf(&self) -> bool {
        if self
            .mime_type
            .trim()
            .eq_ignore_ascii_case("application/pdf")
        {
            return true;
        }
        self.as_remote_url().is_some_and(url_looks_like_pdf)
    }

    /// 图片缺省 MIME 兜底（空串回退 `image/png`）。
    pub fn effective_image_mime(&self) -> &str {
        let m = self.mime_type.trim();
        if m.is_empty() {
            "image/png"
        } else {
            m
        }
    }

    /// 将远程 `http(s)://` 媒体拉取为内联 base64；已是内联 base64 时原样克隆返回。
    ///
    /// 安全约束：
    /// - 阻断回环、RFC1918 私网、链路本地（`169.254.0.0/16` / `fe80::/10`）、CGNAT、ULA 等非公网地址；
    /// - 总超时 10 秒，响应体上限 10 MiB；失败或超限返回 `None`，由上游静默跳过。
    pub async fn fetch_remote_as_base64(&self) -> Option<ImageInput> {
        let Some(raw_url) = self.as_remote_url() else {
            return Some(self.clone());
        };
        let parsed = reqwest::Url::parse(raw_url).ok()?;
        match parsed.scheme() {
            "http" | "https" => {}
            _ => return None,
        }
        if !validate_public_media_url(&parsed).await {
            tracing::warn!(url = raw_url, "跳过非公网或不可解析的远程媒体链接");
            return None;
        }
        let client = crate::outbound::media_http_client().ok()?;
        let fetched = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let mut resp = client
                .get(parsed.clone())
                .timeout(std::time::Duration::from_secs(10))
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            if !validate_public_media_url(resp.url()).await {
                return None;
            }
            if resp
                .content_length()
                .is_some_and(|len| len > Self::REMOTE_URL_MAX_BYTES as u64)
            {
                return None;
            }
            let header_mime = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|ct| ct.split(';').next())
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());

            let mut bytes = Vec::new();
            while let Some(chunk) = resp.chunk().await.ok()? {
                if bytes.len().saturating_add(chunk.len()) > Self::REMOTE_URL_MAX_BYTES {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
            if bytes.is_empty() {
                return None;
            }
            let mime_type = header_mime
                .filter(|m| m.starts_with("image/") || m == "application/pdf")
                .or_else(|| {
                    let existing = self.mime_type.trim();
                    (!existing.is_empty()
                        && (existing.starts_with("image/")
                            || existing.eq_ignore_ascii_case("application/pdf")))
                    .then(|| existing.to_ascii_lowercase())
                })
                .unwrap_or_else(|| infer_media_mime_from_url(resp.url().as_str()).to_string());
            use base64::Engine;
            Some(ImageInput {
                data: base64::engine::general_purpose::STANDARD.encode(&bytes),
                mime_type,
            })
        })
        .await;
        fetched.ok().flatten()
    }
}

fn url_looks_like_pdf(raw_url: &str) -> bool {
    let path = raw_url
        .split(['?', '#'])
        .next()
        .unwrap_or(raw_url)
        .to_ascii_lowercase();
    path.ends_with(".pdf")
}

fn infer_media_mime_from_url(raw_url: &str) -> &'static str {
    let path = raw_url
        .split(['?', '#'])
        .next()
        .unwrap_or(raw_url)
        .to_ascii_lowercase();
    if path.ends_with(".pdf") {
        "application/pdf"
    } else if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        "image/jpeg"
    } else if path.ends_with(".webp") {
        "image/webp"
    } else if path.ends_with(".gif") {
        "image/gif"
    } else {
        "image/png"
    }
}

/// 判断 IP 是否属于可安全访问的公网单播地址（阻断回环、RFC1918、链路本地、CGNAT、ULA 等 SSRF 目标）。
pub fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
            {
                return false;
            }
            // 0.0.0.0/8 ("this" network)
            if o[0] == 0 {
                return false;
            }
            // 100.64.0.0/10 (Carrier-Grade NAT / Tailscale / Alibaba Cloud metadata)
            if o[0] == 100 && (o[1] & 0b1100_0000) == 64 {
                return false;
            }
            // 192.0.0.0/24 (IETF Protocol Assignments)
            if o[0] == 192 && o[1] == 0 && o[2] == 0 {
                return false;
            }
            // 198.18.0.0/15 (Benchmarking)
            if o[0] == 198 && (o[1] == 18 || o[1] == 19) {
                return false;
            }
            // 240.0.0.0/4 (Reserved for future use)
            if o[0] >= 240 {
                return false;
            }
            true
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ip(std::net::IpAddr::V4(mapped));
            }
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            let seg0 = v6.segments()[0];
            // fc00::/7 Unique Local Address (ULA)
            if (seg0 & 0xfe00) == 0xfc00 {
                return false;
            }
            // fe80::/10 Link-Local unicast
            if (seg0 & 0xffc0) == 0xfe80 {
                return false;
            }
            // 2001:db8::/32 Documentation
            if seg0 == 0x2001 && v6.segments()[1] == 0x0db8 {
                return false;
            }
            true
        }
    }
}

fn is_forbidden_hostname(host: &str) -> bool {
    let lower = host
        .trim()
        .trim_matches(['[', ']'])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
        || lower == "metadata.google.internal"
}

async fn validate_public_media_url(url: &reqwest::Url) -> bool {
    match url.scheme() {
        "http" | "https" => {}
        _ => return false,
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    if is_forbidden_hostname(host) {
        return false;
    }
    let clean_host = host.trim_matches(['[', ']']);
    if let Ok(ip) = clean_host.parse::<std::net::IpAddr>() {
        return is_public_ip(ip);
    }
    if crate::outbound::current_proxy().is_some() {
        // 走外部代理时由代理解析公网域名，字面私网 IP 与内网后缀已在上方拦截。
        return true;
    }
    let port = url.port_or_known_default().unwrap_or(443);
    let Ok(addrs) = tokio::net::lookup_host((clean_host, port)).await else {
        return false;
    };
    let mut count = 0usize;
    for addr in addrs {
        count += 1;
        if !is_public_ip(addr.ip()) {
            return false;
        }
    }
    count > 0
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// JSON 字符串。保持字符串而不是解析成对象：上游给的可能不是合法 JSON，
    /// 提前 parse 会把「原样透传」变成「解析失败」。
    pub arguments: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub tool_name: String,
    pub text: String,
    pub is_error: bool,
    /// 这条结果自己带的图（截图、读图工具）。一条消息里有几条结果时，图得跟着各自的结果走；
    /// [`Message::images`] 那份是整条消息的汇总，给不区分结果的上游用。
    pub images: Vec<ImageInput>,
}

/// assistant 历史里的一段思考：客户端原样带回来的 Anthropic `thinking` / `redacted_thinking` 块。
///
/// 回放价值全在凭据上：签名 / 密文是上游接上自己上一轮推理的依据，光有正文对它没用。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reasoning {
    pub text: String,
    pub signature: Option<String>,
    /// 加密思考（`redacted_thinking.data`）。有它时 `text` 为空。
    pub redacted: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    /// 不含工具标记的纯文本。Cursor Stream 有一等工具协议，工具调用 / 结果走各自的字段。
    pub text: String,
    pub images: Vec<ImageInput>,
    /// 只对 assistant 有意义。
    pub tool_calls: Vec<ToolCall>,
    /// 只对 tool 有意义。
    pub tool_results: Vec<ToolResult>,
    /// 只对 assistant 有意义：客户端带回来的思考块，顺序与原文一致。
    pub reasoning: Vec<Reasoning>,
}

impl Message {
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            text: text.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
            reasoning: Vec::new(),
        }
    }
}

/// 没有上游签名时给思考块的占位签名：正文的 sha256（base64）。Claude Code 收思考块时要求
/// 带签名，没有就不收。它只对我们自己有意义——客户端把它带回来时要认出来，不能当真签名
/// 转给上游（上游验不过，整轮 400）。
pub fn placeholder_thinking_signature(text: &str) -> String {
    use base64::Engine;
    use sha2::Digest;
    if text.is_empty() {
        return String::new();
    }
    let digest = sha2::Sha256::digest(text.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// 这个签名是不是 [`placeholder_thinking_signature`] 给这段正文造的，或是 64 位十六进制 SHA-256 占位符。
pub fn is_placeholder_signature(text: &str, signature: &str) -> bool {
    let sig = signature.trim();
    if sig.is_empty() {
        return false;
    }
    if !text.is_empty() && placeholder_thinking_signature(text) == sig {
        return true;
    }
    if sig.len() == 64 && sig.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    false
}

/// 判断 `signature` 是否可能是 `api.anthropic.com` 原生签发的有效 `thinking` 签名。
///
/// 跨通道切换时（如第一轮跑在 ChatGPT / Grok / ZCode / Qoder 产生 SHA-256 占位签名，
/// 或跑在 Antigravity / Vertex 产生 `CAQS...` / `0x08 0x04 0x12` 谷歌包装签名），
/// 第二轮切到 Claude 官方或 Anthropic 供应商若原样带回 `type: "thinking"`，会直接触发
/// HTTP 400 `Invalid signature in thinking block`。
///
/// Anthropic 官方签名是 protobuf 封装的加密令牌（首字节 tag `0x12`，解码长度 ≥ 36 字节）；
/// 缺省、空串、32 字节 SHA-256 摘要、64 位 hex、Antigravity/Vertex/Gemini 签名均返回 `false`。
pub fn is_valid_anthropic_signature(text: &str, signature: &str) -> bool {
    use base64::Engine;
    let sig = signature.trim();
    if sig.is_empty()
        || is_placeholder_signature(text, sig)
        || sig == "skip_thought_signature_validator"
        || sig.starts_with("gAAAA")
        || sig.starts_with("CAQS")
    {
        return false;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(sig)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(sig));
    let Ok(bytes) = decoded else {
        return false;
    };
    bytes.len() >= 36 && bytes[0] == 0x12
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema。
    pub parameters: serde_json::Value,
    /// 客户端按 `type: "custom"` 声明的语法工具（Codex 的 `exec` / `apply_patch`）。它没有
    /// JSON 参数，只有一段原文：给上游时套 `{ input }` 的壳，回程必须拆壳还原成
    /// `custom_tool_call`。按 `function_call` 发回去的话，Codex 的 handler 认不出这种载荷，
    /// 把整次调用当致命错误吞掉、不记任何结果，模型下一轮看到的就是一个「aborted」。
    pub grammar: bool,
    /// 声明时所属的非默认命名空间（Responses 的 namespace 工具组）。Codex 按
    /// `{namespace, name}` 找 handler，回程丢了它就是 unsupported call。默认空间
    /// `functions` 不记，和 OpenAI 官方行为一致。
    pub namespace: Option<String>,
}

/// 客户端对「要不要调工具」的要求。三种方言写法各异，语义只有这四种。丢掉它的后果
/// 很具体：客户端要求「必须调工具」，模型却回了段文本，客户端解析不到工具调用，一轮白跑。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
    Required,
    Tool(String),
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Sampling {
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub stop_sequences: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ChatRequest {
    /// 客户端要的模型名；空或 `auto` 由上游自选。
    pub model: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDef>,
    pub tool_choice: ToolChoice,
    pub sampling: Sampling,
    /// 会话标识，透传给上游做对话缓存；缺省每次随机。
    pub conversation_id: Option<String>,
    /// 客户端讲的是 Responses 方言时，原始请求体。
    ///
    /// 中间表示是有损的：reasoning 的回放凭据、`compaction_trigger`、工具命名空间、
    /// `client_metadata` 这些进不来。上游恰好也讲 Responses 时（ChatGPT 直连），后端拿它
    /// 原样透传，只改上游会拒收的地方——到达上游的东西和真实 Codex 客户端几乎无法区分。
    /// 其他方言恒为 `None`。
    pub raw_responses: Option<std::sync::Arc<serde_json::Value>>,
    /// 客户端请求头里与协议有关的那几个（小写键，白名单见 `server::pick_client_headers`）。
    /// Codex CLI 每个请求都带一组 `x-codex-*`，转给上游前按账号收敛。
    pub client_headers: std::collections::HashMap<String, String>,
    /// 客户端的原始请求，三种方言都有。只有「上游恰好讲同一种方言」的后端会用它
    /// （API Key 供应商），见 [`RawInbound`]。
    pub raw_inbound: Option<RawInbound>,
}

fn gemini_generation_config(
    body: &serde_json::Value,
) -> Option<&serde_json::Map<String, serde_json::Value>> {
    body.get("generationConfig")
        .or_else(|| body.get("generation_config"))
        .and_then(serde_json::Value::as_object)
}

fn gemini_thinking_config(
    body: &serde_json::Value,
) -> Option<&serde_json::Map<String, serde_json::Value>> {
    let gc = gemini_generation_config(body)?;
    gc.get("thinkingConfig")
        .or_else(|| gc.get("thinking_config"))
        .and_then(serde_json::Value::as_object)
}

fn gemini_thinking_budget_raw(body: &serde_json::Value) -> Option<i64> {
    let tc = gemini_thinking_config(body)?;
    tc.get("thinkingBudget")
        .or_else(|| tc.get("thinking_budget"))
        .and_then(serde_json::Value::as_i64)
}

fn gemini_thinking_level_str(body: &serde_json::Value) -> Option<&str> {
    let tc = gemini_thinking_config(body)?;
    tc.get("thinkingLevel")
        .or_else(|| tc.get("thinking_level"))
        .and_then(serde_json::Value::as_str)
}

fn gemini_include_thoughts(body: &serde_json::Value) -> Option<bool> {
    let tc = gemini_thinking_config(body)?;
    tc.get("includeThoughts")
        .or_else(|| tc.get("include_thoughts"))
        .and_then(serde_json::Value::as_bool)
}

impl ChatRequest {
    fn inbound_body(&self) -> Option<&serde_json::Value> {
        self.raw_inbound
            .as_ref()
            .map(|r| r.body.as_ref())
            .or(self.raw_responses.as_deref())
    }

    /// 请求里是否包含远程 `http(s)://` 媒体链接（消息级图片/PDF 或工具结果图片）。
    pub fn has_remote_media(&self) -> bool {
        self.messages.iter().any(|m| {
            m.images.iter().any(|i| i.as_remote_url().is_some())
                || m.tool_results
                    .iter()
                    .any(|r| r.images.iter().any(|i| i.as_remote_url().is_some()))
        })
    }

    /// 为只接受内联 base64 的上游（Antigravity / Kiro / ZCode / Qoder）预解析所有远程媒体链接。
    /// 没有远程链接时无 I/O 直接克隆返回；拉取失败或被 SSRF 拦截的项自动跳过。
    pub async fn resolve_remote_media(&self) -> ChatRequest {
        if !self.has_remote_media() {
            return self.clone();
        }
        let mut resolved = self.clone();
        for msg in &mut resolved.messages {
            if msg.images.iter().any(|i| i.as_remote_url().is_some()) {
                let mut next = Vec::with_capacity(msg.images.len());
                for img in &msg.images {
                    if let Some(inlined) = img.fetch_remote_as_base64().await {
                        next.push(inlined);
                    }
                }
                msg.images = next;
            }
            for tr in &mut msg.tool_results {
                if tr.images.iter().any(|i| i.as_remote_url().is_some()) {
                    let mut next = Vec::with_capacity(tr.images.len());
                    for img in &tr.images {
                        if let Some(inlined) = img.fetch_remote_as_base64().await {
                            next.push(inlined);
                        }
                    }
                    tr.images = next;
                }
            }
        }
        resolved
    }

    /// 客户端是否显式关闭了思考（`thinking.type == "disabled"`、`reasoning_effort == "none"` 等）。
    pub fn is_thinking_disabled(&self) -> bool {
        let Some(body) = self.inbound_body() else {
            return false;
        };
        if body.get("thinking") == Some(&serde_json::Value::Bool(false))
            || body.get("enable_thinking") == Some(&serde_json::Value::Bool(false))
        {
            return true;
        }
        if let Some(thinking) = body.get("thinking").and_then(serde_json::Value::as_object) {
            if let Some(kind) = thinking.get("type").and_then(serde_json::Value::as_str) {
                if kind.eq_ignore_ascii_case("disabled") || kind.eq_ignore_ascii_case("none") {
                    return true;
                }
            }
            if thinking
                .get("budget_tokens")
                .and_then(serde_json::Value::as_u64)
                == Some(0)
                && thinking.get("type").and_then(serde_json::Value::as_str) != Some("adaptive")
            {
                return true;
            }
        }
        if gemini_thinking_budget_raw(body) == Some(0) {
            return true;
        }
        for raw_eff in [
            body.get("reasoning_effort")
                .and_then(serde_json::Value::as_str),
            body.get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(serde_json::Value::as_str),
            body.get("output_config")
                .and_then(|o| o.get("effort"))
                .and_then(serde_json::Value::as_str),
            gemini_thinking_level_str(body),
        ]
        .into_iter()
        .flatten()
        {
            if raw_eff.trim().eq_ignore_ascii_case("none")
                || raw_eff.trim().eq_ignore_ascii_case("disabled")
                || raw_eff.trim().eq_ignore_ascii_case("off")
            {
                return true;
            }
        }
        false
    }

    fn explicit_effort_str(&self) -> Option<&str> {
        let body = self.inbound_body()?;
        body.get("reasoning_effort")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                body.get("reasoning")
                    .and_then(|r| r.get("effort"))
                    .and_then(serde_json::Value::as_str)
            })
            .or_else(|| {
                body.get("output_config")
                    .and_then(|o| o.get("effort"))
                    .and_then(serde_json::Value::as_str)
            })
            .or_else(|| gemini_thinking_level_str(body))
    }

    /// 提取客户端请求的思考强度（`"low"` / `"medium"` / `"high"`）。
    ///
    /// 映射来源：
    /// - OpenAI Chat `reasoning_effort`、Responses `reasoning.effort`、Anthropic `output_config.effort`、Gemini `generationConfig.thinkingConfig.thinkingLevel`
    /// - Anthropic `thinking.budget_tokens` / Gemini `thinkingConfig.thinkingBudget`：`>= 24000 => "high"`，`>= 8000 => "medium"`，`> 0 => "low"`
    /// - `thinking.type == "disabled"`（或 `effort == "none"` / `thinkingBudget == 0`）时返回 `None`（配合 [`Self::is_thinking_disabled`]）。
    pub fn requested_reasoning_effort(&self) -> Option<&'static str> {
        if self.is_thinking_disabled() {
            return None;
        }
        let body = self.inbound_body()?;
        if let Some(eff) = self.explicit_effort_str() {
            match eff.trim().to_ascii_lowercase().as_str() {
                "minimal" | "low" => return Some("low"),
                "medium" => return Some("medium"),
                "high" | "xhigh" | "max" => return Some("high"),
                _ => {}
            }
        }
        if let Some(thinking) = body.get("thinking").and_then(serde_json::Value::as_object) {
            if let Some(budget) = thinking
                .get("budget_tokens")
                .and_then(serde_json::Value::as_u64)
            {
                if budget >= 24_000 {
                    return Some("high");
                }
                if budget >= 8_000 {
                    return Some("medium");
                }
                if budget > 0 {
                    return Some("low");
                }
            }
            if let Some(kind) = thinking.get("type").and_then(serde_json::Value::as_str) {
                if kind.eq_ignore_ascii_case("enabled") || kind.eq_ignore_ascii_case("adaptive") {
                    return Some("medium");
                }
            }
        }
        if let Some(budget) = gemini_thinking_budget_raw(body) {
            if budget >= 24_000 {
                return Some("high");
            }
            if budget >= 8_000 {
                return Some("medium");
            }
            if budget > 0 {
                return Some("low");
            }
        }
        if body.get("thinking") == Some(&serde_json::Value::Bool(true))
            || body.get("enable_thinking") == Some(&serde_json::Value::Bool(true))
            || gemini_include_thoughts(body) == Some(true)
        {
            return Some("medium");
        }
        None
    }

    /// 提取客户端请求的思考 token 预算（Anthropic `thinking.budget_tokens`、Gemini `thinkingBudget`，或由 `effort` 折算）。
    pub fn requested_thinking_budget(&self) -> Option<u32> {
        if self.is_thinking_disabled() {
            return None;
        }
        let body = self.inbound_body()?;
        if let Some(thinking) = body.get("thinking").and_then(serde_json::Value::as_object) {
            if let Some(budget) = thinking
                .get("budget_tokens")
                .and_then(serde_json::Value::as_u64)
                .filter(|&n| n > 0)
            {
                return Some(budget.min(u32::MAX as u64) as u32);
            }
        }
        if let Some(budget) = gemini_thinking_budget_raw(body).filter(|&n| n > 0) {
            return Some(budget.min(u32::MAX as i64) as u32);
        }
        if let Some(eff) = self.explicit_effort_str() {
            match eff.trim().to_ascii_lowercase().as_str() {
                "xhigh" | "max" => return Some(32_000),
                "high" => return Some(24_576),
                "medium" => return Some(10_240),
                "low" | "minimal" => return Some(4_096),
                _ => {}
            }
        }
        if let Some(thinking) = body.get("thinking").and_then(serde_json::Value::as_object) {
            if let Some(kind) = thinking.get("type").and_then(serde_json::Value::as_str) {
                if kind.eq_ignore_ascii_case("enabled") || kind.eq_ignore_ascii_case("adaptive") {
                    return Some(10_240);
                }
            }
        }
        if body.get("thinking") == Some(&serde_json::Value::Bool(true))
            || body.get("enable_thinking") == Some(&serde_json::Value::Bool(true))
            || gemini_include_thoughts(body) == Some(true)
        {
            return Some(10_240);
        }
        None
    }

    /// 提取客户端请求的结构化输出约束，归一化为 OpenAI Chat `response_format` 形态：
    /// - `{"type": "json_object"}`
    /// - `{"type": "json_schema", "json_schema": {"name": ..., "schema": ..., ...}}`
    pub fn requested_response_format(&self) -> Option<serde_json::Value> {
        let body = self.inbound_body()?;
        if let Some(rf) = body
            .get("response_format")
            .and_then(serde_json::Value::as_object)
        {
            match rf.get("type").and_then(serde_json::Value::as_str) {
                Some("json_object") => return Some(serde_json::json!({ "type": "json_object" })),
                Some("json_schema") => {
                    if rf.get("json_schema").is_some() {
                        return Some(serde_json::Value::Object(rf.clone()));
                    }
                    if let Some(schema) = rf.get("schema") {
                        let name = rf
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("response");
                        let mut js = serde_json::json!({
                            "name": name,
                            "schema": schema,
                        });
                        if let Some(strict) = rf.get("strict").and_then(serde_json::Value::as_bool)
                        {
                            js["strict"] = serde_json::json!(strict);
                        }
                        return Some(serde_json::json!({
                            "type": "json_schema",
                            "json_schema": js,
                        }));
                    }
                }
                _ => {}
            }
        }
        if let Some(fmt) = body
            .get("text")
            .and_then(|t| t.get("format"))
            .and_then(serde_json::Value::as_object)
        {
            match fmt.get("type").and_then(serde_json::Value::as_str) {
                Some("json_object") => return Some(serde_json::json!({ "type": "json_object" })),
                Some("json_schema") => {
                    if let Some(schema) = fmt
                        .get("schema")
                        .or_else(|| fmt.get("json_schema").and_then(|j| j.get("schema")))
                    {
                        let name = fmt
                            .get("name")
                            .or_else(|| fmt.get("json_schema").and_then(|j| j.get("name")))
                            .and_then(serde_json::Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("response");
                        let mut js = serde_json::json!({
                            "name": name,
                            "schema": schema,
                        });
                        if let Some(strict) = fmt
                            .get("strict")
                            .or_else(|| fmt.get("json_schema").and_then(|j| j.get("strict")))
                            .and_then(serde_json::Value::as_bool)
                        {
                            js["strict"] = serde_json::json!(strict);
                        }
                        if let Some(desc) = fmt
                            .get("description")
                            .and_then(serde_json::Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            js["description"] = serde_json::json!(desc);
                        }
                        return Some(serde_json::json!({
                            "type": "json_schema",
                            "json_schema": js,
                        }));
                    }
                }
                _ => {}
            }
        }
        if let Some(fmt) = body
            .get("output_config")
            .and_then(|o| o.get("format"))
            .and_then(serde_json::Value::as_object)
        {
            if fmt.get("type").and_then(serde_json::Value::as_str) == Some("json_schema") {
                if let Some(schema) = fmt.get("schema") {
                    let name = fmt
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("response");
                    return Some(serde_json::json!({
                        "type": "json_schema",
                        "json_schema": {
                            "name": name,
                            "schema": schema,
                        }
                    }));
                }
            }
        }
        if let Some(gc) = gemini_generation_config(body) {
            if let Some(schema) = gc
                .get("responseSchema")
                .or_else(|| gc.get("response_schema"))
                .or_else(|| gc.get("responseJsonSchema"))
                .or_else(|| gc.get("response_json_schema"))
                .filter(|v| v.is_object())
            {
                return Some(serde_json::json!({
                    "type": "json_schema",
                    "json_schema": {
                        "name": "response",
                        "schema": schema,
                    }
                }));
            }
            if let Some(mime) = gc
                .get("responseMimeType")
                .or_else(|| gc.get("response_mime_type"))
                .and_then(serde_json::Value::as_str)
            {
                if mime.trim().eq_ignore_ascii_case("application/json") {
                    return Some(serde_json::json!({ "type": "json_object" }));
                }
            }
        }
        None
    }

    /// 提取客户端请求的结构化输出约束，转为 OpenAI Responses `text.format` 形态。
    pub fn requested_responses_text_format(&self) -> Option<serde_json::Value> {
        let rf = self.requested_response_format()?;
        match rf.get("type").and_then(serde_json::Value::as_str) {
            Some("json_object") => Some(serde_json::json!({ "type": "json_object" })),
            Some("json_schema") => {
                let js = rf.get("json_schema")?.as_object()?;
                let schema = js.get("schema")?;
                let name = js
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("response");
                let mut out = serde_json::json!({
                    "type": "json_schema",
                    "name": name,
                    "schema": schema,
                });
                if let Some(strict) = js.get("strict").and_then(serde_json::Value::as_bool) {
                    out["strict"] = serde_json::json!(strict);
                }
                if let Some(desc) = js
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    out["description"] = serde_json::json!(desc);
                }
                Some(out)
            }
            _ => None,
        }
    }

    /// 提取客户端请求的结构化输出约束，转为 Anthropic `output_config.format` 形态。
    pub fn requested_anthropic_output_format(&self) -> Option<serde_json::Value> {
        let rf = self.requested_response_format()?;
        if rf.get("type").and_then(serde_json::Value::as_str) == Some("json_schema") {
            let schema = rf.get("json_schema")?.get("schema")?;
            return Some(serde_json::json!({
                "type": "json_schema",
                "schema": schema,
            }));
        }
        None
    }
}

/// 客户端的原始请求：方言、请求体、要不要流。
///
/// 中间表示有损：`cache_control`、带签名的 thinking 块、各家自己的扩展字段都进不来。
/// 上游讲同一种方言时（Anthropic 格式的供应商接 Claude Code）拿它原样转发，只换模型名。
#[derive(Debug, Clone, PartialEq)]
pub struct RawInbound {
    pub dialect: crate::inbound::Dialect,
    pub body: std::sync::Arc<serde_json::Value>,
    pub stream: bool,
    /// 原样转发时一并带上的请求头（`anthropic-beta`、`user-agent` 这类，小写键）。
    /// 客户端直连供应商时本来就会发它们；翻译的时候不带——那时请求已经不是它写的样子了。
    pub headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
    Error,
}

impl FinishReason {
    pub fn as_str(self) -> &'static str {
        match self {
            FinishReason::Stop => "stop",
            FinishReason::Length => "length",
            FinishReason::ToolCalls => "tool_calls",
            FinishReason::ContentFilter => "content_filter",
            FinishReason::Error => "error",
        }
    }
}

/// [`Usage::input_tokens`] 按哪种口径记。
///
/// 两家口径相反：OpenAI 的 `prompt_tokens` 含缓存命中，Anthropic 的 `input_tokens` 只算没命中
/// 缓存的那部分（总输入 = input + cache_read + cache_creation）。转成另一种方言时要换算，
/// 不换的话 Claude Code 会把缓存算两遍——它按 Anthropic 口径三项相加求上下文占用，
/// 缓存命中率越高、离真实上下文越远，没到一半就自动压缩。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputBasis {
    /// 上游没声明：各方言原样透出，不换算。
    #[default]
    Unspecified,
    /// 含缓存读写（OpenAI 口径）。Cursor 的 `extended_usage` 也是：账本里每一行都满足
    /// `input = 未命中 + cache_read + cache_write`。
    IncludesCache,
    /// 只算未命中缓存的部分（Anthropic 口径）。
    ExcludesCache,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cache_read_tokens: u32,
    pub cache_write_tokens: u32,
    pub reasoning_tokens: u32,
    pub input_basis: InputBasis,
}

impl Usage {
    /// Anthropic 口径的输入：没命中缓存的那部分。
    pub fn uncached_input(&self) -> u32 {
        match self.input_basis {
            InputBasis::IncludesCache => self
                .input_tokens
                .saturating_sub(self.cache_read_tokens)
                .saturating_sub(self.cache_write_tokens),
            InputBasis::Unspecified | InputBasis::ExcludesCache => self.input_tokens,
        }
    }

    /// OpenAI 口径的输入：含缓存。
    pub fn total_input(&self) -> u32 {
        match self.input_basis {
            InputBasis::ExcludesCache => self
                .input_tokens
                .saturating_add(self.cache_read_tokens)
                .saturating_add(self.cache_write_tokens),
            InputBasis::Unspecified | InputBasis::IncludesCache => self.input_tokens,
        }
    }
}

/// 流式增量。刻意比任何单一协议都窄：各方言的花样（OpenAI 的 index、Anthropic 的
/// content_block_start）由序列化层自己补。工具调用不流式下发——Stream 按 `tool_index`
/// 分片攒 args，攒完整了才交出去，半截 JSON 对客户端没有用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delta {
    Text(String),
    Thinking(String),
    /// 上游与客户端讲同一种方言时原样透传的一帧（Responses 事件）。序列化层不参与：server
    /// 直接写出去。只有透传后端会发它，而且发了它就不再发 `Text` / `Thinking`。
    Raw {
        event: String,
        data: String,
    },
    /// 上游响应头里值得转给客户端的那几个（会话状态印、额度）。在任何内容帧之前、至多一次；
    /// 它不是给客户端的字节，换号重试的判据不算它。
    Headers(Vec<(String, String)>),
    /// 这段思考的上游签名。不是正文：序列化层在关上思考块时优先用它。
    ThinkingSignature(String),
    /// 加密思考。Anthropic 要单独的 `redacted_thinking` 块，不能混进正文。
    RedactedThinking(String),
}

/// 一轮跑完的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    pub text: String,
    pub thinking: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: FinishReason,
    pub usage: Usage,
    /// usage 是上游报的（true）还是我们估的（false）。估出来的缓存读写恒为 0——那是
    /// 「没测到」不是「没命中」，做统计时要按它过滤。
    pub usage_measured: bool,
    /// 上游自称实际路由到的模型。和请求的比对，能抓到降级 / 掺水。
    pub routed_model: Option<String>,
    pub ttft_ms: Option<u64>,
    pub turn_ms: u64,
    /// 透传时上游最终的 `response` 对象（`response.completed` 里那份）。非流式请求直接回它，
    /// 而不是照着中间表示再拼一遍。其他情况 `None`。
    pub raw_response: Option<serde_json::Value>,
    /// 上游给的思考签名。空则序列化层用正文哈希占位，Claude Code 才肯收下这块。
    pub thinking_signature: Option<String>,
    /// 上游加密思考块。
    pub redacted_thinking: Option<String>,
}

/// 粗估 token 数：中日韩 1.5 字符一个、其余 4 字符一个，至少 1。只在上游没报用量时兜底，
/// 以及本地执行输出上限时判断——真实用量以上游 `extended_usage` 为准。
pub fn estimate_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    let (mut ascii, mut cjk) = (0u32, 0u32);
    for ch in text.chars() {
        let c = ch as u32;
        if (0x2e80..=0x9fff).contains(&c) || (0xac00..=0xd7a3).contains(&c) {
            cjk += 1;
        } else {
            ascii += 1;
        }
    }
    ((f64::from(ascii) / 4.0 + f64::from(cjk) / 1.5).round() as u32).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_tokens_matches_protocol_js() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("a"), 1, "非空至少 1");
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("hello world"), 3); // round(11 / 4) = 3
        assert_eq!(estimate_tokens("你好"), 1); // round(2 / 1.5) = 1
        assert_eq!(estimate_tokens("你好世界"), 3); // round(4 / 1.5) = 3
        assert_eq!(estimate_tokens("hi 你好"), 2); // round(3/4 + 2/1.5) = round(2.08) = 2
    }

    #[test]
    fn finish_reason_strings_are_the_openai_ones() {
        assert_eq!(FinishReason::ToolCalls.as_str(), "tool_calls");
        assert_eq!(FinishReason::Length.as_str(), "length");
    }

    #[test]
    fn input_basis_converts_between_the_two_dialects() {
        // 账本里一行真实的 Cursor 用量：input 已含缓存读写。
        let cursor = Usage {
            input_tokens: 67_385,
            cache_read_tokens: 67_194,
            cache_write_tokens: 189,
            input_basis: InputBasis::IncludesCache,
            ..Default::default()
        };
        assert_eq!(cursor.uncached_input(), 2);
        assert_eq!(cursor.total_input(), 67_385);

        let anthropic = Usage {
            input_tokens: 2,
            cache_read_tokens: 67_194,
            cache_write_tokens: 189,
            input_basis: InputBasis::ExcludesCache,
            ..Default::default()
        };
        assert_eq!(anthropic.uncached_input(), 2);
        assert_eq!(anthropic.total_input(), 67_385);

        // 没声明的原样透出：不替不认识的上游猜。
        let unknown = Usage {
            input_tokens: 10,
            cache_read_tokens: 40,
            ..Default::default()
        };
        assert_eq!((unknown.uncached_input(), unknown.total_input()), (10, 10));

        // 估出来的 input 比缓存还小也不能下溢。
        let odd = Usage {
            input_tokens: 5,
            cache_read_tokens: 40,
            input_basis: InputBasis::IncludesCache,
            ..Default::default()
        };
        assert_eq!(odd.uncached_input(), 0);
    }

    #[test]
    fn placeholder_signatures_are_recognised_only_for_their_own_text() {
        let sig = placeholder_thinking_signature("hmm");
        assert!(!sig.is_empty());
        assert!(is_placeholder_signature("hmm", &sig));
        assert!(!is_placeholder_signature("other", &sig));
        assert!(!is_placeholder_signature("hmm", "EqQBCkYIBxgCKkDreal"));
        assert_eq!(placeholder_thinking_signature(""), "");
        assert!(!is_placeholder_signature("", ""), "空正文不算占位");
        let hex64 = "a".repeat(64);
        assert!(is_placeholder_signature("any", &hex64));
    }

    #[test]
    fn valid_anthropic_signature_rejects_placeholders_and_google_wrappers() {
        use base64::Engine;
        let real = base64::engine::general_purpose::STANDARD
            .encode([&[0x12, 0x28][..], &[0xab; 40][..]].concat());
        assert!(is_valid_anthropic_signature("thought", &real));

        assert!(!is_valid_anthropic_signature("thought", ""));
        assert!(!is_valid_anthropic_signature(
            "thought",
            &placeholder_thinking_signature("thought")
        ));
        assert!(!is_valid_anthropic_signature("thought", &"f".repeat(64)));
        assert!(!is_valid_anthropic_signature(
            "thought",
            "skip_thought_signature_validator"
        ));
        let google_wrapped = base64::engine::general_purpose::STANDARD
            .encode([&[0x08, 0x04, 0x12, 0x28][..], &[0xcd; 40][..]].concat());
        assert!(!is_valid_anthropic_signature("thought", &google_wrapped));
    }

    #[test]
    fn ssrf_filter_blocks_loopback_private_link_local_and_cgnat_ips() {
        for blocked in [
            "127.0.0.1",
            "0.0.0.0",
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.100.100.200",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
        ] {
            let ip: std::net::IpAddr = blocked.parse().unwrap();
            assert!(!is_public_ip(ip), "{blocked} should be blocked");
        }
        for allowed in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.215.14",
            "2606:4700:4700::1111",
        ] {
            let ip: std::net::IpAddr = allowed.parse().unwrap();
            assert!(is_public_ip(ip), "{allowed} should be allowed");
        }
    }

    #[test]
    fn request_helpers_extract_effort_budget_and_response_format() {
        use crate::inbound::Dialect;
        use serde_json::json;
        use std::sync::Arc;

        let mk = |dialect: Dialect, body: serde_json::Value| ChatRequest {
            raw_inbound: Some(RawInbound {
                dialect,
                body: Arc::new(body),
                stream: true,
                headers: Vec::new(),
            }),
            ..Default::default()
        };

        let r_high = mk(
            Dialect::AnthropicMessages,
            json!({ "thinking": { "type": "enabled", "budget_tokens": 30000 } }),
        );
        assert_eq!(r_high.requested_reasoning_effort(), Some("high"));
        assert_eq!(r_high.requested_thinking_budget(), Some(30_000));

        let r_med = mk(
            Dialect::AnthropicMessages,
            json!({ "thinking": { "type": "enabled", "budget_tokens": 12000 } }),
        );
        assert_eq!(r_med.requested_reasoning_effort(), Some("medium"));

        let r_low = mk(
            Dialect::AnthropicMessages,
            json!({ "thinking": { "type": "enabled", "budget_tokens": 2048 } }),
        );
        assert_eq!(r_low.requested_reasoning_effort(), Some("low"));

        let r_off = mk(
            Dialect::AnthropicMessages,
            json!({ "thinking": { "type": "disabled" } }),
        );
        assert!(r_off.is_thinking_disabled());
        assert_eq!(r_off.requested_reasoning_effort(), None);
        assert_eq!(r_off.requested_thinking_budget(), None);

        let r_effort_off = mk(Dialect::OpenAiChat, json!({ "reasoning_effort": "off" }));
        assert!(r_effort_off.is_thinking_disabled());
        assert_eq!(r_effort_off.requested_reasoning_effort(), None);
        assert_eq!(r_effort_off.requested_thinking_budget(), None);

        let r_resp_off = mk(
            Dialect::OpenAiResponses,
            json!({ "reasoning": { "effort": "off" } }),
        );
        assert!(r_resp_off.is_thinking_disabled());
        assert_eq!(r_resp_off.requested_reasoning_effort(), None);

        let r_schema = mk(
            Dialect::OpenAiChat,
            json!({
                "reasoning_effort": "high",
                "response_format": {
                    "type": "json_schema",
                    "json_schema": {
                        "name": "answer",
                        "strict": true,
                        "schema": { "type": "object", "properties": { "ok": { "type": "boolean" } } }
                    }
                }
            }),
        );
        assert_eq!(r_schema.requested_reasoning_effort(), Some("high"));
        assert_eq!(r_schema.requested_thinking_budget(), Some(24_576));
        assert_eq!(
            r_schema.requested_responses_text_format().unwrap()["name"],
            "answer"
        );
        assert_eq!(
            r_schema.requested_anthropic_output_format().unwrap()["type"],
            "json_schema"
        );

        let r_output_off = mk(
            Dialect::AnthropicMessages,
            json!({ "output_config": { "effort": "none" } }),
        );
        assert!(r_output_off.is_thinking_disabled());
        assert_eq!(r_output_off.requested_reasoning_effort(), None);
        assert_eq!(r_output_off.requested_thinking_budget(), None);

        let r_gemini_off = mk(
            Dialect::GeminiGenerateContent,
            json!({ "generationConfig": { "thinkingConfig": { "thinkingBudget": 0 } } }),
        );
        assert!(r_gemini_off.is_thinking_disabled());
        assert_eq!(r_gemini_off.requested_reasoning_effort(), None);
        assert_eq!(r_gemini_off.requested_thinking_budget(), None);

        let r_gemini_dyn = mk(
            Dialect::GeminiGenerateContent,
            json!({ "generation_config": { "thinking_config": { "thinking_budget": -1 } } }),
        );
        assert!(!r_gemini_dyn.is_thinking_disabled());
        assert_eq!(r_gemini_dyn.requested_thinking_budget(), None);

        let r_gemini_budget = mk(
            Dialect::GeminiGenerateContent,
            json!({
                "generationConfig": {
                    "responseMimeType": "application/json",
                    "thinkingConfig": { "includeThoughts": true, "thinkingBudget": 12000 }
                }
            }),
        );
        assert_eq!(r_gemini_budget.requested_reasoning_effort(), Some("medium"));
        assert_eq!(r_gemini_budget.requested_thinking_budget(), Some(12_000));
        assert_eq!(
            r_gemini_budget.requested_response_format(),
            Some(json!({ "type": "json_object" }))
        );

        let r_gemini_level = mk(
            Dialect::GeminiGenerateContent,
            json!({
                "generation_config": {
                    "response_mime_type": "application/json",
                    "response_schema": { "type": "object", "properties": { "a": { "type": "string" } } },
                    "thinking_config": { "thinking_level": "HIGH" }
                }
            }),
        );
        assert_eq!(r_gemini_level.requested_reasoning_effort(), Some("high"));
        assert_eq!(r_gemini_level.requested_thinking_budget(), Some(24_576));
        assert_eq!(
            r_gemini_level.requested_response_format().unwrap()["type"],
            "json_schema"
        );

        let r_gemini_include_only = mk(
            Dialect::GeminiGenerateContent,
            json!({
                "generationConfig": {
                    "thinkingConfig": { "includeThoughts": true }
                }
            }),
        );
        assert!(!r_gemini_include_only.is_thinking_disabled());
        assert_eq!(
            r_gemini_include_only.requested_reasoning_effort(),
            Some("medium")
        );
        assert_eq!(
            r_gemini_include_only.requested_thinking_budget(),
            Some(10_240)
        );
    }
}
