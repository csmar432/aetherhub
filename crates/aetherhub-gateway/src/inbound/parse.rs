//! 四种方言 → [`ChatRequest`]。
//!
//! 方言在「一条消息里能放什么」上差异很大，但落到我们关心的只有五样：角色、文本、图片、
//! 工具调用、工具结果。解析器的职责就是从各自的结构里把这五样挖出来。

use super::Dialect;
use crate::normalized::{
    ChatRequest, ImageInput, Message, RawInbound, Reasoning, Role, Sampling, ToolCall, ToolChoice,
    ToolDef, ToolResult,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// 没有任何可发的消息。
    NoMessages,
    /// 客户端给了图片链接。Cursor 这条路把图塞进 protobuf，只认字节；静默丢掉的话客户端
    /// 以为模型看了图，而它答的是一段凭空的话——所以诚实拒绝。
    ImageUrlUnsupported(String),
    /// 客户端指望我们替它记着上一轮（`previous_response_id` / `item_reference`），
    /// 而我们是无状态转发，补不了。静默忽略是最坏的选择：模型每轮都只看到最新的
    /// 输入、看不到自己上一轮说过什么，于是把同一段开场白一遍遍重说——看起来像
    /// 模型犯病，实际是我们把它的记忆吃掉了。宁可明确报错，把「怎么改」写在错误里。
    MissingHistory(String),
    /// 请求体不是合法 JSON。
    InvalidJson(String),
}

impl ParseError {
    pub fn status(&self) -> u16 {
        400
    }
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::NoMessages => write!(f, "messages required"),
            ParseError::ImageUrlUnsupported(u) => write!(
                f,
                "只接受内联图片（base64 data URL），不支持图片链接：{}",
                u.chars().take(80).collect::<String>()
            ),
            ParseError::MissingHistory(m) => write!(f, "{m}"),
            ParseError::InvalidJson(m) => write!(f, "invalid JSON body: {m}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedRequest {
    /// `request.tools` 就是客户端自己声明过的工具（含语法 / 命名空间元数据）。回程只能给它
    /// 这些——它不认识的调用既执行不了也带不回结果。
    pub request: ChatRequest,
    pub stream: bool,
}

/// 把内容块（字符串 / 数组 / 对象）压成纯文本。各协议的 content 形态都能进来。
pub fn content_to_text(v: Option<&Value>) -> String {
    fn doc_source_text(o: &serde_json::Map<String, Value>) -> Option<String> {
        if o.get("type").and_then(Value::as_str) != Some("document") {
            return None;
        }
        let src = o.get("source")?.as_object()?;
        match src.get("type").and_then(Value::as_str) {
            Some("text") => src.get("data").and_then(Value::as_str).map(str::to_string),
            Some("content") => Some(content_to_text(src.get("content"))),
            _ => None,
        }
    }

    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.clone()),
                Value::Object(o) => {
                    if let Some(t) = doc_source_text(o) {
                        Some(t)
                    } else if let Some(Value::String(t)) = o.get("text") {
                        Some(t.clone())
                    } else if o.contains_key("content") {
                        // tool_result 的 content 可能又是一层数组，递归穿透。
                        Some(content_to_text(o.get("content")))
                    } else {
                        None
                    }
                }
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(o)) => {
            if let Some(t) = doc_source_text(o) {
                t
            } else if let Some(Value::String(t)) = o.get("text") {
                t.clone()
            } else if o.contains_key("content") {
                content_to_text(o.get("content"))
            } else {
                String::new()
            }
        }
        Some(_) => String::new(),
    }
}

/// 收窄成四种角色。`developer`（Responses / 新 OpenAI SDK 的系统提示）算 system；认不出的当 user。
fn normalize_role(raw: Option<&Value>) -> Role {
    match raw
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .as_deref()
    {
        Some("system") | Some("developer") => Role::System,
        Some("assistant") => Role::Assistant,
        Some("tool") => Role::Tool,
        _ => Role::User,
    }
}

fn media_mime(kind: &str, format: &str, fallback: &str) -> String {
    let format = format.trim();
    if format.contains('/') {
        return format.to_string();
    }
    if format.is_empty() {
        return fallback.to_string();
    }
    format!("{kind}/{format}")
}

fn default_mime(kind: &str) -> &'static str {
    match kind {
        "audio" => "audio/wav",
        "video" => "video/mp4",
        "document" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn str_of(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").to_string()
}

/// 一个媒体引用能长成什么样：data URL 解出 base64，`http(s)://` 链接原样存入 [`ImageInput`]，其余忽略。
fn image_from(url: &str, media_type: Option<&str>) -> Result<Option<ImageInput>, ParseError> {
    let url = url.trim();
    if url.is_empty() {
        return Ok(None);
    }
    if let Some(rest) = url.strip_prefix("data:") {
        if let Some((meta, data)) = rest.split_once(",") {
            if meta.ends_with(";base64") {
                let mime = meta.trim_end_matches(";base64");
                return Ok(Some(ImageInput {
                    data: data.to_string(),
                    mime_type: if mime.is_empty() {
                        media_type.unwrap_or("image/png").to_string()
                    } else {
                        mime.to_string()
                    },
                }));
            }
        }
        return Ok(None);
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        let inferred = media_type.filter(|m| !m.trim().is_empty()).or_else(|| {
            let path = url.split(['?', '#']).next().unwrap_or(url);
            if path.to_ascii_lowercase().ends_with(".pdf") {
                Some("application/pdf")
            } else {
                None
            }
        });
        return Ok(Some(ImageInput {
            data: url.to_string(),
            mime_type: inferred.unwrap_or("").to_string(),
        }));
    }
    Ok(None)
}

/// `image_url` 既可能是 `{ url }` 也可能是裸字符串。
fn url_of(field: Option<&Value>) -> Option<&str> {
    match field {
        Some(Value::String(s)) => Some(s),
        Some(Value::Object(o)) => o.get("url").and_then(Value::as_str),
        _ => None,
    }
}

fn file_media_from_obj(
    obj: &serde_json::Map<String, Value>,
) -> Result<Option<ImageInput>, ParseError> {
    let filename = obj
        .get("filename")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let media_hint = obj
        .get("media_type")
        .or_else(|| obj.get("mime_type"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or(if filename.is_empty() || filename.ends_with(".pdf") {
            Some("application/pdf")
        } else {
            None
        });
    if let Some(fd) = obj.get("file_data").and_then(Value::as_str) {
        let fd = fd.trim();
        if fd.starts_with("data:") || fd.starts_with("http://") || fd.starts_with("https://") {
            return image_from(fd, media_hint);
        }
        if !fd.is_empty() {
            return Ok(Some(ImageInput {
                data: fd.to_string(),
                mime_type: media_hint.unwrap_or("application/pdf").to_string(),
            }));
        }
    }
    if let Some(u) = obj
        .get("file_url")
        .or_else(|| obj.get("url"))
        .and_then(Value::as_str)
    {
        return image_from(u, media_hint);
    }
    Ok(None)
}

fn extract_images(content: Option<&Value>) -> Result<Vec<ImageInput>, ParseError> {
    let Some(Value::Array(parts)) = content else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for p in parts {
        let Value::Object(part) = p else { continue };
        match part.get("type").and_then(Value::as_str) {
            // OpenAI Chat：{ type: "image_url", image_url: { url } }；Responses：input_image
            Some("image_url") | Some("input_image") => {
                if let Some(u) = url_of(part.get("image_url")).or_else(|| url_of(part.get("url"))) {
                    if let Some(img) = image_from(u, None)? {
                        out.push(img);
                    }
                }
            }
            // OpenAI Chat：{ type: "file", file: { filename, file_data | file_url } }；Responses：input_file
            Some("file") | Some("input_file") => {
                let inner = part
                    .get("file")
                    .or_else(|| part.get("input_file"))
                    .and_then(Value::as_object)
                    .unwrap_or(part);
                if let Some(doc) = file_media_from_obj(inner)? {
                    out.push(doc);
                }
            }
            // Anthropic：{ type: "image", source: { type: "base64" | "url", media_type, data | url } }
            Some("input_audio") => {
                let audio = part.get("input_audio").and_then(Value::as_object);
                let data = str_of(audio.and_then(|a| a.get("data")));
                if !data.is_empty() {
                    let format = str_of(audio.and_then(|a| a.get("format")));
                    out.push(ImageInput {
                        data,
                        mime_type: media_mime("audio", &format, "audio/wav"),
                    });
                }
            }
            Some("audio") | Some("video") | Some("document") => {
                let kind = part
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("application");
                let src = part.get("source").and_then(Value::as_object);
                let Some(src) = src else { continue };
                let src_type = src.get("type").and_then(Value::as_str);
                // Anthropic 文本型 document（type: "text" / "content"）已由 content_to_text 收进正文。
                if kind == "document" && matches!(src_type, Some("text") | Some("content")) {
                    continue;
                }
                let media = src.get("media_type").and_then(Value::as_str);
                if src_type == Some("base64") {
                    let data = str_of(src.get("data"));
                    if !data.is_empty() {
                        out.push(ImageInput {
                            data,
                            mime_type: media
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| media_mime(kind, "", default_mime(kind))),
                        });
                    }
                } else if let Some(u) = src.get("url").and_then(Value::as_str) {
                    let fallback =
                        media.or_else(|| (kind == "document").then_some("application/pdf"));
                    if let Some(img) = image_from(u, fallback)? {
                        out.push(img);
                    }
                }
            }
            Some("image") => {
                let src = part.get("source").and_then(Value::as_object);
                let Some(src) = src else { continue };
                let media = src.get("media_type").and_then(Value::as_str);
                if src.get("type").and_then(Value::as_str) == Some("base64") {
                    let data = str_of(src.get("data"));
                    if !data.is_empty() {
                        out.push(ImageInput {
                            data,
                            mime_type: media.unwrap_or("image/png").to_string(),
                        });
                    }
                } else if let Some(u) = src.get("url").and_then(Value::as_str) {
                    if let Some(img) = image_from(u, media)? {
                        out.push(img);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// 摘掉 tool_use / tool_result 块再取纯文本——否则 tool_result 那种整个会话里最大的一块
/// 会被当成正文重复一遍，input token 直接翻倍。
fn strip_tool_parts(content: Option<&Value>) -> Option<Value> {
    match content {
        Some(Value::Array(parts)) => Some(Value::Array(
            parts
                .iter()
                .filter(|p| {
                    !matches!(
                        p.get("type").and_then(Value::as_str),
                        Some("tool_use") | Some("tool_result")
                    )
                })
                .cloned()
                .collect(),
        )),
        other => other.cloned(),
    }
}

fn arguments_of(fn_obj: Option<&Value>, call: &Value) -> String {
    let args = fn_obj
        .and_then(|f| f.get("arguments"))
        .or_else(|| call.get("arguments"));
    match args {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "{}".to_string(),
        Some(v) => v.to_string(),
    }
}

/// 一条方言消息 → 一到两条统一消息。
///
/// 拆成两条的情形：Anthropic 把 tool_result 放在 **user** 消息里（和后续的用户正文同一条）。
/// 上游要的是 role=TOOL 承载结果、role=USER 承载正文，所以这里先拆开；否则结果会跟着一条
/// 「没正文的 user」被整条丢掉——gateway 那份 JS 正是这么丢的。
fn parse_message(raw: &Value) -> Result<Vec<Message>, ParseError> {
    let m = raw.as_object().cloned().unwrap_or_default();
    let role = normalize_role(m.get("role"));
    let content = m.get("content").or_else(|| m.get("text"));
    let parts: Vec<Value> = content
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut tool_calls = Vec::new();
    if let Some(Value::Array(calls)) = m.get("tool_calls") {
        for c in calls {
            let f = c.get("function");
            tool_calls.push(ToolCall {
                id: str_of(c.get("id")),
                name: {
                    let n = str_of(f.and_then(|f| f.get("name")));
                    if n.is_empty() {
                        str_of(c.get("name"))
                    } else {
                        n
                    }
                },
                arguments: arguments_of(f, c),
            });
        }
    }
    for p in &parts {
        if p.get("type").and_then(Value::as_str) == Some("tool_use") {
            tool_calls.push(ToolCall {
                id: str_of(p.get("id")),
                name: str_of(p.get("name")),
                arguments: p
                    .get("input")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "{}".into()),
            });
        }
    }

    // 图同时记两份：跟着各自的结果走（上游分得清哪张图是哪个工具的），和整条消息的汇总
    // （给不区分结果的上游）。
    let mut tool_results = Vec::new();
    let mut tool_images = Vec::new();
    if role == Role::Tool {
        let images = extract_images(content)?;
        tool_images.extend(images.iter().cloned());
        tool_results.push(ToolResult {
            tool_call_id: str_of(m.get("tool_call_id")),
            tool_name: str_of(m.get("name")),
            text: content_to_text(content),
            is_error: false,
            images,
        });
    }
    for p in &parts {
        if p.get("type").and_then(Value::as_str) == Some("tool_result") {
            let images = extract_images(p.get("content"))?;
            tool_images.extend(images.iter().cloned());
            tool_results.push(ToolResult {
                tool_call_id: str_of(p.get("tool_use_id")),
                tool_name: String::new(),
                text: content_to_text(p.get("content")),
                is_error: p.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                images,
            });
        }
    }

    let text = if role == Role::Tool {
        String::new()
    } else {
        content_to_text(strip_tool_parts(content).as_ref())
    };
    let images = extract_images(content)?;

    let mut out = Vec::new();
    if role == Role::Tool {
        out.push(Message {
            role: Role::Tool,
            text: String::new(),
            images: tool_images,
            tool_calls: Vec::new(),
            tool_results,
            reasoning: Vec::new(),
        });
        return Ok(out);
    }
    if !tool_results.is_empty() {
        out.push(Message {
            role: Role::Tool,
            text: String::new(),
            images: tool_images,
            tool_calls: Vec::new(),
            tool_results,
            reasoning: Vec::new(),
        });
    }
    let assistant = role == Role::Assistant;
    let assistant_reasoning = if assistant {
        let mut r = reasoning_of(&parts);
        if r.is_empty() {
            if let Some(rc) = m
                .get("reasoning_content")
                .or_else(|| m.get("reasoning"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                r.push(Reasoning {
                    text: rc.to_string(),
                    signature: None,
                    redacted: None,
                });
            }
        }
        r
    } else {
        Vec::new()
    };
    let has_body = !text.trim().is_empty()
        || !images.is_empty()
        || !tool_calls.is_empty()
        || !assistant_reasoning.is_empty();
    // 只承载 tool_result 的 user 消息拆完就没剩下什么了；system 即便为空也留着（无害，
    // 上游映射会过滤），其余空消息不发。
    if has_body || role == Role::System {
        out.push(Message {
            role,
            text,
            images,
            tool_calls: if assistant { tool_calls } else { Vec::new() },
            tool_results: Vec::new(),
            reasoning: assistant_reasoning,
        });
    }
    Ok(out)
}

/// assistant 内容里的思考块。`content_to_text` 只认 `text` 字段，思考正文在 `thinking` /
/// `data` 里，不会混进正文；这里单独收，好让认得签名的上游接上自己上一轮的推理。
fn reasoning_of(parts: &[Value]) -> Vec<Reasoning> {
    let mut out = Vec::new();
    for p in parts {
        match p.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                let text = str_of(p.get("thinking"));
                let signature = p
                    .get("signature")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if !text.is_empty() || signature.is_some() {
                    out.push(Reasoning {
                        text,
                        signature,
                        redacted: None,
                    });
                }
            }
            Some("redacted_thinking") => {
                let data = str_of(p.get("data"));
                if !data.is_empty() {
                    out.push(Reasoning {
                        redacted: Some(data),
                        ..Reasoning::default()
                    });
                }
            }
            _ => {}
        }
    }
    out
}

fn parse_chat_like_messages(body: &Value) -> Result<Vec<Message>, ParseError> {
    let mut out = Vec::new();
    // Anthropic 把 system 放顶层，OpenAI 放 messages 里。两种都收。
    let sys = content_to_text(body.get("system"));
    if !sys.is_empty() {
        out.push(Message::text(Role::System, sys));
    }
    if let Some(Value::Array(list)) = body.get("messages") {
        for m in list {
            out.extend(parse_message(m)?);
        }
    }
    Ok(out)
}

fn parse_messages(dialect: Dialect, body: &Value) -> Result<Vec<Message>, ParseError> {
    match dialect {
        Dialect::OpenAiResponses => parse_responses_input(body),
        Dialect::GeminiGenerateContent => parse_gemini_messages(body),
        Dialect::OpenAiChat | Dialect::AnthropicMessages => parse_chat_like_messages(body),
    }
}

/// Responses 的 `input` 是一个异构数组：字符串、消息、函数调用、函数结果、reasoning
/// 块混在一起。工具流量在这里是独立的 input item 而不是消息内容——落到
/// `content_to_text` 会变成空串，于是每一次工具调用和每一个工具结果都被静默丢掉。
fn parse_responses_input(body: &Value) -> Result<Vec<Message>, ParseError> {
    let mut out = Vec::new();
    let instr = content_to_text(body.get("instructions"));
    if !instr.is_empty() {
        out.push(Message::text(Role::System, instr));
    }

    match body.get("input") {
        Some(Value::String(s)) => {
            if !s.trim().is_empty() {
                out.push(Message::text(Role::User, s.clone()));
            }
            return Ok(out);
        }
        Some(Value::Array(items)) if !items.is_empty() => {
            for it in items {
                out.extend(parse_responses_item(it)?);
            }
            return Ok(merge_assistant_tool_runs(out));
        }
        _ => {}
    }

    // 有些客户端对 /responses 也发 messages，按 chat 格式收下。这条分支直接返回自己
    // 拼出来的结果，不接着用上面已经塞了 instr 的 out——避免 system 消息重复一遍。
    if let Some(Value::Array(_)) = body.get("messages") {
        let synthetic = json!({
            "system": body.get("instructions").cloned().unwrap_or(Value::Null),
            "messages": body.get("messages").cloned().unwrap_or(Value::Null),
        });
        return parse_chat_like_messages(&synthetic);
    }
    Ok(out)
}

/// 工具结果大多只认 id 不带工具名（Anthropic 的 `tool_result`、Responses 的
/// `function_call_output`、OpenAI 的 `tool` 消息），而 Gemini 一类上游要求回执带上函数名，
/// 空着就是 400。按 id 从前面的调用里补上。
fn fill_tool_result_names(mut messages: Vec<Message>) -> Vec<Message> {
    let mut names: HashMap<String, String> = HashMap::new();
    for m in &mut messages {
        for c in &m.tool_calls {
            if !c.id.is_empty() && !c.name.trim().is_empty() {
                names.insert(c.id.clone(), c.name.clone());
            }
        }
        for r in &mut m.tool_results {
            if r.tool_name.trim().is_empty() {
                if let Some(name) = names.get(&r.tool_call_id) {
                    r.tool_name = name.clone();
                }
            }
        }
    }
    messages
}

/// 给没结果的工具调用补一条结果，没调用的结果改成正文。
///
/// 每家上游都要求「调用后面紧跟它的结果、结果前面一定有它的调用」，缺一边整轮 400，而且之后每一轮
/// 都带着这段历史，于是一个被打断的工具调用会让这个会话再也发不出去。客户端多半自己会补
/// （Claude Code 补一条 interrupted、Codex 补 aborted），没补的那些（中途换了客户端、手搓的历史、
/// 截断过的上下文）在这里兜住：
/// - 调用在全程都找不到结果，而且对话在它之后还在继续：在它那一串结果的末尾补一条报错的结果。
///   最后一条就是这个调用的，不补，那是客户端还没来得及执行。
/// - 结果的 id 在前面找不到调用：改成一段用户正文，内容不丢。
///
/// 空 id 不管：有的客户端只按函数名配对（Gemini 那一路），没法判断。
fn pair_tool_results(messages: Vec<Message>) -> Vec<Message> {
    let answered: HashSet<String> = messages
        .iter()
        .flat_map(|m| m.tool_results.iter())
        .map(|r| r.tool_call_id.clone())
        .filter(|id| !id.is_empty())
        .collect();
    let total = messages.len();
    let mut called: HashSet<String> = HashSet::new();
    let mut out: Vec<Message> = Vec::with_capacity(total + 1);
    // 等这一串结果走完再补的那几条。
    let mut pending: Vec<ToolResult> = Vec::new();
    let mut repaired = (0usize, 0usize);
    for (i, mut m) in messages.into_iter().enumerate() {
        if m.role != Role::Tool && !pending.is_empty() {
            out.push(synthetic_results(std::mem::take(&mut pending)));
        }
        if m.role == Role::Assistant && !m.tool_calls.is_empty() {
            called.extend(
                m.tool_calls
                    .iter()
                    .map(|c| c.id.clone())
                    .filter(|id| !id.is_empty()),
            );
            if i + 1 < total {
                for c in &m.tool_calls {
                    if !c.id.is_empty() && !answered.contains(&c.id) {
                        repaired.0 += 1;
                        pending.push(ToolResult {
                            tool_call_id: c.id.clone(),
                            tool_name: c.name.clone(),
                            text: "No result: this tool call was interrupted before it returned."
                                .into(),
                            is_error: true,
                            images: Vec::new(),
                        });
                    }
                }
            }
            out.push(m);
            continue;
        }
        if m.role == Role::Tool {
            let (kept, orphans): (Vec<ToolResult>, Vec<ToolResult>) =
                std::mem::take(&mut m.tool_results)
                    .into_iter()
                    .partition(|r| r.tool_call_id.is_empty() || called.contains(&r.tool_call_id));
            if !kept.is_empty() {
                m.tool_results = kept;
                out.push(m);
            }
            if !orphans.is_empty() {
                // 孤儿结果降级成 User 正文之前，先把上一轮未应答的工具调用兜底补齐，
                // 保证合成的 Tool 结果紧跟在 Assistant（及其已匹配的结果）之后。
                if !pending.is_empty() {
                    out.push(synthetic_results(std::mem::take(&mut pending)));
                }
                repaired.1 += orphans.len();
                let text = orphans
                    .iter()
                    .map(|r| {
                        let name = if r.tool_name.is_empty() {
                            &r.tool_call_id
                        } else {
                            &r.tool_name
                        };
                        format!("[Tool result for {name}]\n{}", r.text)
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                out.push(Message {
                    images: orphans.into_iter().flat_map(|r| r.images).collect(),
                    ..Message::text(Role::User, text)
                });
            }
            continue;
        }
        out.push(m);
    }
    if !pending.is_empty() {
        out.push(synthetic_results(pending));
    }
    if repaired != (0, 0) {
        tracing::warn!(
            unanswered = repaired.0,
            orphaned = repaired.1,
            "工具调用和结果对不上，已补齐后再发上游"
        );
    }
    out
}

fn synthetic_results(results: Vec<ToolResult>) -> Message {
    Message {
        role: Role::Tool,
        text: String::new(),
        images: Vec::new(),
        tool_calls: Vec::new(),
        tool_results: results,
        reasoning: Vec::new(),
    }
}

/// Responses 里并行的工具调用是一串相邻的 `function_call` item，各自解析成一条 assistant 消息。
/// 并回同一条：OpenAI Chat 要求一条 assistant 消息带齐这一轮的全部 `tool_calls`，后面紧跟各自的
/// tool 消息；拆成「调用 A、调用 B、结果 A、结果 B」会被整轮 400。正文后面紧跟的调用也并进去。
fn merge_assistant_tool_runs(messages: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    for m in messages {
        let pure_calls = m.role == Role::Assistant
            && !m.tool_calls.is_empty()
            && m.text.trim().is_empty()
            && m.images.is_empty()
            && m.reasoning.is_empty();
        if pure_calls {
            if let Some(prev) = out.last_mut().filter(|p| p.role == Role::Assistant) {
                prev.tool_calls.extend(m.tool_calls);
                continue;
            }
        }
        out.push(m);
    }
    out
}

/// 一个 Responses input item → 零到一条统一消息。
fn parse_responses_item(it: &Value) -> Result<Vec<Message>, ParseError> {
    if let Value::String(s) = it {
        if s.is_empty() {
            return Ok(Vec::new());
        }
        return Ok(vec![Message::text(Role::User, s.clone())]);
    }
    let Some(o) = it.as_object() else {
        return Ok(Vec::new());
    };
    let t = o.get("type").and_then(Value::as_str).unwrap_or("");

    // reasoning 是上游自己的思考记录，回传给它没有意义；additional_tools 是工具声明，
    // 由 parse_tools 处理；item_reference 指向只存在服务端的历史条目，我们是无状态
    // 转发拿不到——parse_request 会在更早的地方就直接拒收带 item_reference 的请求，
    // 这里跳过是留给「万一没被拒收」的兜底。
    if matches!(t, "additional_tools" | "reasoning" | "item_reference") {
        return Ok(Vec::new());
    }

    let call_id = || -> String {
        let c = str_of(o.get("call_id"));
        if c.is_empty() {
            str_of(o.get("id"))
        } else {
            c
        }
    };

    if t == "function_call" || t == "custom_tool_call" {
        let arguments = if t == "custom_tool_call" {
            // 语法工具没有 JSON 参数，只有一段原文；用声明时套的壳（见 parse_tools）
            // 反着包一层，序列化到上游的形状就和普通函数调用一致了。
            let input = o
                .get("input")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            json!({ "input": input }).to_string()
        } else {
            arguments_of(None, it)
        };
        return Ok(vec![Message {
            role: Role::Assistant,
            text: String::new(),
            images: Vec::new(),
            tool_calls: vec![ToolCall {
                id: call_id(),
                name: str_of(o.get("name")),
                arguments,
            }],
            tool_results: Vec::new(),
            reasoning: Vec::new(),
        }]);
    }

    if t == "function_call_output" || t == "custom_tool_call_output" {
        let output = o.get("output").or_else(|| o.get("result"));
        let text = content_to_text(output);
        // output 也可以是内容数组（input_text / input_image），截图类工具的图就在这里。
        let images = extract_images(output)?;
        return Ok(vec![Message {
            role: Role::Tool,
            text: String::new(),
            images: images.clone(),
            tool_calls: Vec::new(),
            tool_results: vec![ToolResult {
                tool_call_id: call_id(),
                tool_name: String::new(),
                text,
                is_error: false,
                images,
            }],
            reasoning: Vec::new(),
        }]);
    }

    // 图片 / 文件有时不裹在 message 里，直接就是一个 input item。
    if matches!(
        t,
        "input_image"
            | "image_url"
            | "image"
            | "input_audio"
            | "audio"
            | "video"
            | "document"
            | "file"
            | "input_file"
    ) {
        let imgs = extract_images(Some(&Value::Array(vec![it.clone()])))?;
        if let Some(img) = imgs.into_iter().next() {
            return Ok(vec![Message {
                images: vec![img],
                ..Message::text(Role::User, "")
            }]);
        }
        let doc_text = content_to_text(Some(it));
        if !doc_text.is_empty() {
            return Ok(vec![Message::text(Role::User, doc_text)]);
        }
        return Ok(Vec::new());
    }

    // 剩下走通用 message 形态：`{ type: "message", role, content }` 或裸的
    // `{ role, content }`（Responses 的 input item 常常没有 type 字段）。
    let content = o.get("content").or_else(|| o.get("text"));
    let text = content_to_text(content);
    let images = extract_images(content)?;
    if !text.is_empty() || !images.is_empty() {
        return Ok(vec![Message {
            images,
            ..Message::text(normalize_role(o.get("role")), text)
        }]);
    }

    // 剩下的是我们不认识的 item：托管工具调用（web_search_call、computer_call…）之类。
    // 静默吞掉会让模型以为那件事没发生过，但总比塞一条空消息把上游整轮请求送 400 强，
    // 至少打日志留个痕迹。
    if !t.is_empty() {
        tracing::warn!(item_type = %t, "Responses input 里有不认识的 item，已跳过");
    }
    Ok(Vec::new())
}

/// 客户端指望我们替它记着上一轮，而我们记不住。
///
/// Responses 的服务端状态（`store: true` + `previous_response_id`）意味着客户端只发
/// 这一轮的新内容，历史由服务端补齐；`item_reference` 更直接，指向一条只存在于
/// 服务端的历史条目。我们是无状态转发，两样都补不了。
///
/// 判据是历史在不在，不是字段在不在：有些客户端两样都发（带上 id 同时也带 input items 数组
/// 或显式 `store: false`），那种情况下这个字段无害，忽略就好。
fn missing_history_message(dialect: Dialect, body: &Value) -> Option<String> {
    if dialect != Dialect::OpenAiResponses {
        return None;
    }
    let tail =
        "本服务是无状态转发，不保存会话状态。请改为 store: false 并在 input 里带上完整对话历史\
（Codex 默认就是这样）——否则模型每轮都看不到自己上一轮的输出，会把同一段话反复重说。";
    let input = body.get("input").and_then(Value::as_array);

    if let Some(items) = input {
        if items
            .iter()
            .any(|it| it.get("type").and_then(Value::as_str) == Some("item_reference"))
        {
            return Some(format!(
                "input 里用了 item_reference 引用服务端保存的历史条目。{tail}"
            ));
        }
    }

    let prev = body
        .get("previous_response_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if prev.is_empty() {
        return None;
    }

    if body.get("store").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    if input.is_some_and(|items| !items.is_empty()) {
        return None;
    }
    if body
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|msgs| !msgs.is_empty())
    {
        return None;
    }

    Some(format!(
        "previous_response_id 需要服务端保存会话状态。{tail}"
    ))
}

/// 语法工具声明给上游时套的壳。
///
/// `type: "custom"` 的工具带的是一份语法定义（Codex 的 exec / apply_patch 用 lark），不是 JSON Schema，
/// 而上游一律只认 Schema。用一个自由文本字段把它放过去，回程由序列化层拆壳还原成
/// `custom_tool_call`（`ToolDef::grammar`）。怎么写由工具自己的 description 约定——那段
/// 文字本来就是给模型看的。
fn grammar_tool_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "input": {
                "type": "string",
                "description": "Raw tool input, written exactly in the syntax this tool documents.",
            }
        },
        "required": ["input"],
    })
}

/// Responses 的默认命名空间。Codex 的 `ToolName::is_default_namespace` 也这么判；
/// 落在这里的工具回程不带 namespace 字段，和 OpenAI 官方行为一致。
const DEFAULT_TOOL_NAMESPACE: &str = "functions";

fn parse_tools(dialect: Dialect, body: &Value) -> Vec<ToolDef> {
    let mut out: Vec<ToolDef> = Vec::new();
    // 工具名 → 声明它的命名空间（只为重名时把两边都写进日志）。
    let mut seen: HashMap<String, String> = HashMap::new();

    fn walk(
        list: Option<&Value>,
        ns: &str,
        out: &mut Vec<ToolDef>,
        seen: &mut HashMap<String, String>,
    ) {
        let Some(Value::Array(items)) = list else {
            return;
        };
        for t in items {
            let Value::Object(t) = t else { continue };
            // 命名空间壳：{ type: "namespace", name, tools: [...] }。真东西在下一层，
            // 但壳的名字要带下去——回程的调用得原样带回这个命名空间。
            if t.get("tools").map(Value::is_array).unwrap_or(false) {
                let inner = t
                    .get("name")
                    .or_else(|| t.get("namespace"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(ns);
                walk(t.get("tools"), inner, out, seen);
                continue;
            }
            let (name, description, parameters, grammar) =
                match (t.get("type").and_then(Value::as_str), t.get("function")) {
                    // OpenAI Chat：{ type: "function", function: { name, description, parameters } }
                    (Some("function"), Some(f)) => (
                        str_of(f.get("name")),
                        str_of(f.get("description")),
                        f.get("parameters").cloned(),
                        false,
                    ),
                    // Responses 的语法工具：参数形状由 grammar_tool_schema 顶上，并将 Lark 语法附入描述。
                    (Some("custom"), _) => {
                        let mut desc = str_of(t.get("description"));
                        if let Some(fmt) = t.get("format").and_then(Value::as_object) {
                            let definition = str_of(fmt.get("definition"));
                            let syntax = str_of(fmt.get("syntax"));
                            if !definition.trim().is_empty() {
                                let label = if syntax.trim().is_empty() {
                                    "custom"
                                } else {
                                    syntax.trim()
                                };
                                if desc.is_empty() {
                                    desc = format!("Input format ({label} grammar):\n{definition}");
                                } else {
                                    desc = format!(
                                        "{desc}\n\nInput format ({label} grammar):\n{definition}"
                                    );
                                }
                            }
                        }
                        (
                            str_of(t.get("name")),
                            desc,
                            Some(grammar_tool_schema()),
                            true,
                        )
                    }
                    // Responses 扁平形态 / Anthropic：{ name, description, parameters | input_schema }
                    _ => (
                        str_of(t.get("name")),
                        str_of(t.get("description")),
                        t.get("input_schema")
                            .or_else(|| t.get("parameters"))
                            .cloned(),
                        false,
                    ),
                };
            let name = name.trim().to_string();
            if name.is_empty() {
                continue;
            }
            // 同名只留第一个：原样发上去上游直接 400「duplicate function name」，整轮废掉。
            // 但不能悄悄留——被吞的那个模型永远调不到，表现成「时好时坏」。
            if let Some(prev) = seen.insert(name.clone(), ns.to_string()) {
                tracing::warn!(
                    tool = %name,
                    first = %if prev.is_empty() { "顶层" } else { prev.as_str() },
                    dropped = %if ns.is_empty() { "顶层" } else { ns },
                    "工具重名，已丢弃后一个"
                );
                continue;
            }
            out.push(ToolDef {
                name,
                description,
                parameters: match parameters {
                    Some(v @ Value::Object(_)) => v,
                    _ => Value::Object(Default::default()),
                },
                grammar,
                namespace: if ns.is_empty() || ns == DEFAULT_TOOL_NAMESPACE {
                    None
                } else {
                    Some(ns.to_string())
                },
            });
        }
    }

    walk(body.get("tools"), "", &mut out, &mut seen);

    // Responses 把额外工具塞在 input 里，别漏。Codex 只在这里声明工具，顶层 tools 是空的。
    if dialect == Dialect::OpenAiResponses {
        if let Some(Value::Array(items)) = body.get("input") {
            for it in items {
                if it.get("type").and_then(Value::as_str) == Some("additional_tools") {
                    walk(it.get("tools"), "", &mut out, &mut seen);
                }
            }
        }
    }
    out
}

/// Anthropic 是 `{ type: any | tool | auto | none, name }`，OpenAI 是字符串或
/// `{ type: function, function: { name } }`。指名的要校验确实声明过——指一个上游不认识的
/// 函数会换来 400，而这轮本来只要退化成 auto 就能跑完。
fn parse_tool_choice(body: &Value, tools: &[ToolDef]) -> ToolChoice {
    let named = |name: Option<&Value>| -> ToolChoice {
        let n = str_of(name).trim().to_string();
        if !n.is_empty() && tools.iter().any(|t| t.name == n) {
            return ToolChoice::Tool(n);
        }
        if !n.is_empty() {
            tracing::warn!(tool = %n, "tool_choice 指定了没声明的工具，退化成 auto");
        }
        ToolChoice::Auto
    };
    match body.get("tool_choice") {
        None | Some(Value::Null) => ToolChoice::Auto,
        Some(Value::String(s)) => match s.as_str() {
            "none" => ToolChoice::None,
            "required" | "any" => ToolChoice::Required,
            "auto" => ToolChoice::Auto,
            // 有客户端把工具名直接当字符串给。
            other => named(Some(&Value::String(other.to_string()))),
        },
        Some(Value::Object(o)) => match o.get("type").and_then(Value::as_str) {
            Some("none") => ToolChoice::None,
            Some("any") | Some("required") => ToolChoice::Required,
            Some("auto") => ToolChoice::Auto,
            Some("tool") | Some("function") | Some("custom") => named(
                o.get("name")
                    .or_else(|| o.get("function").and_then(|f| f.get("name"))),
            ),
            _ => ToolChoice::Auto,
        },
        _ => ToolChoice::Auto,
    }
}

fn parse_sampling(dialect: Dialect, body: &Value) -> Sampling {
    if dialect == Dialect::GeminiGenerateContent {
        let cfg = body
            .get("generationConfig")
            .or_else(|| body.get("generation_config"));
        let stop_sequences =
            match cfg.and_then(|c| c.get("stopSequences").or_else(|| c.get("stop_sequences"))) {
                Some(Value::String(s)) => vec![s.clone()],
                Some(Value::Array(a)) => a
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            };
        let max_output_tokens = cfg
            .and_then(|c| {
                c.get("maxOutputTokens")
                    .or_else(|| c.get("max_output_tokens"))
            })
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(|n| n as u32);
        let temperature = cfg
            .and_then(|c| c.get("temperature"))
            .and_then(Value::as_f64)
            .map(|n| n as f32);
        let top_p = cfg
            .and_then(|c| c.get("topP").or_else(|| c.get("top_p")))
            .and_then(Value::as_f64)
            .map(|n| n as f32);
        return Sampling {
            max_output_tokens,
            temperature,
            top_p,
            stop_sequences,
        };
    }
    let raw_stop = match dialect {
        Dialect::AnthropicMessages => body.get("stop_sequences"),
        Dialect::OpenAiChat | Dialect::OpenAiResponses | Dialect::GeminiGenerateContent => {
            body.get("stop")
        }
    };
    let stop_sequences = match raw_stop {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    let max_output_tokens = ["max_output_tokens", "max_tokens", "max_completion_tokens"]
        .iter()
        .find_map(|k| body.get(*k).and_then(Value::as_f64))
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n as u32);
    let f32_of = |k: &str| body.get(k).and_then(Value::as_f64).map(|n| n as f32);
    Sampling {
        max_output_tokens,
        temperature: f32_of("temperature"),
        top_p: f32_of("top_p"),
        stop_sequences,
    }
}

/// 上游对话缓存的键。同一会话的每一轮必须算出同一个键，第二轮才能命中第一轮写下的前缀。
///
/// 顺序：
/// 1. 客户端显式给的会话号（头、`conversation_id`、`previous_response_id`、`user`）。
/// 2. Claude Code 放在 `metadata.user_id` 里的 `session_id`。它从第一轮就在，而且每轮不变。
///    不用整段 `user_id`，也不用里面的 `device_id`：那是这台机器的，同机所有会话会撞成一个键。
/// 3. 都没有，就哈希开场：第一条 assistant 之前的 system，加上那里的前两条 user。
///    跟在 assistant 后面的追问不参与——把它算进去的话，第一轮还没有这条，第二轮键就变了，
///    缓存要到第三轮才接得上。assistant 之前的第二条 user 仍然要算：Claude Code 的第一条
///    user 经常是一段所有会话共用的 caveat，只哈希它会让不同会话撞车。
/// **必须带上模型**：缓存按（账号 × 模型 × 对话）存，换了模型本来就命不中。
#[allow(clippy::doc_lazy_continuation)]
fn conversation_key(
    body: &Value,
    explicit: Option<&str>,
    messages: &[Message],
    model: &str,
) -> String {
    let given = explicit
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ["conversation_id", "previous_response_id", "user"]
                .iter()
                .find_map(|k| body.get(*k).and_then(Value::as_str))
                .map(str::to_string)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| session_id_from_metadata(body));
    if let Some(g) = given {
        return format!("{model}:{g}");
    }
    let seed: String = opening_seed(messages).chars().take(4096).collect();
    let h = crate::identity::sha256_hex(seed.as_bytes());
    format!("{model}:{}", &h[..16])
}

/// `metadata.user_id` 里的会话号。Claude Code 把它做成 JSON 字符串，字段是
/// `device_id` / `account_uuid` / `session_id`。只认非空的 `session_id`。
fn session_id_from_metadata(body: &Value) -> Option<String> {
    let uid = body.get("metadata")?.get("user_id")?;
    let sid = match uid {
        Value::Object(o) => o
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        Value::String(s) => {
            let parsed = serde_json::from_str::<Value>(s).ok()?;
            parsed
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        }
        _ => None,
    }?;
    let sid = sid.trim();
    if sid.is_empty() {
        None
    } else {
        Some(sid.to_string())
    }
}

/// 开场文本。第一条 assistant（或工具结果）之前的 system / user 才算；user 最多两条。
fn opening_seed(messages: &[Message]) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut users = 0usize;
    for m in messages {
        if matches!(m.role, Role::Assistant | Role::Tool) {
            break;
        }
        if m.text.trim().is_empty() {
            continue;
        }
        match m.role {
            Role::System => parts.push(m.text.as_str()),
            Role::User if users < 2 => {
                parts.push(m.text.as_str());
                users += 1;
            }
            _ => {}
        }
    }
    parts.join("\n\u{0}\n")
}

/// 去掉路径或 body 里的可选 `"models/"` 前缀（大小写不敏感，只剥一层），保留通道前缀如
/// `"models/qwen-code/qwen3-coder-plus"` → `"qwen-code/qwen3-coder-plus"`。
fn normalize_gemini_model(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('/');
    let stripped = match trimmed.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("models/") => &trimmed[7..],
        _ => trimmed,
    };
    stripped.trim().to_string()
}

/// 将 Gemini Protobuf Schema 中的大写 `"type"`（`OBJECT` / `STRING` 等）规范化为小写 JSON Schema。
fn normalize_gemini_schema(v: Value) -> Value {
    match v {
        Value::Object(map) => {
            let out = map
                .into_iter()
                .map(|(k, val)| {
                    let next = if k == "type" {
                        match val {
                            Value::String(s) => match s.as_str() {
                                "OBJECT" | "STRING" | "NUMBER" | "INTEGER" | "BOOLEAN"
                                | "ARRAY" | "NULL" => Value::String(s.to_ascii_lowercase()),
                                _ => Value::String(s),
                            },
                            other => normalize_gemini_schema(other),
                        }
                    } else if matches!(k.as_str(), "properties" | "$defs" | "definitions") {
                        match val {
                            Value::Object(props) => Value::Object(
                                props
                                    .into_iter()
                                    .map(|(pk, pv)| (pk, normalize_gemini_schema(pv)))
                                    .collect(),
                            ),
                            other => normalize_gemini_schema(other),
                        }
                    } else if matches!(
                        k.as_str(),
                        "items"
                            | "anyOf"
                            | "oneOf"
                            | "allOf"
                            | "additionalProperties"
                            | "prefixItems"
                    ) {
                        normalize_gemini_schema(val)
                    } else {
                        val
                    };
                    (k, next)
                })
                .collect();
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(normalize_gemini_schema).collect())
        }
        other => other,
    }
}

fn gemini_parts_text(parts: &[Value]) -> String {
    parts
        .iter()
        .filter(|p| p.get("thought").and_then(Value::as_bool) != Some(true))
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_gemini_system_instruction(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => gemini_parts_text(parts),
        Some(Value::Object(o)) => {
            if let Some(Value::Array(parts)) = o.get("parts") {
                gemini_parts_text(parts)
            } else {
                str_of(o.get("text"))
            }
        }
        _ => String::new(),
    }
}

fn parse_gemini_inline_data(
    obj: &serde_json::Map<String, Value>,
) -> Result<Option<ImageInput>, ParseError> {
    let raw_data = str_of(obj.get("data"));
    let data = raw_data.trim();
    if data.is_empty() {
        return Ok(None);
    }
    let mime = obj
        .get("mimeType")
        .or_else(|| obj.get("mime_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if data
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
    {
        if let Some((meta, payload)) = data[5..].split_once(',') {
            let meta_trimmed = meta.trim();
            if let Some(tail_start) = meta_trimmed.len().checked_sub(7) {
                if meta_trimmed
                    .get(tail_start..)
                    .is_some_and(|s| s.eq_ignore_ascii_case(";base64"))
                {
                    let data_mime = meta_trimmed[..tail_start].trim();
                    return Ok(Some(ImageInput {
                        data: payload.to_string(),
                        mime_type: if data_mime.is_empty() {
                            mime.unwrap_or("image/png").to_string()
                        } else {
                            data_mime.to_string()
                        },
                    }));
                }
            }
        }
        return Ok(None);
    }
    if data
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || data
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return Err(ParseError::ImageUrlUnsupported(data.to_string()));
    }
    Ok(Some(ImageInput {
        data: data.to_string(),
        mime_type: mime.unwrap_or("image/png").to_string(),
    }))
}

fn gemini_call_args(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "{}".to_string(),
        Some(other) => other.to_string(),
    }
}

fn gemini_response_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn parse_gemini_messages(body: &Value) -> Result<Vec<Message>, ParseError> {
    let mut out = Vec::new();
    let sys = parse_gemini_system_instruction(
        body.get("systemInstruction")
            .or_else(|| body.get("system_instruction")),
    );
    if !sys.trim().is_empty() {
        out.push(Message::text(Role::System, sys));
    }

    let Some(Value::Array(contents)) = body.get("contents") else {
        return Ok(out);
    };

    let mut next_call_seq = 0usize;
    let mut next_orphan_seq = 0usize;
    let mut used_ids: HashSet<String> = HashSet::new();
    // 预登记所有显式 functionCall.id，避免前面生成的 call_{N} 与后面的显式 ID 撞车。
    for content in contents {
        let Some(obj) = content.as_object() else {
            continue;
        };
        if !obj
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("model"))
        {
            continue;
        }
        let Some(Value::Array(parts)) = obj.get("parts") else {
            continue;
        };
        for part in parts {
            let Some(p) = part.as_object() else {
                continue;
            };
            if p.get("thought").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(Value::Object(fc)) =
                p.get("functionCall").or_else(|| p.get("function_call"))
            {
                if let Some(id) = fc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    used_ids.insert(id.to_string());
                }
            }
        }
    }
    let mut pending_by_name: HashMap<String, VecDeque<String>> = HashMap::new();
    let mut pending_name_by_id: HashMap<String, String> = HashMap::new();

    for content in contents {
        let Some(obj) = content.as_object() else {
            continue;
        };
        let role_raw = obj
            .get("role")
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase);
        let Some(Value::Array(parts)) = obj.get("parts") else {
            continue;
        };

        match role_raw.as_deref() {
            Some("system") => {
                let text = gemini_parts_text(parts);
                if !text.trim().is_empty() {
                    out.push(Message::text(Role::System, text));
                }
            }
            Some("model") => {
                // 新一轮 model 开始时清空上一轮未匹配的调用队列，避免跨轮错配。
                pending_by_name.clear();
                pending_name_by_id.clear();
                let mut text_parts = Vec::new();
                let mut tool_calls = Vec::new();
                for part in parts {
                    let Some(p) = part.as_object() else {
                        continue;
                    };
                    if p.get("thought").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        if !t.is_empty() {
                            text_parts.push(t.to_string());
                        }
                    }
                    if let Some(Value::Object(fc)) =
                        p.get("functionCall").or_else(|| p.get("function_call"))
                    {
                        let name = str_of(fc.get("name")).trim().to_string();
                        if name.is_empty() {
                            continue;
                        }
                        let explicit_id = fc
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let id = match explicit_id {
                            Some(id) => id,
                            None => loop {
                                next_call_seq += 1;
                                let candidate = format!("call_{next_call_seq}");
                                if used_ids.insert(candidate.clone()) {
                                    break candidate;
                                }
                            },
                        };
                        pending_by_name
                            .entry(name.clone())
                            .or_default()
                            .push_back(id.clone());
                        pending_name_by_id.insert(id.clone(), name.clone());
                        tool_calls.push(ToolCall {
                            id,
                            name,
                            arguments: gemini_call_args(fc.get("args")),
                        });
                    }
                }
                let text = text_parts.join("\n");
                if !text.trim().is_empty() || !tool_calls.is_empty() {
                    out.push(Message {
                        role: Role::Assistant,
                        text,
                        images: Vec::new(),
                        tool_calls,
                        tool_results: Vec::new(),
                        reasoning: Vec::new(),
                    });
                }
            }
            _ => {
                // "user"（含缺省）或旧式 "function" 角色。
                let mut text_parts = Vec::new();
                let mut images = Vec::new();
                let mut tool_results = Vec::new();
                let mut has_function_response = false;
                for part in parts {
                    let Some(p) = part.as_object() else {
                        continue;
                    };
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        if !t.is_empty() {
                            text_parts.push(t.to_string());
                        }
                    }
                    if let Some(Value::Object(inline)) =
                        p.get("inlineData").or_else(|| p.get("inline_data"))
                    {
                        if let Some(img) = parse_gemini_inline_data(inline)? {
                            images.push(img);
                        }
                    }
                    if let Some(Value::Object(fr)) = p
                        .get("functionResponse")
                        .or_else(|| p.get("function_response"))
                    {
                        has_function_response = true;
                        let name = str_of(fr.get("name")).trim().to_string();
                        let explicit_id = fr
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let call_id = match explicit_id {
                            Some(id) => {
                                let owner = pending_name_by_id
                                    .remove(&id)
                                    .or_else(|| (!name.is_empty()).then(|| name.clone()));
                                if let Some(owner_name) = owner {
                                    if let Some(queue) = pending_by_name.get_mut(&owner_name) {
                                        if let Some(pos) = queue.iter().position(|q| q == &id) {
                                            queue.remove(pos);
                                        }
                                    }
                                }
                                id
                            }
                            None => {
                                match pending_by_name.get_mut(&name).and_then(VecDeque::pop_front) {
                                    Some(id) => {
                                        pending_name_by_id.remove(&id);
                                        id
                                    }
                                    None => loop {
                                        next_orphan_seq += 1;
                                        let candidate = format!("orphan_gemini_{next_orphan_seq}");
                                        if used_ids.insert(candidate.clone()) {
                                            break candidate;
                                        }
                                    },
                                }
                            }
                        };
                        let mut fr_images = Vec::new();
                        if let Some(Value::Array(fr_parts)) = fr.get("parts") {
                            for fr_part in fr_parts {
                                let Some(fp) = fr_part.as_object() else {
                                    continue;
                                };
                                if let Some(Value::Object(inline)) =
                                    fp.get("inlineData").or_else(|| fp.get("inline_data"))
                                {
                                    if let Some(img) = parse_gemini_inline_data(inline)? {
                                        fr_images.push(img);
                                    }
                                }
                            }
                        }
                        tool_results.push(ToolResult {
                            tool_call_id: call_id,
                            tool_name: name,
                            text: gemini_response_text(fr.get("response")),
                            is_error: false,
                            images: fr_images,
                        });
                    }
                }
                if !has_function_response {
                    pending_by_name.clear();
                    pending_name_by_id.clear();
                }
                if !tool_results.is_empty() {
                    out.push(Message {
                        role: Role::Tool,
                        text: String::new(),
                        images: Vec::new(),
                        tool_calls: Vec::new(),
                        tool_results,
                        reasoning: Vec::new(),
                    });
                }
                let text = text_parts.join("\n");
                if !text.trim().is_empty() || !images.is_empty() {
                    out.push(Message {
                        role: Role::User,
                        text,
                        images,
                        tool_calls: Vec::new(),
                        tool_results: Vec::new(),
                        reasoning: Vec::new(),
                    });
                }
            }
        }
    }
    Ok(out)
}

fn parse_gemini_tools(body: &Value) -> Vec<ToolDef> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let Some(Value::Array(tools)) = body.get("tools") else {
        return out;
    };
    for entry in tools {
        let Some(Value::Array(decls)) = entry
            .get("functionDeclarations")
            .or_else(|| entry.get("function_declarations"))
        else {
            continue;
        };
        for decl in decls {
            let Some(d) = decl.as_object() else {
                continue;
            };
            let name = str_of(d.get("name")).trim().to_string();
            if name.is_empty() {
                continue;
            }
            if !seen.insert(name.clone()) {
                tracing::warn!(tool = %name, "Gemini functionDeclarations 重名，已丢弃后一个");
                continue;
            }
            let parameters = d
                .get("parameters")
                .or_else(|| d.get("parametersJsonSchema"))
                .or_else(|| d.get("parameters_json_schema"))
                .cloned()
                .map(normalize_gemini_schema)
                .filter(Value::is_object)
                .unwrap_or_else(|| Value::Object(Default::default()));
            out.push(ToolDef {
                name,
                description: str_of(d.get("description")),
                parameters,
                grammar: false,
                namespace: None,
            });
        }
    }
    out
}

fn parse_gemini_tool_choice(body: &Value, tools: &[ToolDef]) -> ToolChoice {
    let fcc = body
        .get("toolConfig")
        .or_else(|| body.get("tool_config"))
        .and_then(|tc| {
            tc.get("functionCallingConfig")
                .or_else(|| tc.get("function_calling_config"))
        })
        .and_then(Value::as_object);
    let Some(fcc) = fcc else {
        return ToolChoice::Auto;
    };
    let mode = fcc
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .map(str::to_ascii_uppercase);
    match mode.as_deref() {
        Some("NONE") => ToolChoice::None,
        Some("ANY") => {
            if let Some(Value::Array(allowed)) = fcc
                .get("allowedFunctionNames")
                .or_else(|| fcc.get("allowed_function_names"))
            {
                if allowed.len() == 1 {
                    if let Some(name) = allowed[0].as_str().map(str::trim) {
                        if !name.is_empty() && tools.iter().any(|t| t.name == name) {
                            return ToolChoice::Tool(name.to_string());
                        }
                    }
                }
            }
            ToolChoice::Required
        }
        _ => ToolChoice::Auto,
    }
}

fn parse_gemini_value(
    model_from_path: &str,
    stream: bool,
    body: &Value,
    explicit_conversation: Option<&str>,
) -> Result<ParsedRequest, ParseError> {
    let messages = pair_tool_results(fill_tool_result_names(parse_gemini_messages(body)?));
    if !messages
        .iter()
        .any(|m| m.role != Role::System || !m.text.trim().is_empty())
    {
        return Err(ParseError::NoMessages);
    }
    let tools = parse_gemini_tools(body);
    let tool_choice = parse_gemini_tool_choice(body, &tools);
    let sampling = parse_sampling(Dialect::GeminiGenerateContent, body);
    let path_model = normalize_gemini_model(model_from_path);
    let model = if path_model.is_empty() {
        normalize_gemini_model(&str_of(body.get("model")))
    } else {
        path_model
    };
    let conversation_id = conversation_key(body, explicit_conversation, &messages, &model);
    Ok(ParsedRequest {
        request: ChatRequest {
            model,
            messages,
            tools,
            tool_choice,
            sampling,
            conversation_id: Some(conversation_id),
            raw_responses: None,
            client_headers: Default::default(),
            raw_inbound: Some(RawInbound {
                dialect: Dialect::GeminiGenerateContent,
                body: std::sync::Arc::new(body.clone()),
                stream,
                headers: Vec::new(),
            }),
        },
        stream,
    })
}

/// 解析原生 Google Gemini `/v1beta/models/{model}:{action}` 请求体。
pub fn parse_gemini_request(
    model_from_path: &str,
    stream: bool,
    bytes: &[u8],
) -> Result<ParsedRequest, ParseError> {
    let body: Value =
        serde_json::from_slice(bytes).map_err(|e| ParseError::InvalidJson(e.to_string()))?;
    parse_gemini_value(model_from_path, stream, &body, None)
}

/// 解析一次请求。`explicit_conversation` 来自 `x-conversation-id` 头。
pub fn parse_request(
    dialect: Dialect,
    body: &Value,
    explicit_conversation: Option<&str>,
) -> Result<ParsedRequest, ParseError> {
    if dialect == Dialect::GeminiGenerateContent {
        return parse_gemini_value("", false, body, explicit_conversation);
    }
    if let Some(m) = missing_history_message(dialect, body) {
        return Err(ParseError::MissingHistory(m));
    }
    let messages = pair_tool_results(fill_tool_result_names(parse_messages(dialect, body)?));
    if !messages
        .iter()
        .any(|m| m.role != Role::System || !m.text.trim().is_empty())
    {
        return Err(ParseError::NoMessages);
    }
    let tools = parse_tools(dialect, body);
    let tool_choice = parse_tool_choice(body, &tools);
    let sampling = parse_sampling(dialect, body);
    let model = str_of(body.get("model")).trim().to_string();
    let conversation_id = conversation_key(body, explicit_conversation, &messages, &model);
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    Ok(ParsedRequest {
        request: ChatRequest {
            model,
            messages,
            tools,
            tool_choice,
            sampling,
            conversation_id: Some(conversation_id),
            // 由 server 决定要不要附原始体（只有 ChatGPT 通道的 Responses 请求要）与客户端头。
            raw_responses: None,
            client_headers: Default::default(),
            raw_inbound: Some(RawInbound {
                dialect,
                body: std::sync::Arc::new(body.clone()),
                stream,
                headers: Vec::new(),
            }),
        },
        stream,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openai(body: Value) -> ParsedRequest {
        parse_request(Dialect::OpenAiChat, &body, None).unwrap()
    }
    fn anthropic(body: Value) -> ParsedRequest {
        parse_request(Dialect::AnthropicMessages, &body, None).unwrap()
    }
    fn responses(body: Value) -> ParsedRequest {
        parse_request(Dialect::OpenAiResponses, &body, None).unwrap()
    }

    #[test]
    fn an_interrupted_tool_call_gets_an_error_result_so_the_session_can_go_on() {
        let p = anthropic(json!({
            "model": "m",
            "messages": [
                { "role": "user", "content": "read both" },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "toolu_1", "name": "Read", "input": { "path": "a" } },
                    { "type": "tool_use", "id": "toolu_2", "name": "Read", "input": { "path": "b" } }
                ] },
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_1", "content": "a body" },
                    { "type": "text", "text": "never mind, stop" }
                ] }
            ]
        }));
        let roles: Vec<Role> = p.request.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![
                Role::User,
                Role::Assistant,
                Role::Tool,
                Role::Tool,
                Role::User
            ],
            "补的那条紧跟在真结果后面、用户正文前面"
        );
        let filled = &p.request.messages[3].tool_results[0];
        assert_eq!(filled.tool_call_id, "toolu_2");
        assert_eq!(filled.tool_name, "Read");
        assert!(filled.is_error);
        assert_eq!(p.request.messages[2].tool_results[0].text, "a body");
    }

    #[test]
    fn a_result_without_its_call_becomes_text_and_a_trailing_call_is_left_alone() {
        let p = openai(json!({
            "model": "m",
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "tool", "tool_call_id": "call_gone", "content": "42" },
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "call_1", "type": "function", "function": { "name": "ls", "arguments": "{}" } }
                ] }
            ]
        }));
        let m = &p.request.messages;
        assert_eq!(m.len(), 3);
        assert_eq!(m[1].role, Role::User);
        assert!(m[1].text.contains("42"), "{:?}", m[1].text);
        assert!(m[1].tool_results.is_empty());
        // 最后一条就是调用：客户端还没执行，不补。
        assert_eq!(m[2].role, Role::Assistant);
        assert!(m.iter().all(|x| x.tool_results.iter().all(|r| !r.is_error)));
    }

    #[test]
    fn a_well_formed_conversation_is_not_touched() {
        let r = responses(json!({
            "model": "m",
            "input": [
                { "role": "user", "content": "go" },
                { "type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}" },
                { "type": "function_call", "call_id": "c2", "name": "shell", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "c1", "output": "ok 1" },
                { "type": "function_call_output", "call_id": "c2", "output": "ok 2" },
                { "role": "user", "content": "thanks" }
            ]
        }));
        let m = &r.request.messages;
        assert_eq!(m.len(), 5);
        assert_eq!(m[1].tool_calls.len(), 2);
        assert!(m
            .iter()
            .flat_map(|x| x.tool_results.iter())
            .all(|r| !r.is_error && r.text.starts_with("ok")));
    }

    #[test]
    fn tool_results_learn_their_tool_name_from_the_call() {
        // Anthropic 的 tool_result 只带 id；Gemini 要求回执带函数名，空着就 400。
        let p = anthropic(json!({
            "model": "m",
            "messages": [
                { "role": "user", "content": "read it" },
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "toolu_1", "name": "Read", "input": { "path": "a" } }
                ] },
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_1", "content": "file body" }
                ] }
            ]
        }));
        let result = p
            .request
            .messages
            .iter()
            .flat_map(|m| m.tool_results.iter())
            .next()
            .unwrap();
        assert_eq!(result.tool_name, "Read");

        let r = responses(json!({
            "model": "m",
            "input": [
                { "type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "c1", "output": "ok" }
            ]
        }));
        let result = r
            .request
            .messages
            .iter()
            .flat_map(|m| m.tool_results.iter())
            .next()
            .unwrap();
        assert_eq!(result.tool_name, "shell");
    }

    #[test]
    fn parallel_responses_calls_become_one_assistant_turn() {
        let r = responses(json!({
            "model": "m",
            "input": [
                { "role": "user", "content": "check both" },
                { "type": "message", "role": "assistant",
                  "content": [{ "type": "output_text", "text": "on it" }] },
                { "type": "function_call", "call_id": "a", "name": "read", "arguments": "{}" },
                { "type": "function_call", "call_id": "b", "name": "read", "arguments": "{}" },
                { "type": "function_call_output", "call_id": "a", "output": "A" },
                { "type": "function_call_output", "call_id": "b", "output": "B" }
            ]
        }));
        let roles: Vec<Role> = r.request.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![Role::User, Role::Assistant, Role::Tool, Role::Tool]
        );
        let turn = &r.request.messages[1];
        assert_eq!(turn.text, "on it");
        let ids: Vec<&str> = turn.tool_calls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b"]);
    }

    #[test]
    fn content_to_text_flattens_every_shape() {
        assert_eq!(content_to_text(Some(&json!("hi"))), "hi");
        assert_eq!(
            content_to_text(Some(
                &json!([{"type":"text","text":"a"},{"type":"text","text":"b"}])
            )),
            "a\nb"
        );
        assert_eq!(
            content_to_text(Some(
                &json!([{"type":"tool_result","content":[{"type":"text","text":"inner"}]}])
            )),
            "inner"
        );
        assert_eq!(content_to_text(Some(&json!({"text":"obj"}))), "obj");
        assert_eq!(content_to_text(None), "");
        assert_eq!(content_to_text(Some(&json!(42))), "");
    }

    #[test]
    fn openai_chat_basics() {
        let p = openai(json!({
            "model": " gpt-5.6-sol ",
            "messages": [
                {"role":"system","content":"be brief"},
                {"role":"developer","content":"more rules"},
                {"role":"user","content":[{"type":"text","text":"hi"}]},
            ],
            "stream": true,
            "max_completion_tokens": 100,
            "temperature": 0.3,
            "stop": "END"
        }));
        assert!(p.stream);
        assert_eq!(p.request.model, "gpt-5.6-sol");
        assert_eq!(p.request.messages.len(), 3);
        assert_eq!(
            p.request.messages[1].role,
            Role::System,
            "developer 算 system"
        );
        assert_eq!(p.request.messages[2].text, "hi");
        assert_eq!(p.request.sampling.max_output_tokens, Some(100));
        assert_eq!(p.request.sampling.temperature, Some(0.3));
        assert_eq!(p.request.sampling.stop_sequences, vec!["END".to_string()]);
    }

    #[test]
    fn openai_tool_calls_and_tool_results() {
        let p = openai(json!({
            "messages": [
                {"role":"user","content":"weather?"},
                {"role":"assistant","content":null,"tool_calls":[
                    {"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}
                ]},
                {"role":"tool","tool_call_id":"call_1","name":"get_weather","content":"sunny"},
            ],
            "tools": [{"type":"function","function":{"name":"get_weather","description":"d","parameters":{"type":"object"}}}],
            "tool_choice": {"type":"function","function":{"name":"get_weather"}}
        }));
        let m = &p.request.messages;
        assert_eq!(m[1].role, Role::Assistant);
        assert_eq!(m[1].tool_calls[0].arguments, r#"{"city":"Paris"}"#);
        assert_eq!(m[2].role, Role::Tool);
        assert_eq!(m[2].tool_results[0].tool_call_id, "call_1");
        assert_eq!(m[2].tool_results[0].text, "sunny");
        assert_eq!(p.request.tools.len(), 1);
        assert_eq!(
            p.request.tool_choice,
            ToolChoice::Tool("get_weather".into())
        );
        assert_eq!(p.request.tools[0].name, "get_weather");
        assert!(!p.request.tools[0].grammar);
        assert_eq!(p.request.tools[0].namespace, None);
    }

    #[test]
    fn anthropic_tool_result_inside_a_user_message_is_split_out_as_a_tool_message() {
        // Claude Code 的形状：tool_result 和下一句用户正文放在同一条 user 里。
        let p = anthropic(json!({
            "system": "sys",
            "messages": [
                {"role":"user","content":"read the file"},
                {"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"a.txt"}}]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"text","text":"file body"}],"is_error":false},
                    {"type":"text","text":"now summarize"}
                ]}
            ],
            "tools":[{"name":"read","description":"","input_schema":{"type":"object"}}],
            "max_tokens": 64
        }));
        let m = &p.request.messages;
        assert_eq!(m[0].role, Role::System);
        assert_eq!(m[2].role, Role::Assistant);
        assert_eq!(m[2].tool_calls[0].arguments, r#"{"path":"a.txt"}"#);
        assert_eq!(m[3].role, Role::Tool, "tool_result 拆成独立 tool 消息");
        assert_eq!(m[3].tool_results[0].tool_call_id, "toolu_1");
        assert_eq!(m[3].tool_results[0].text, "file body");
        assert_eq!(m[4].role, Role::User);
        assert_eq!(m[4].text, "now summarize", "正文不带 tool_result 的内容");
        assert_eq!(p.request.sampling.max_output_tokens, Some(64));
    }

    #[test]
    fn a_user_message_that_is_only_tool_results_yields_only_a_tool_message() {
        let p = anthropic(json!({
            "messages": [
                {"role":"user","content":"x"},
                {"role":"assistant","content":[{"type":"tool_use","id":"t","name":"f","input":{}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}
            ]
        }));
        let m = &p.request.messages;
        assert_eq!(m.len(), 3);
        assert_eq!(m[2].role, Role::Tool);
    }

    #[test]
    fn images_are_taken_from_all_three_shapes_and_remote_urls_are_preserved() {
        let p = openai(json!({"messages":[{"role":"user","content":[
            {"type":"text","text":"see"},
            {"type":"image_url","image_url":{"url":"data:image/jpeg;base64,AAAA"}},
            {"type":"image_url","image_url":"data:image/png;base64,BBBB"},
            {"type":"image","source":{"type":"base64","media_type":"image/webp","data":"CCCC"}}
        ]}]}));
        let imgs = &p.request.messages[0].images;
        assert_eq!(imgs.len(), 3);
        assert_eq!(
            (imgs[0].mime_type.as_str(), imgs[0].data.as_str()),
            ("image/jpeg", "AAAA")
        );
        assert_eq!(imgs[1].mime_type, "image/png");
        assert_eq!(imgs[2].mime_type, "image/webp");

        let remote = parse_request(
            Dialect::OpenAiChat,
            &json!({"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"https://x.example/y.png"}}]}]}),
            None,
        )
        .unwrap();
        assert_eq!(
            remote.request.messages[0].images[0].as_remote_url(),
            Some("https://x.example/y.png")
        );
    }

    #[test]
    fn audio_and_video_ride_along_as_inline_media() {
        let p = openai(json!({"messages":[{"role":"user","content":[
            {"type":"input_audio","input_audio":{"data":"QQQ","format":"wav"}},
            {"type":"video","source":{"type":"base64","media_type":"video/mp4","data":"VVV"}}
        ]}]}));
        let media = &p.request.messages[0].images;
        assert_eq!(media[0].mime_type, "audio/wav");
        assert_eq!(media[0].data, "QQQ");
        assert_eq!(media[1].mime_type, "video/mp4");
        assert_eq!(media[1].data, "VVV");
    }

    #[test]
    fn anthropic_thinking_blocks_ride_on_the_assistant_message_not_in_its_text() {
        let p = anthropic(json!({
            "messages": [
                {"role":"user","content":"x"},
                {"role":"assistant","content":[
                    {"type":"thinking","thinking":"let me look","signature":"EqQBsig"},
                    {"type":"redacted_thinking","data":"ENCRYPTED"},
                    {"type":"thinking","thinking":"","signature":"   "},
                    {"type":"text","text":"reading"},
                    {"type":"tool_use","id":"t","name":"f","input":{}}
                ]}
            ]
        }));
        let a = &p.request.messages[1];
        assert_eq!(a.text, "reading", "思考正文不混进正文");
        assert_eq!(
            a.reasoning,
            vec![
                Reasoning {
                    text: "let me look".into(),
                    signature: Some("EqQBsig".into()),
                    redacted: None,
                },
                Reasoning {
                    redacted: Some("ENCRYPTED".into()),
                    ..Reasoning::default()
                },
            ],
            "空的思考块（无正文、签名只有空白）不收"
        );
        assert!(p.request.messages[0].reasoning.is_empty());
    }

    #[test]
    fn tool_result_images_stay_with_their_own_result() {
        let img = |data: &str| json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":data}});
        let p = anthropic(json!({
            "messages": [
                {"role":"user","content":"x"},
                {"role":"assistant","content":[
                    {"type":"tool_use","id":"a","name":"shot","input":{}},
                    {"type":"tool_use","id":"b","name":"read","input":{}}
                ]},
                {"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"a","content":[{"type":"text","text":"screen"}, img("AAAA")]},
                    {"type":"tool_result","tool_use_id":"b","content":"plain"},
                    {"type":"text","text":"<system-reminder>r</system-reminder>"}
                ]}
            ]
        }));
        let tool = &p.request.messages[2];
        assert_eq!(tool.role, Role::Tool);
        assert_eq!(tool.tool_results[0].text, "screen");
        assert_eq!(tool.tool_results[0].images.len(), 1);
        assert_eq!(tool.tool_results[0].images[0].data, "AAAA");
        assert!(tool.tool_results[1].images.is_empty(), "图不串到别的结果上");
        assert_eq!(tool.images.len(), 1, "整条消息的汇总照旧");
        assert_eq!(p.request.messages[3].role, Role::User);

        // OpenAI 的 tool 消息：一条结果，图跟着它。
        let p = openai(json!({"messages":[
            {"role":"user","content":"x"},
            {"role":"assistant","content":null,"tool_calls":[
                {"id":"c","type":"function","function":{"name":"shot","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"c","content":[
                {"type":"text","text":"ok"},
                {"type":"image_url","image_url":{"url":"data:image/jpeg;base64,BBBB"}}
            ]}
        ]}));
        let r = &p.request.messages[2].tool_results[0];
        assert_eq!(
            (r.text.as_str(), r.images[0].mime_type.as_str()),
            ("ok", "image/jpeg")
        );
    }

    #[test]
    fn responses_function_call_output_images_are_kept() {
        let p = responses(json!({"input":[
            {"type":"message","role":"user","content":"x"},
            {"type":"function_call","call_id":"c","name":"shot","arguments":"{}"},
            {"type":"function_call_output","call_id":"c","output":[
                {"type":"input_text","text":"here"},
                {"type":"input_image","image_url":"data:image/png;base64,CCCC"}
            ]}
        ]}));
        let tool = &p.request.messages[2];
        assert_eq!(tool.tool_results[0].text, "here");
        assert_eq!(tool.tool_results[0].images[0].data, "CCCC");
        assert_eq!(tool.images.len(), 1);
    }

    #[test]
    fn tools_dedupe_by_name_and_walk_namespaces() {
        let p = openai(json!({
            "messages":[{"role":"user","content":"x"}],
            "tools":[
                {"type":"function","function":{"name":"a","parameters":{"type":"object"}}},
                {"name":"ns","tools":[{"type":"function","name":"b","parameters":{"type":"object"}}]},
                {"type":"function","function":{"name":"a","parameters":{}}},
                {"type":"function","function":{"name":"   "}}
            ]
        }));
        let names: Vec<_> = p.request.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
        assert!(p.request.tools[1].parameters.is_object());
    }

    #[test]
    fn tool_choice_variants() {
        let base = json!({"messages":[{"role":"user","content":"x"}],"tools":[{"name":"f","input_schema":{}}]});
        let with = |tc: Value| {
            let mut b = base.clone();
            b["tool_choice"] = tc;
            anthropic(b).request.tool_choice
        };
        assert_eq!(with(json!("none")), ToolChoice::None);
        assert_eq!(with(json!("required")), ToolChoice::Required);
        assert_eq!(with(json!({"type":"any"})), ToolChoice::Required);
        assert_eq!(
            with(json!({"type":"tool","name":"f"})),
            ToolChoice::Tool("f".into())
        );
        assert_eq!(
            with(json!({"type":"tool","name":"zzz"})),
            ToolChoice::Auto,
            "没声明的退化成 auto"
        );
        assert_eq!(
            with(json!("f")),
            ToolChoice::Tool("f".into()),
            "裸工具名也认"
        );
        assert_eq!(with(json!({"type":"allowed_tools"})), ToolChoice::Auto);
    }

    #[test]
    fn anthropic_uses_stop_sequences_and_openai_uses_stop() {
        let a = anthropic(
            json!({"messages":[{"role":"user","content":"x"}],"stop_sequences":["A","B"],"stop":"ignored"}),
        );
        assert_eq!(
            a.request.sampling.stop_sequences,
            vec!["A".to_string(), "B".to_string()]
        );
        let o = openai(
            json!({"messages":[{"role":"user","content":"x"}],"stop":["C"],"stop_sequences":["ignored"]}),
        );
        assert_eq!(o.request.sampling.stop_sequences, vec!["C".to_string()]);
    }

    #[test]
    fn empty_requests_are_rejected() {
        assert_eq!(
            parse_request(Dialect::OpenAiChat, &json!({"messages":[]}), None).unwrap_err(),
            ParseError::NoMessages
        );
        assert_eq!(
            parse_request(
                Dialect::OpenAiChat,
                &json!({"messages":[{"role":"system","content":""}]}),
                None
            )
            .unwrap_err(),
            ParseError::NoMessages
        );
        assert!(parse_request(
            Dialect::OpenAiChat,
            &json!({"messages":[{"role":"system","content":"only sys"}]}),
            None
        )
        .is_ok());
    }

    #[test]
    fn conversation_key_is_stable_across_turns_and_scoped_by_model() {
        let turn1 = json!({"model":"m1","messages":[
            {"role":"user","content":"caveat text"},{"role":"user","content":"real question"}]});
        let turn2 = json!({"model":"m1","messages":[
            {"role":"user","content":"caveat text"},{"role":"user","content":"real question"},
            {"role":"assistant","content":"answer"},{"role":"user","content":"follow up"}]});
        let k1 = openai(turn1.clone()).request.conversation_id.unwrap();
        let k2 = openai(turn2).request.conversation_id.unwrap();
        assert_eq!(k1, k2, "同一会话跨轮键不变");
        let mut other_model = turn1.clone();
        other_model["model"] = json!("m2");
        assert_ne!(k1, openai(other_model).request.conversation_id.unwrap());
        let explicit = parse_request(Dialect::OpenAiChat, &turn1, Some("conv-9")).unwrap();
        assert_eq!(
            explicit.request.conversation_id.as_deref(),
            Some("m1:conv-9")
        );
    }

    #[test]
    fn conversation_key_ignores_the_follow_up_that_arrives_on_turn_two() {
        // 第一轮只有开场 user。第二轮把追问接在 assistant 后面。键必须不变，缓存才能在第二轮命中。
        let turn1 = json!({"model":"m","system":"rules","messages":[
            {"role":"user","content":"the real question"}]});
        let turn2 = json!({"model":"m","system":"rules","messages":[
            {"role":"user","content":"the real question"},
            {"role":"assistant","content":"answer"},
            {"role":"user","content":"follow up"}]});
        let k1 = anthropic(turn1).request.conversation_id.unwrap();
        let k2 = anthropic(turn2).request.conversation_id.unwrap();
        assert_eq!(k1, k2);
    }

    #[test]
    fn conversation_key_still_separates_sessions_that_share_the_opening_caveat() {
        // assistant 还没出现时，第二条 user 是开场的一部分，必须进键。
        let a = json!({"model":"m","messages":[
            {"role":"user","content":"shared caveat"},
            {"role":"user","content":"question A"}]});
        let b = json!({"model":"m","messages":[
            {"role":"user","content":"shared caveat"},
            {"role":"user","content":"question B"}]});
        assert_ne!(
            openai(a).request.conversation_id.unwrap(),
            openai(b).request.conversation_id.unwrap()
        );
    }

    #[test]
    fn claude_session_id_is_stable_and_beats_a_shared_caveat() {
        let uid = |sid: &str| {
            json!(format!(
                r#"{{"device_id":"same-machine","account_uuid":"","session_id":"{sid}"}}"#
            ))
        };
        let body = |sid: &str| {
            json!({"model":"m","metadata":{"user_id": uid(sid)},"messages":[
                {"role":"user","content":"shared caveat"}]})
        };
        let turn2 = json!({"model":"m","metadata":{"user_id": uid("sess-a")},
            "messages":[
                {"role":"user","content":"shared caveat"},
                {"role":"assistant","content":"answer"},
                {"role":"user","content":"follow up"}]});
        let k1 = anthropic(body("sess-a")).request.conversation_id.unwrap();
        let k2 = anthropic(turn2).request.conversation_id.unwrap();
        assert_eq!(k1, k2, "同一 session_id 跨轮不变");
        assert_ne!(
            k1,
            anthropic(body("sess-b")).request.conversation_id.unwrap(),
            "不同会话不能因为 caveat 相同就撞键"
        );
        // 只有 device_id、没有 session_id：退回开场哈希，不把整台机器收成一个键。
        let device_only = json!({"model":"m","metadata":{"user_id":
            r#"{"device_id":"same-machine","session_id":""}"#},"messages":[
            {"role":"user","content":"shared caveat"}]});
        let no_meta = json!({"model":"m","messages":[{"role":"user","content":"shared caveat"}]});
        assert_eq!(
            anthropic(device_only).request.conversation_id.unwrap(),
            anthropic(no_meta).request.conversation_id.unwrap()
        );
    }

    #[test]
    fn responses_string_input_and_instructions() {
        let p = responses(json!({
            "model": "gpt-5-codex",
            "instructions": "be terse",
            "input": "hello there",
        }));
        assert_eq!(p.request.messages.len(), 2);
        assert_eq!(p.request.messages[0].role, Role::System);
        assert_eq!(p.request.messages[0].text, "be terse");
        assert_eq!(p.request.messages[1].role, Role::User);
        assert_eq!(p.request.messages[1].text, "hello there");
    }

    #[test]
    fn responses_input_array_covers_every_item_shape() {
        let p = responses(json!({
            "instructions": "sys prompt",
            "input": [
                { "role": "user", "content": [{ "type": "input_text", "text": "read this file" }] },
                { "type": "reasoning", "summary": [{ "type": "summary_text", "text": "thinking…" }] },
                { "type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{\"path\":\"a.txt\"}" },
                { "type": "function_call_output", "call_id": "call_1", "output": "file body" },
                { "type": "custom_tool_call", "call_id": "call_2", "name": "exec", "input": "ls -la" },
                { "type": "custom_tool_call_output", "call_id": "call_2", "output": "total 0" },
                { "type": "input_image", "image_url": "data:image/png;base64,AAAA" },
                { "type": "additional_tools", "tools": [{ "type": "function", "name": "web_search", "parameters": { "type": "object" } }] },
                { "type": "web_search_call", "id": "ws_1" },
            ],
        }));
        let m = &p.request.messages;
        // system(instructions) + user文本 + function_call + function_call_output
        // + custom_tool_call + custom_tool_call_output + input_image；reasoning /
        // additional_tools / 不认识的 web_search_call 都不落地成消息。
        assert_eq!(m.len(), 7, "{m:?}");
        assert_eq!(m[0].role, Role::System);
        assert_eq!(m[0].text, "sys prompt");
        assert_eq!(m[1].role, Role::User);
        assert_eq!(m[1].text, "read this file");
        assert_eq!(m[2].role, Role::Assistant);
        assert_eq!(m[2].tool_calls[0].id, "call_1");
        assert_eq!(m[2].tool_calls[0].name, "read");
        assert_eq!(m[2].tool_calls[0].arguments, r#"{"path":"a.txt"}"#);
        assert_eq!(m[3].role, Role::Tool);
        assert_eq!(m[3].tool_results[0].tool_call_id, "call_1");
        assert_eq!(m[3].tool_results[0].text, "file body");
        assert_eq!(
            m[4].role,
            Role::Assistant,
            "语法工具调用也落成 assistant 消息"
        );
        assert_eq!(m[4].tool_calls[0].id, "call_2");
        assert_eq!(
            m[4].tool_calls[0].arguments, r#"{"input":"ls -la"}"#,
            "语法工具用 {{input}} 壳包住原文"
        );
        assert_eq!(m[5].role, Role::Tool);
        assert_eq!(m[5].tool_results[0].text, "total 0");
        assert_eq!(m[6].role, Role::User);
        assert_eq!(m[6].images[0].mime_type, "image/png");

        // additional_tools 里的工具声明要被 parse_tools 摊平进 request.tools。
        assert!(p.request.tools.iter().any(|t| t.name == "web_search"));
    }

    #[test]
    fn responses_records_grammar_and_namespace_on_declared_tools() {
        // Codex Desktop 的真实形状：exec 是 type:"custom" 的语法工具，和普通函数一起
        // 套在 additional_tools 的 namespace 壳里；collaboration 组的工具带非默认命名空间。
        let p = responses(json!({
            "input": [
                { "role": "user", "content": [{ "type": "input_text", "text": "hi" }] },
                { "type": "additional_tools", "tools": [
                    { "type": "namespace", "name": "functions", "tools": [
                        { "type": "custom", "name": "exec", "description": "run js",
                          "format": { "type": "grammar", "syntax": "lark", "definition": "start: /.*/" } },
                        { "type": "function", "name": "read_file", "parameters": { "type": "object" } },
                    ]},
                    { "type": "namespace", "name": "collaboration", "tools": [
                        { "type": "function", "name": "spawn_agent", "parameters": { "type": "object" } },
                    ]},
                ]},
            ],
            "tools": [
                { "type": "function", "name": "top_level", "parameters": { "type": "object" } },
            ],
        }));
        let by_name = |n: &str| p.request.tools.iter().find(|t| t.name == n).unwrap();

        let exec = by_name("exec");
        assert!(exec.grammar, "type:custom 记成语法工具");
        assert_eq!(exec.namespace, None, "默认命名空间 functions 不记");
        assert_eq!(
            exec.parameters["properties"]["input"]["type"], "string",
            "语法工具给上游套 {{input}} 壳"
        );

        let read = by_name("read_file");
        assert!(!read.grammar);
        assert_eq!(read.namespace, None);

        let spawn = by_name("spawn_agent");
        assert!(!spawn.grammar);
        assert_eq!(
            spawn.namespace.as_deref(),
            Some("collaboration"),
            "非默认命名空间要带回给客户端"
        );

        let top = by_name("top_level");
        assert_eq!(top.namespace, None, "顶层 tools 没有命名空间");
    }

    #[test]
    fn responses_falls_back_to_chat_style_messages_when_input_is_absent() {
        let p = responses(json!({
            "instructions": "sys",
            "messages": [{ "role": "user", "content": "hi" }],
        }));
        assert_eq!(p.request.messages.len(), 2);
        assert_eq!(p.request.messages[0].role, Role::System);
        assert_eq!(p.request.messages[0].text, "sys");
        assert_eq!(p.request.messages[1].text, "hi");
    }

    #[test]
    fn responses_grammar_tools_get_the_input_string_schema() {
        let p = responses(json!({
            "input": "x",
            "tools": [{ "type": "custom", "name": "apply_patch", "description": "d" }],
        }));
        assert_eq!(p.request.tools[0].name, "apply_patch");
        assert_eq!(
            p.request.tools[0].parameters,
            json!({
                "type": "object",
                "properties": {
                    "input": {
                        "type": "string",
                        "description": "Raw tool input, written exactly in the syntax this tool documents.",
                    }
                },
                "required": ["input"],
            })
        );
    }

    #[test]
    fn previous_response_id_without_history_is_rejected_with_actionable_message() {
        let err = parse_request(
            Dialect::OpenAiResponses,
            &json!({ "previous_response_id": "resp_123", "input": "just a new message" }),
            None,
        )
        .unwrap_err();
        let ParseError::MissingHistory(msg) = err else {
            panic!("expected MissingHistory, got {err:?}");
        };
        assert!(msg.contains("previous_response_id"));
        assert!(msg.contains("store: false"), "错误要告诉用户怎么改");
    }

    #[test]
    fn previous_response_id_with_a_full_history_is_accepted() {
        // 带了 id，但 input 里也带着完整历史（有一条 function_call）——判据是历史
        // 在不在，不是字段在不在，这种情况不该被拒。
        let ok = parse_request(
            Dialect::OpenAiResponses,
            &json!({
                "previous_response_id": "resp_123",
                "input": [
                    { "role": "user", "content": "do it" },
                    { "type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}" },
                    { "type": "function_call_output", "call_id": "c1", "output": "done" },
                ],
            }),
            None,
        );
        assert!(ok.is_ok());

        // 换成一条 assistant 消息（不带工具调用）也算历史。
        let ok2 = parse_request(
            Dialect::OpenAiResponses,
            &json!({
                "previous_response_id": "resp_123",
                "input": [
                    { "role": "user", "content": "do it" },
                    { "role": "assistant", "content": "did it" },
                ],
            }),
            None,
        );
        assert!(ok2.is_ok());
    }

    #[test]
    fn item_reference_is_always_rejected() {
        let err = parse_request(
            Dialect::OpenAiResponses,
            &json!({ "input": [{ "type": "item_reference", "id": "ref_1" }] }),
            None,
        )
        .unwrap_err();
        let ParseError::MissingHistory(msg) = err else {
            panic!("expected MissingHistory, got {err:?}");
        };
        assert!(msg.contains("item_reference"));
    }

    #[test]
    fn responses_tool_result_without_call_id_falls_back_to_id() {
        let p = responses(json!({
            "input": [
                { "role": "user", "content": "x" },
                { "type": "function_call", "id": "fc_1", "name": "f", "arguments": "{}" },
                { "type": "function_call_output", "id": "fc_1", "output": "ok" },
            ],
        }));
        let m = &p.request.messages;
        assert_eq!(m[1].tool_calls[0].id, "fc_1");
        assert_eq!(m[2].tool_results[0].tool_call_id, "fc_1");
    }

    #[test]
    fn pdf_documents_and_text_documents_parse_across_all_three_dialects() {
        let p_anth = anthropic(json!({
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": "UERGPQ==" } },
                    { "type": "document", "source": { "type": "text", "media_type": "text/plain", "data": "inline doc text" } },
                    { "type": "text", "text": "summarize" }
                ]
            }]
        }));
        assert_eq!(p_anth.request.messages[0].images.len(), 1);
        assert!(p_anth.request.messages[0].images[0].is_pdf());
        assert_eq!(p_anth.request.messages[0].images[0].data, "UERGPQ==");
        assert_eq!(
            p_anth.request.messages[0].text,
            "inline doc text\nsummarize"
        );

        let p_chat = openai(json!({
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "file", "file": { "filename": "spec.pdf", "file_data": "data:application/pdf;base64,Q0hBVA==" } }
                ]
            }]
        }));
        assert!(p_chat.request.messages[0].images[0].is_pdf());
        assert_eq!(p_chat.request.messages[0].images[0].data, "Q0hBVA==");

        let p_resp = responses(json!({
            "input": [{
                "role": "user",
                "content": [
                    { "type": "input_file", "filename": "spec.pdf", "file_data": "data:application/pdf;base64,UkVTUA==" }
                ]
            }]
        }));
        assert!(p_resp.request.messages[0].images[0].is_pdf());
        assert_eq!(p_resp.request.messages[0].images[0].data, "UkVTUA==");
    }

    #[test]
    fn custom_tool_lark_grammar_and_previous_response_id_with_items_are_preserved() {
        let p = responses(json!({
            "previous_response_id": "resp_prev",
            "input": [{ "role": "user", "content": "patch main.rs" }],
            "tools": [{
                "type": "custom",
                "name": "apply_patch",
                "description": "Apply a patch",
                "format": {
                    "type": "grammar",
                    "syntax": "lark",
                    "definition": "start: \"*** Begin Patch\" /.+/ \"*** End Patch\""
                }
            }]
        }));
        let desc = &p.request.tools[0].description;
        assert!(desc.contains("Apply a patch"));
        assert!(desc.contains("Input format (lark grammar):"));
        assert!(desc.contains("*** Begin Patch"));
    }

    #[test]
    fn openai_assistant_reasoning_content_is_captured_on_message() {
        let p = openai(json!({
            "messages": [
                { "role": "user", "content": "calc" },
                {
                    "role": "assistant",
                    "content": "",
                    "reasoning_content": "first call calculator",
                    "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "calc", "arguments": "{}" } }]
                },
                { "role": "tool", "tool_call_id": "c1", "content": "42" }
            ]
        }));
        assert_eq!(
            p.request.messages[1].reasoning[0].text,
            "first call calculator"
        );
    }

    #[test]
    fn responses_empty_input_array_falls_back_to_messages() {
        let p = responses(json!({
            "instructions": "sys",
            "input": [],
            "messages": [{ "role": "user", "content": "hi" }],
        }));
        assert_eq!(p.request.messages.len(), 2);
        assert_eq!(p.request.messages[0].role, Role::System);
        assert_eq!(p.request.messages[1].role, Role::User);
        assert_eq!(p.request.messages[1].text, "hi");
    }

    #[test]
    fn orphaned_tool_result_flushes_pending_synthetic_result_before_user_text() {
        let p = openai(json!({
            "messages": [
                { "role": "user", "content": "go" },
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "call_live", "type": "function", "function": { "name": "ls", "arguments": "{}" } }
                ] },
                { "role": "tool", "tool_call_id": "call_orphan", "name": "cat", "content": "stale" },
                { "role": "user", "content": "continue" }
            ]
        }));
        let roles: Vec<Role> = p.request.messages.iter().map(|m| m.role).collect();
        assert_eq!(
            roles,
            vec![
                Role::User,
                Role::Assistant,
                Role::Tool,
                Role::User,
                Role::User,
            ]
        );
        assert_eq!(
            p.request.messages[2].tool_results[0].tool_call_id,
            "call_live"
        );
        assert!(p.request.messages[2].tool_results[0].is_error);
        assert!(p.request.messages[3].text.contains("stale"));
    }

    #[test]
    fn gemini_strips_models_prefix_while_preserving_channel_prefix_and_body_fallback() {
        let p = parse_gemini_request(
            "models/gemini-2.5-pro",
            true,
            br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
        )
        .unwrap();
        assert!(p.stream);
        assert_eq!(p.request.model, "gemini-2.5-pro");

        let routed = parse_gemini_request(
            "models/qwen-code/qwen3-coder-plus",
            false,
            br#"{"contents":[{"parts":[{"text":"code"}]}]}"#,
        )
        .unwrap();
        assert!(!routed.stream);
        assert_eq!(routed.request.model, "qwen-code/qwen3-coder-plus");
        assert_eq!(routed.request.messages[0].role, Role::User);

        let body_fallback = parse_request(
            Dialect::GeminiGenerateContent,
            &json!({
                "model": "models/gemini-2.5-flash",
                "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }]
            }),
            None,
        )
        .unwrap();
        assert_eq!(body_fallback.request.model, "gemini-2.5-flash");
        assert!(!body_fallback.stream);
    }

    #[test]
    fn gemini_parses_system_instruction_inline_data_thoughts_and_tool_roundtrip() {
        let body = json!({
            "systemInstruction": {
                "parts": [
                    { "text": "Be concise." },
                    { "text": "hidden sys thought", "thought": true },
                    { "text": "Use tools carefully." }
                ]
            },
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        { "text": "Inspect image" },
                        { "inlineData": { "mimeType": "image/jpeg", "data": "QUJD" } },
                        { "inline_data": { "mime_type": "image/png", "data": "data:image/png;base64,REVG" } }
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        { "text": "private chain of thought", "thought": true },
                        { "text": "Checking both files." },
                        { "functionCall": { "name": "read", "args": { "path": "a.rs" } } },
                        { "function_call": { "name": "read", "args": { "path": "b.rs" } } },
                        { "functionCall": { "id": "fc_stat", "name": "stat", "args": { "path": "a.rs" } } }
                    ]
                },
                {
                    "role": "user",
                    "parts": [
                        { "functionResponse": { "name": "read", "response": { "content": "body A" } } },
                        { "function_response": { "name": "read", "response": "body B" } },
                        { "functionResponse": { "id": "fc_stat", "name": "stat", "response": { "size": 42 } } },
                        { "text": "Summarize now." }
                    ]
                }
            ]
        });
        let p = parse_gemini_request(
            "gemini-2.5-pro",
            false,
            serde_json::to_vec(&body).unwrap().as_slice(),
        )
        .unwrap();
        let m = &p.request.messages;
        assert_eq!(m.len(), 5, "{m:?}");
        assert_eq!(m[0].role, Role::System);
        assert_eq!(m[0].text, "Be concise.\nUse tools carefully.");
        assert_eq!(m[1].role, Role::User);
        assert_eq!(m[1].text, "Inspect image");
        assert_eq!(m[1].images.len(), 2);
        assert_eq!(m[1].images[0].mime_type, "image/jpeg");
        assert_eq!(m[1].images[0].data, "QUJD");
        assert_eq!(m[1].images[1].mime_type, "image/png");
        assert_eq!(m[1].images[1].data, "REVG");

        assert_eq!(m[2].role, Role::Assistant);
        assert_eq!(m[2].text, "Checking both files.");
        assert!(!m[2].text.contains("private chain of thought"));
        assert_eq!(m[2].tool_calls.len(), 3);
        let id0 = &m[2].tool_calls[0].id;
        let id1 = &m[2].tool_calls[1].id;
        let id2 = &m[2].tool_calls[2].id;
        assert_eq!(id0, "call_1");
        assert_eq!(id1, "call_2");
        assert_eq!(id2, "fc_stat");

        assert_eq!(m[3].role, Role::Tool);
        assert_eq!(m[3].tool_results[0].tool_call_id, "call_1");
        assert_eq!(m[3].tool_results[0].tool_name, "read");
        assert_eq!(m[3].tool_results[0].text, r#"{"content":"body A"}"#);
        assert_eq!(m[3].tool_results[1].tool_call_id, "call_2");
        assert_eq!(m[3].tool_results[1].text, "body B");
        assert_eq!(m[3].tool_results[2].tool_call_id, "fc_stat");
        assert_eq!(m[3].tool_results[2].text, r#"{"size":42}"#);

        assert_eq!(m[4].role, Role::User);
        assert_eq!(m[4].text, "Summarize now.");
    }

    #[test]
    fn gemini_parses_tools_tool_config_and_generation_config_variants() {
        let base_tools = json!([
            {
                "functionDeclarations": [
                    {
                        "name": "get_weather",
                        "description": "Weather lookup",
                        "parameters": {
                            "type": "OBJECT",
                            "properties": {
                                "city": { "type": "STRING" },
                                "type": { "type": "STRING" }
                            },
                            "required": ["city"]
                        }
                    },
                    {
                        "name": "get_weather",
                        "description": "Duplicate ignored"
                    }
                ]
            },
            {
                "function_declarations": [
                    { "name": "ping", "parameters_json_schema": { "type": "object" } }
                ]
            }
        ]);
        let body = json!({
            "system_instruction": { "parts": [{ "text": "sys" }] },
            "contents": [{ "role": "user", "parts": [{ "text": "weather?" }] }],
            "tools": base_tools,
            "toolConfig": {
                "functionCallingConfig": {
                    "mode": "ANY",
                    "allowedFunctionNames": ["get_weather"]
                }
            },
            "generationConfig": {
                "temperature": 0.4,
                "topP": 0.85,
                "maxOutputTokens": 512,
                "stopSequences": ["STOP"],
                "responseMimeType": "application/json",
                "thinkingConfig": {
                    "includeThoughts": true,
                    "thinkingBudget": 16000
                }
            }
        });
        let p = parse_gemini_request(
            "models/gemini-2.5-pro",
            false,
            serde_json::to_vec(&body).unwrap().as_slice(),
        )
        .unwrap();
        assert_eq!(p.request.tools.len(), 2);
        assert_eq!(p.request.tools[0].parameters["type"], "object");
        assert_eq!(
            p.request.tools[0].parameters["properties"]["city"]["type"],
            "string"
        );
        assert_eq!(
            p.request.tools[0].parameters["properties"]["type"]["type"],
            "string"
        );
        assert_eq!(
            p.request.tool_choice,
            ToolChoice::Tool("get_weather".into())
        );
        assert_eq!(p.request.sampling.temperature, Some(0.4));
        assert_eq!(p.request.sampling.top_p, Some(0.85));
        assert_eq!(p.request.sampling.max_output_tokens, Some(512));
        assert_eq!(p.request.sampling.stop_sequences, vec!["STOP".to_string()]);
        assert_eq!(p.request.requested_reasoning_effort(), Some("medium"));
        assert_eq!(p.request.requested_thinking_budget(), Some(16_000));
        assert_eq!(
            p.request.requested_response_format(),
            Some(json!({ "type": "json_object" }))
        );

        let none_tc = parse_request(
            Dialect::GeminiGenerateContent,
            &json!({
                "contents": [{ "parts": [{ "text": "x" }] }],
                "tools": base_tools,
                "tool_config": { "function_calling_config": { "mode": "NONE" } },
                "generation_config": {
                    "thinking_config": { "thinking_budget": 0 }
                }
            }),
            None,
        )
        .unwrap();
        assert_eq!(none_tc.request.tool_choice, ToolChoice::None);
        assert!(none_tc.request.is_thinking_disabled());

        let any_tc = parse_request(
            Dialect::GeminiGenerateContent,
            &json!({
                "contents": [{ "parts": [{ "text": "x" }] }],
                "tools": base_tools,
                "tool_config": { "function_calling_config": { "mode": "ANY" } },
                "generation_config": {
                    "thinking_config": { "thinking_level": "HIGH" }
                }
            }),
            None,
        )
        .unwrap();
        assert_eq!(any_tc.request.tool_choice, ToolChoice::Required);
        assert_eq!(any_tc.request.requested_reasoning_effort(), Some("high"));

        assert!(matches!(
            parse_gemini_request("m", false, b"not json"),
            Err(ParseError::InvalidJson(_))
        ));
        assert_eq!(
            parse_gemini_request("m", false, br#"{"contents":[]}"#).unwrap_err(),
            ParseError::NoMessages
        );
    }

    #[test]
    fn gemini_remediates_tool_correlation_multimodal_fr_inline_url_case_and_defs_schema() {
        // 大小写不敏感 models/ 前缀。
        let upper = parse_gemini_request(
            "Models/qwen-code/qwen3-coder-plus",
            false,
            br#"{"contents":[{"parts":[{"text":"hi"}]}]}"#,
        )
        .unwrap();
        assert_eq!(upper.request.model, "qwen-code/qwen3-coder-plus");

        // $defs / definitions / prefixItems 内的大写类型同样规范化。
        let schema_req = parse_gemini_request(
            "m",
            false,
            serde_json::to_vec(&json!({
                "contents": [{ "parts": [{ "text": "hi" }] }],
                "tools": [{
                    "functionDeclarations": [{
                        "name": "complex",
                        "parameters": {
                            "type": "OBJECT",
                            "$defs": {
                                "type": { "type": "STRING" },
                                "node": { "type": "INTEGER" }
                            },
                            "definitions": {
                                "item": { "type": "BOOLEAN" }
                            },
                            "prefixItems": [{ "type": "NUMBER" }]
                        }
                    }]
                }]
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
        let params = &schema_req.request.tools[0].parameters;
        assert_eq!(params["$defs"]["type"]["type"], "string");
        assert_eq!(params["$defs"]["node"]["type"], "integer");
        assert_eq!(params["definitions"]["item"]["type"], "boolean");
        assert_eq!(params["prefixItems"][0]["type"], "number");

        // inlineData.data 拒绝 http(s):// 远程 URL，同时支持大写 DATA: 前缀与 functionResponse.parts 图片。
        let remote_err = parse_gemini_request(
            "m",
            false,
            serde_json::to_vec(&json!({
                "contents": [{
                    "role": "user",
                    "parts": [{ "inlineData": { "mimeType": "image/png", "data": "https://example.invalid/a.png" } }]
                }]
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap_err();
        assert!(matches!(remote_err, ParseError::ImageUrlUnsupported(_)));

        let mm = parse_gemini_request(
            "m",
            false,
            serde_json::to_vec(&json!({
                "contents": [
                    {
                        "role": "user",
                        "parts": [
                            { "inlineData": { "mimeType": "image/png", "data": "DATA:image/jpeg;BASE64,QUJD" } }
                        ]
                    },
                    {
                        "role": "model",
                        "parts": [
                            { "functionCall": { "name": "shot", "args": {} } }
                        ]
                    },
                    {
                        "role": "user",
                        "parts": [{
                            "functionResponse": {
                                "name": "shot",
                                "response": { "ok": true },
                                "parts": [
                                    { "inlineData": { "mimeType": "image/png", "data": "REVG" } }
                                ]
                            }
                        }]
                    }
                ]
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
        assert_eq!(mm.request.messages[0].images[0].mime_type, "image/jpeg");
        assert_eq!(mm.request.messages[0].images[0].data, "QUJD");
        assert_eq!(mm.request.messages[2].tool_results[0].images.len(), 1);
        assert_eq!(
            mm.request.messages[2].tool_results[0].images[0].data,
            "REVG"
        );

        // 1) 预登记显式 id="call_1" 不与前一个未带 id 的调用撞车；
        // 2) 新 model 轮次清空旧 pending_by_name，避免跨轮错配；
        // 3) 仅带 id 无 name 的 functionResponse 仍能从队列摘除；
        // 4) 未匹配且无 id 的 functionResponse 分配 orphan_gemini_* 并降级为 User 文本。
        let corr = parse_gemini_request(
            "m",
            false,
            serde_json::to_vec(&json!({
                "contents": [
                    {
                        "role": "model",
                        "parts": [
                            { "functionCall": { "name": "read", "args": { "p": "stale" } } }
                        ]
                    },
                    {
                        "role": "user",
                        "parts": [{ "text": "interrupt" }]
                    },
                    {
                        "role": "model",
                        "parts": [
                            { "functionCall": { "name": "read", "args": { "p": "fresh1" } } },
                            { "functionCall": { "id": "call_1", "name": "read", "args": { "p": "fresh2" } } }
                        ]
                    },
                    {
                        "role": "user",
                        "parts": [
                            { "functionResponse": { "id": "call_1", "response": { "v": 2 } } },
                            { "functionResponse": { "name": "read", "response": { "v": 1 } } },
                            { "functionResponse": { "name": "ghost", "response": { "v": 9 } } }
                        ]
                    }
                ]
            }))
            .unwrap()
            .as_slice(),
        )
        .unwrap();
        let msgs = &corr.request.messages;
        let fresh_model = msgs
            .iter()
            .find(|m| m.role == Role::Assistant && m.tool_calls.len() == 2)
            .expect("fresh model turn");
        assert_ne!(fresh_model.tool_calls[0].id, "call_1");
        assert_eq!(fresh_model.tool_calls[1].id, "call_1");
        let fresh_id = &fresh_model.tool_calls[0].id;
        let tool_msg = msgs
            .iter()
            .find(|m| {
                m.role == Role::Tool && m.tool_results.iter().any(|r| r.tool_call_id == "call_1")
            })
            .expect("fresh tool turn");
        assert!(tool_msg
            .tool_results
            .iter()
            .any(|r| r.tool_call_id == *fresh_id));
        assert!(tool_msg.tool_results.iter().all(|r| r.tool_name != "ghost"));
        assert!(msgs
            .iter()
            .any(|m| m.role == Role::User && m.text.contains("[Tool result for ghost]")));
    }
}
