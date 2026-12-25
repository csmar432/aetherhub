//! 字节跳动豆包（Doubao）本地桌面客户端原生协议与一键凭证收割适配。
//!
//! 协议基于豆包官方桌面客户端（`Doubao.app`，内嵌 Chromium）直连
//! `POST https://www.doubao.com/chat/completion`（工作模式 `agent_mode = 1`）：
//!
//! - 鉴权：优先经 [`probe_local_doubao`] / [`import_local_doubao`] 自动收割本机 `Doubao.app`
//!   的登录态凭据（支持跟随软链、macOS Keychain `Doubao Safe Storage` + Chromium v24
//!   32 字节域哈希剥离），零手工抠网页 Cookie；
//! - 请求体：`messages[].content_block` 中 `block_type = 10000` 的 `text_block`，
//!   配合 `option.agent_mode = 1`、`conversation_mode = 2`、
//!   `sse_recv_event_options.support_chunk_delta = true`、`model_config.model_item_key`；
//! - SSE 事件：
//!   - `CHUNK_DELTA`：`{"text": "..."}` 正文增量；
//!   - `STREAM_CHUNK`：`patch_op[].patch_value.content_block[]` 中 `block_type = 10000`
//!     为正文回退、`block_type = 10040` 为思考过程（`thinking_block`）；
//!   - `SSE_REPLY_END`：结束信号，含 `msg_finish_attr.brief` 完整回答兜底。

use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{self, ApiFormat, AuthField, KeyProvider, KeyProviderInput};
use aetherhub_store::{Db, SecretStore};
use reqwest::cookie::CookieStore;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const DEFAULT_BOT_ID: &str = "7338286299411103781";
pub const DEFAULT_ORIGIN: &str = "https://www.doubao.com";
const DEFAULT_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36";
pub const LOCAL_DESKTOP_PROVIDER_NAME: &str = "豆包桌面端";

/// 本机豆包桌面客户端（`Doubao.app`）探测结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoLocalProbe {
    pub present: bool,
    pub app_version: Option<String>,
    pub cookies_path: Option<String>,
    pub cookie_count: usize,
    pub message: String,
}

/// 豆包工作 & 聊天内置已验证友好模型列表（回退默认；运行时优先经 [`fetch_live_model_catalog`] 拉取在线目录）。
pub const SEED_MODELS: &[&str] = &[
    "auto",
    "doubao-2.1-pro",
    "doubao-2.1-lite",
    "doubao-2.1-turbo",
    "doubao-fast",
    "deepseek-v4.1-flash",
    "deepseek-v4-pro",
    "kimi-k3",
    "kimi-k3.1-pro",
    "kimi-k3.1-pro-highspeed",
    "glm-5.3",
    "glm-5.3-flash",
    "glm-5.4",
    "qwen3.8-flash",
    "qwen3.8-max",
    "qwen4-max",
];

/// 单条豆包模型路由规格（友好模型名 ↔ 上游 `model_item_key` 及工作/对话模式参数）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoubaoModelSpec {
    pub model_item_key: String,
    pub friendly_id: String,
    pub mode_id: String,
    pub agent_mode: i64,
    pub conversation_mode: i64,
    pub need_deep_think: i64,
    pub memory_profile: Option<String>,
    pub total_window_size: Option<String>,
    pub default_effort: u8,
}

impl DoubaoModelSpec {
    fn work(
        wire_key: &str,
        friendly_id: &str,
        memory_profile: Option<&str>,
        total_window_size: Option<&str>,
        default_effort: u8,
    ) -> Self {
        Self {
            model_item_key: wire_key.to_string(),
            friendly_id: friendly_id.to_string(),
            mode_id: "3".to_string(),
            agent_mode: 1,
            conversation_mode: 2,
            need_deep_think: 10001,
            memory_profile: memory_profile.map(str::to_string),
            total_window_size: total_window_size.map(str::to_string),
            default_effort: default_effort.clamp(3, 7),
        }
    }

    fn chat_fast(wire_key: &str, friendly_id: &str) -> Self {
        Self {
            model_item_key: wire_key.to_string(),
            friendly_id: friendly_id.to_string(),
            mode_id: "1".to_string(),
            agent_mode: 2,
            conversation_mode: 0,
            need_deep_think: 0,
            memory_profile: None,
            total_window_size: None,
            default_effort: 3,
        }
    }
}

static LIVE_MODEL_REGISTRY: OnceLock<RwLock<HashMap<String, DoubaoModelSpec>>> = OnceLock::new();

fn live_model_registry() -> &'static RwLock<HashMap<String, DoubaoModelSpec>> {
    LIVE_MODEL_REGISTRY.get_or_init(|| RwLock::new(HashMap::new()))
}

fn builtin_model_spec(raw: &str) -> Option<DoubaoModelSpec> {
    let key = raw.trim().to_ascii_lowercase();
    match key.as_str() {
        "auto" | "9" => Some(DoubaoModelSpec::work(
            "9",
            "auto",
            Some("300k_230"),
            Some("300000"),
            4,
        )),
        "doubao-2.1-pro" | "doubao-seed-2.0-pro" | "doubao" | "5" => Some(DoubaoModelSpec::work(
            "5",
            "doubao-2.1-pro",
            Some("256k"),
            Some("256000"),
            5,
        )),
        "doubao-2.1-lite" | "doubao-seed-2.0-lite" | "seed-lite-7b" => Some(DoubaoModelSpec::work(
            "seed-lite-7b",
            "doubao-2.1-lite",
            Some("256k"),
            Some("256000"),
            4,
        )),
        "doubao-2.1-turbo" | "3" => Some(DoubaoModelSpec::work(
            "3",
            "doubao-2.1-turbo",
            Some("256k"),
            Some("256000"),
            4,
        )),
        "doubao-fast" | "0" => Some(DoubaoModelSpec::chat_fast("0", "doubao-fast")),
        "deepseek-v4.1-flash"
        | "deepseek-v4-flash"
        | "deepseek"
        | "deepseek-v3"
        | "deepseek-v3.2"
        | "person-deepseek-v4-1-flash-261017" => Some(DoubaoModelSpec::work(
            "person-deepseek-v4-1-flash-261017",
            "deepseek-v4.1-flash",
            Some("300k_230"),
            Some("300000"),
            5,
        )),
        "deepseek-v4-pro" | "deepseek-r1" | "person-deepseek-v4-pro-ga-260813" => {
            Some(DoubaoModelSpec::work(
                "person-deepseek-v4-pro-ga-260813",
                "deepseek-v4-pro",
                Some("300k_230"),
                Some("300000"),
                5,
            ))
        }
        "kimi-k3" | "person-kimi-k3-261111" => Some(DoubaoModelSpec::work(
            "person-kimi-k3-261111",
            "kimi-k3",
            Some("300k_230"),
            Some("300000"),
            5,
        )),
        "kimi-k3.1-pro" | "person-kimi-k3-1-pro-261111" => Some(DoubaoModelSpec::work(
            "person-kimi-k3-1-pro-261111",
            "kimi-k3.1-pro",
            Some("300k_230"),
            Some("300000"),
            5,
        )),
        "kimi-k3.1-pro-highspeed"
        | "kimi-k3.1-pro-fast"
        | "person-kimi-k3-1-pro-highspeed-261111" => Some(DoubaoModelSpec::work(
            "person-kimi-k3-1-pro-highspeed-261111",
            "kimi-k3.1-pro-highspeed",
            Some("300k_230"),
            Some("300000"),
            5,
        )),
        "glm-5.3" | "person-glm-5-3-261111" => Some(DoubaoModelSpec::work(
            "person-glm-5-3-261111",
            "glm-5.3",
            Some("300k_230"),
            Some("300000"),
            5,
        )),
        "glm-5.3-flash" | "person-glm-5-3-flash-261111" => Some(DoubaoModelSpec::work(
            "person-glm-5-3-flash-261111",
            "glm-5.3-flash",
            Some("300k_230"),
            Some("300000"),
            5,
        )),
        "glm-5.4" | "person-glm-5-4" => Some(DoubaoModelSpec::work(
            "person-glm-5-4",
            "glm-5.4",
            Some("300k_230"),
            Some("300000"),
            5,
        )),
        "qwen3.8-flash" | "person-qwen3-8-flash" => Some(DoubaoModelSpec::work(
            "person-qwen3-8-flash",
            "qwen3.8-flash",
            Some("300k_230"),
            Some("300000"),
            5,
        )),
        "qwen3.8-max" | "person-qwen3-8-max" => Some(DoubaoModelSpec::work(
            "person-qwen3-8-max",
            "qwen3.8-max",
            Some("300k_230"),
            Some("300000"),
            5,
        )),
        "qwen4-max" | "person-qwen4-max" => Some(DoubaoModelSpec::work(
            "person-qwen4-max",
            "qwen4-max",
            Some("300k_230"),
            Some("300000"),
            5,
        )),
        _ => None,
    }
}

/// 将上游 `model_item_key` 规范化为友好模型 ID（若为未知新模型则原样返回）。
pub fn canonical_friendly_id(wire_key: &str) -> String {
    let trimmed = wire_key.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(spec) = builtin_model_spec(trimmed) {
        return spec.friendly_id;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.starts_with("person-deepseek-v4-1-flash") {
        return "deepseek-v4.1-flash".to_string();
    }
    if low.starts_with("person-deepseek-v4-pro") {
        return "deepseek-v4-pro".to_string();
    }
    if low.starts_with("person-kimi-k3-1-pro-highspeed") {
        return "kimi-k3.1-pro-highspeed".to_string();
    }
    if low.starts_with("person-kimi-k3-1-pro") {
        return "kimi-k3.1-pro".to_string();
    }
    if low.starts_with("person-kimi-k3") {
        return "kimi-k3".to_string();
    }
    if low.starts_with("person-glm-5-3-flash") {
        return "glm-5.3-flash".to_string();
    }
    if low.starts_with("person-glm-5-3") {
        return "glm-5.3".to_string();
    }
    if low.starts_with("person-glm-5-4") {
        return "glm-5.4".to_string();
    }
    if low.starts_with("person-qwen3-8-flash") {
        return "qwen3.8-flash".to_string();
    }
    if low.starts_with("person-qwen3-8-max") {
        return "qwen3.8-max".to_string();
    }
    if low.starts_with("person-qwen4-max") {
        return "qwen4-max".to_string();
    }
    trimmed.to_string()
}

fn cache_model_specs(specs: &[DoubaoModelSpec]) {
    if specs.is_empty() {
        return;
    }
    let mut reg = live_model_registry()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    for spec in specs {
        let wire_low = spec.model_item_key.trim().to_ascii_lowercase();
        let friendly_low = spec.friendly_id.trim().to_ascii_lowercase();
        if !wire_low.is_empty() {
            reg.insert(wire_low, spec.clone());
        }
        if !friendly_low.is_empty() {
            reg.insert(friendly_low, spec.clone());
        }
    }
}

/// 解析模型完整路由规格（优先命中在线目录缓存，其次命中内置映射表，未知原始 `model_item_key` 直接透传）。
pub fn resolve_model_spec(model: &str) -> DoubaoModelSpec {
    let trimmed = model.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Ok(reg) = live_model_registry().read() {
        if let Some(hit) = reg.get(&lower) {
            return hit.clone();
        }
        // 若传入的是历史别名（如 deepseek-v3 / kimi-k3.1-pro-fast），先归一化到友好 ID 再查在线缓存
        if let Some(builtin) = builtin_model_spec(trimmed) {
            if let Some(live) = reg.get(&builtin.friendly_id.to_ascii_lowercase()) {
                return live.clone();
            }
            return builtin;
        }
    } else if let Some(builtin) = builtin_model_spec(trimmed) {
        return builtin;
    }

    if lower.starts_with("person-") {
        DoubaoModelSpec::work(
            trimmed,
            &canonical_friendly_id(trimmed),
            Some("300k_230"),
            Some("300000"),
            5,
        )
    } else {
        DoubaoModelSpec::work(
            trimmed,
            &canonical_friendly_id(trimmed),
            Some("256k"),
            Some("256000"),
            4,
        )
    }
}

/// 将友好模型 ID 或别名解析为豆包上游真实 `model_item_key`（未知原始 key 原样透传）。
pub fn resolve_model_key(model: &str) -> String {
    resolve_model_spec(model).model_item_key
}

fn value_as_trimmed_string(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    if let Some(n) = v.as_i64() {
        return Some(n.to_string());
    }
    if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    None
}

fn looks_like_doubao_model_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 80
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn parse_menu_item_spec(
    item: &Value,
    fallback_mode_id: Option<&str>,
    fallback_agent_mode: Option<i64>,
) -> Option<DoubaoModelSpec> {
    if item
        .pointer("/subscribe_config/need_upgrade")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return None;
    }
    let key = item
        .get("model_item_key")
        .and_then(value_as_trimmed_string)?;
    if !looks_like_doubao_model_key(&key) {
        return None;
    }
    let friendly_id = canonical_friendly_id(&key);
    let builtin = builtin_model_spec(&key).or_else(|| builtin_model_spec(&friendly_id));

    let conv_modes: Vec<String> = item
        .get("conversation_mode_list")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(value_as_trimmed_string)
                .map(|s| s.to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    let list_has_office = conv_modes.iter().any(|m| m == "office");
    let list_chat_only =
        !conv_modes.is_empty() && !list_has_office && conv_modes.iter().any(|m| m == "chat");

    let mode_id = item
        .get("default_mode")
        .or_else(|| item.get("mode_id"))
        .and_then(value_as_trimmed_string)
        .or_else(|| {
            fallback_mode_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            if list_has_office {
                Some("3".to_string())
            } else if list_chat_only {
                Some("1".to_string())
            } else {
                None
            }
        })
        .or_else(|| builtin.as_ref().map(|b| b.mode_id.clone()))
        .unwrap_or_else(|| {
            if key == "0" {
                "1".to_string()
            } else {
                "3".to_string()
            }
        });

    let agent_mode = item
        .get("agent_mode")
        .and_then(Value::as_i64)
        .or(fallback_agent_mode)
        .or(if list_has_office {
            Some(1)
        } else if list_chat_only {
            Some(2)
        } else {
            None
        })
        .or_else(|| builtin.as_ref().map(|b| b.agent_mode))
        .unwrap_or_else(|| if mode_id == "1" { 2 } else { 1 });

    let is_chat = mode_id == "1" || agent_mode == 2;
    let conversation_mode = if is_chat { 0 } else { 2 };
    let need_deep_think = if is_chat && key == "0" {
        0
    } else if is_chat {
        3
    } else {
        10001
    };

    let extra = item.get("model_extra_params");
    let memory_profile = extra
        .and_then(|e| e.get("memory_profile"))
        .and_then(value_as_trimmed_string)
        .or_else(|| builtin.as_ref().and_then(|b| b.memory_profile.clone()))
        .or_else(|| {
            if key.starts_with("person-") {
                Some("300k_230".to_string())
            } else if !is_chat {
                Some("256k".to_string())
            } else {
                None
            }
        });
    let total_window_size = extra
        .and_then(|e| e.get("total_window_size"))
        .or_else(|| item.get("context_window"))
        .and_then(value_as_trimmed_string)
        .map(|s| {
            if s.eq_ignore_ascii_case("256k") {
                "256000".to_string()
            } else {
                s
            }
        })
        .or_else(|| builtin.as_ref().and_then(|b| b.total_window_size.clone()))
        .or_else(|| {
            if key.starts_with("person-") {
                Some("300000".to_string())
            } else if !is_chat {
                Some("256000".to_string())
            } else {
                None
            }
        });

    let default_effort = item
        .pointer("/reasoning_effort_config/default_level")
        .and_then(Value::as_u64)
        .and_then(|n| u8::try_from(n).ok())
        .or_else(|| builtin.as_ref().map(|b| b.default_effort))
        .unwrap_or_else(|| {
            if key.starts_with("person-") || key == "5" {
                5
            } else if is_chat {
                3
            } else {
                4
            }
        })
        .clamp(3, 7);

    Some(DoubaoModelSpec {
        model_item_key: key,
        friendly_id,
        mode_id,
        agent_mode,
        conversation_mode,
        need_deep_think,
        memory_profile,
        total_window_size,
        default_effort,
    })
}

/// 解析豆包 `POST /alice/slot/action_bar_v3/brief_list` 返回的模型目录。
pub fn parse_brief_list_models(v: &Value) -> Vec<DoubaoModelSpec> {
    let Some(entries) = v.pointer("/data/entry_list").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut ordered: Vec<&Value> = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry
            .get("action_bar_key")
            .and_then(Value::as_str)
            .is_some_and(|k| k == "coco_deep_thinking")
        {
            ordered.push(entry);
        }
    }
    for entry in entries {
        if !entry
            .get("action_bar_key")
            .and_then(Value::as_str)
            .is_some_and(|k| k == "coco_deep_thinking")
        {
            ordered.push(entry);
        }
    }

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for entry in ordered {
        let items = entry
            .pointer("/active_switch_conf/menu_conf_v2/model_list/item_list")
            .or_else(|| entry.pointer("/active_switch_conf/menu_conf/item_list"))
            .and_then(Value::as_array);
        let Some(items) = items else {
            continue;
        };
        for item in items {
            if let Some(spec) = parse_menu_item_spec(item, None, None) {
                if seen.insert(spec.model_item_key.clone()) {
                    out.push(spec);
                }
            }
        }
    }
    out
}

fn find_balanced_json_object_end(src: &str, start: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let mut depth: usize = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate().skip(start) {
        if escaped {
            escaped = false;
            continue;
        }
        if in_string && b == b'\\' {
            escaped = true;
            continue;
        }
        if b == b'"' {
            in_string = !in_string;
            continue;
        }
        if in_string {
            continue;
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(idx + 1);
            }
        }
    }
    None
}

/// 从豆包 `/chat/` SSR HTML 页面的 `"modeSelectData": { ... }` 中提取完整豆包工作（office）模型目录。
pub fn parse_chat_page_models(html: &str) -> Vec<DoubaoModelSpec> {
    const MARKER: &str = "\"modeSelectData\"";
    let mut search_from = 0usize;
    while let Some(rel) = html[search_from..].find(MARKER) {
        let mut pos = search_from + rel + MARKER.len();
        search_from = pos;
        let bytes = html.as_bytes();
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes.get(pos) != Some(&b':') {
            continue;
        }
        pos += 1;
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes.get(pos) != Some(&b'{') {
            continue;
        }
        let Some(end) = find_balanced_json_object_end(html, pos) else {
            continue;
        };
        let Ok(data) = serde_json::from_str::<Value>(&html[pos..end]) else {
            continue;
        };
        let conf = data.get("menuConfV2").or_else(|| data.get("menuConf"));
        let Some(conf) = conf else {
            continue;
        };

        let mut out = Vec::new();
        let mut seen = HashSet::new();

        if let Some(modes) = conf
            .pointer("/mode_list/item_list")
            .and_then(Value::as_array)
        {
            // 第一遍优先解析 office（豆包工作）模式，第二遍补充 chat（普通对话）模式。
            for want_office in [true, false] {
                for mode in modes {
                    let conv_mode = mode
                        .get("default_conversation_mode")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let is_office = conv_mode.eq_ignore_ascii_case("office");
                    let is_chat = conv_mode.eq_ignore_ascii_case("chat")
                        || mode
                            .get("mode_id")
                            .and_then(value_as_trimmed_string)
                            .as_deref()
                            == Some("1");
                    if want_office && !is_office {
                        continue;
                    }
                    if !want_office && (is_office || !is_chat) {
                        continue;
                    }
                    let mode_id = mode.get("mode_id").and_then(value_as_trimmed_string);
                    let agent_mode = mode.get("agent_mode").and_then(Value::as_i64);
                    if let Some(items) = mode
                        .pointer("/model_list/item_list")
                        .and_then(Value::as_array)
                    {
                        for item in items {
                            if let Some(spec) =
                                parse_menu_item_spec(item, mode_id.as_deref(), agent_mode)
                            {
                                if seen.insert(spec.model_item_key.clone()) {
                                    out.push(spec);
                                }
                            }
                        }
                    }
                }
            }
        }

        if out.is_empty() {
            if let Some(items) = conf
                .pointer("/model_list/item_list")
                .or_else(|| conf.get("item_list"))
                .and_then(Value::as_array)
            {
                for item in items {
                    if let Some(spec) = parse_menu_item_spec(item, Some("3"), Some(1)) {
                        if seen.insert(spec.model_item_key.clone()) {
                            out.push(spec);
                        }
                    }
                }
            }
        }

        if !out.is_empty() {
            return out;
        }
    }
    Vec::new()
}

pub fn normalize_cookie_header(raw_cookie: &str) -> String {
    let trimmed = raw_cookie.trim();
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(c) = v
                .get("cookie")
                .and_then(Value::as_str)
                .or_else(|| v.pointer("/auth/cookie").and_then(Value::as_str))
                .or_else(|| v.get("Cookie").and_then(Value::as_str))
            {
                return c
                    .trim()
                    .strip_prefix("Cookie:")
                    .or_else(|| c.trim().strip_prefix("cookie:"))
                    .unwrap_or(c.trim())
                    .trim()
                    .to_string();
            }
        }
    }
    trimmed
        .strip_prefix("Cookie:")
        .or_else(|| trimmed.strip_prefix("cookie:"))
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

/// 对外导出的豆包 Cookie 归一化入口（兼容 JSON 包装凭证与 `Cookie:` 前缀），供 `Set-Cookie` / `x-ms-token` 合并复用。
pub fn normalize_cookie_header_pub(raw: &str) -> String {
    normalize_cookie_header(raw)
}

fn extract_uid_from_cookie(raw_cookie: &str) -> Option<String> {
    if let Some(multi) = extract_cookie_value(raw_cookie, "multi_sids") {
        let cleaned = multi.trim().trim_matches('"');
        let lower = cleaned.to_ascii_lowercase();
        let prefix = lower
            .find("%3a")
            .map(|i| &cleaned[..i])
            .or_else(|| cleaned.find(':').map(|i| &cleaned[..i]))
            .unwrap_or(cleaned);
        let digits = prefix.trim();
        if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
            return Some(digits.to_string());
        }
    }
    for key in ["uid_tt", "uid_tt_ss", "passport_user_id"] {
        if let Some(val) = extract_cookie_value(raw_cookie, key) {
            let cleaned = val.trim().trim_matches('"');
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

/// 从豆包 Cookie（或 JSON 包装凭证）提取稳定的账号唯一身份标识，用于多账号去重与防误覆写：
/// - 优先 1：`multi_sids` 前导数字 UID → `doubao:uid:{uid}`；
/// - 优先 2：`uid_tt` / `uid_tt_ss` / `passport_user_id` → `doubao:uid:{val}`；
/// - 兜底 3：`sid_tt` / `sessionid_ss` / `sessionid` 的 SHA-256 前 16 位 → `doubao:sid:{hash16}`。
pub fn extract_account_identity(raw_cookie: &str) -> Option<String> {
    if let Some(uid) = extract_uid_from_cookie(raw_cookie) {
        return Some(format!("doubao:uid:{uid}"));
    }
    for key in ["sid_tt", "sessionid_ss", "sessionid"] {
        if let Some(val) = extract_cookie_value(raw_cookie, key) {
            let cleaned = val.trim();
            if !cleaned.is_empty() {
                let hash = super::common::sha256_hex(cleaned.as_bytes());
                return Some(format!("doubao:sid:{}", &hash[..16]));
            }
        }
    }
    None
}

fn stable_tab_uuid(seed: &str) -> String {
    let h = super::common::sha256_hex(format!("doubao:web_tab_id:{seed}").as_bytes());
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn encode_query_component(raw: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

fn lookup_pinned_machine_id(scope: Option<&str>, provider_name: Option<&str>) -> Option<String> {
    if let Some(sc) = scope.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(pin) = crate::outbound::pinned_machine_id_for_scope(sc) {
            return Some(pin);
        }
        let bare = sc
            .strip_prefix("doubao:")
            .or_else(|| sc.strip_prefix("provider:"))
            .unwrap_or(sc)
            .trim();
        if !bare.is_empty() {
            if let Some(pin) =
                crate::outbound::pinned_machine_id_for_scope(&format!("doubao:{bare}"))
                    .or_else(|| {
                        crate::outbound::pinned_machine_id_for_scope(&format!("provider:{bare}"))
                    })
                    .or_else(|| crate::outbound::pinned_machine_id_for_scope(bare))
            {
                return Some(pin);
            }
        }
    }
    if let Some(name) = provider_name.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(pin) = crate::outbound::pinned_machine_id_for_scope(name)
            .or_else(|| crate::outbound::pinned_machine_id_for_scope(&format!("doubao:{name}")))
            .or_else(|| crate::outbound::pinned_machine_id_for_scope(&format!("provider:{name}")))
        {
            return Some(pin);
        }
    }
    None
}

fn build_browser_query_with_pin(
    scope: Option<&str>,
    provider_name: Option<&str>,
    raw_cookie: &str,
    explicit_pin: Option<&str>,
) -> String {
    let pinned = explicit_pin
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| lookup_pinned_machine_id(scope, provider_name));
    let account_scope_seed = scope
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("preference"))
        .map(|s| {
            s.strip_prefix("doubao:")
                .or_else(|| s.strip_prefix("provider:"))
                .unwrap_or(s)
                .trim()
                .to_string()
        })
        .filter(|s| !s.is_empty());
    let seed = pinned
        .filter(|s| !s.trim().is_empty())
        .or(account_scope_seed)
        .or_else(|| extract_account_identity(raw_cookie))
        .or_else(|| {
            provider_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| normalize_cookie_header(raw_cookie));
    let did = stable_numeric_id(&seed, "device_id");
    let fp = extract_cookie_value(raw_cookie, "s_v_web_id").unwrap_or_else(|| {
        let h = super::common::sha256_hex(format!("doubao:fp:{seed}").as_bytes());
        format!("verify_{}", &h[..16])
    });
    let tab_id = stable_tab_uuid(&seed);
    let mut query = format!(
        "aid={DOUBAO_PASSPORT_AID}&real_aid={DOUBAO_PASSPORT_AID}&device_id={did}&web_id={did}&tea_uuid={did}&fp={}&version_code=20800&pc_version=3.45.7&device_platform=web&doubao_device_platform=web&web_platform=browser&samantha_web=1&language=zh&region=CN&tz_name=Asia%2FShanghai&use-olympus-account=1&web_tab_id={tab_id}",
        encode_query_component(&fp),
    );
    if let Some(ms_token) = extract_cookie_value(raw_cookie, "msToken") {
        query.push_str("&msToken=");
        query.push_str(&encode_query_component(&ms_token));
    }
    query
}

/// 构造豆包官方浏览器端验证通过的完整查询参数串（按固定设备指纹或账号 Cookie 身份确定性派生
/// `device_id`/`web_id`/`tea_uuid`/`fp`/`web_tab_id`，并透传 Cookie 中的 `s_v_web_id` 与 `msToken`）。
pub fn build_browser_query(scope: Option<&str>, raw_cookie: &str) -> String {
    build_browser_query_with_pin(scope, None, raw_cookie, None)
}

/// 同时按 `scope`（`doubao:{id}` / `provider:{id}`）与 `provider_name` 检索固定设备指纹并构造统一浏览器查询串。
pub fn build_browser_query_with_name(
    scope: Option<&str>,
    provider_name: Option<&str>,
    raw_cookie: &str,
) -> String {
    build_browser_query_with_pin(scope, provider_name, raw_cookie, None)
}

fn build_doubao_query_string(scope: Option<&str>, raw_cookie: &str) -> String {
    build_browser_query(scope, raw_cookie)
}

/// 实时拉取豆包在线模型目录（合并 `action_bar_v3/brief_list` 与 `/chat/` SSR `modeSelectData`），
/// 并将全部发现的 `model_item_key` & 模式参数写入内存注册表；双探测均为空时回退至 [`SEED_MODELS`]。
pub async fn fetch_live_model_catalog(
    raw_cookie: &str,
    scope: Option<&str>,
) -> std::result::Result<Vec<String>, String> {
    fetch_live_model_catalog_with_origin(DEFAULT_ORIGIN, raw_cookie, scope).await
}

/// 可指定上游 `origin` 的豆包在线模型目录拉取入口（用于支持自定义或本地 Mock 上游）。
pub async fn fetch_live_model_catalog_with_origin(
    origin: &str,
    raw_cookie: &str,
    scope: Option<&str>,
) -> std::result::Result<Vec<String>, String> {
    if raw_cookie.trim().is_empty() {
        return Err("豆包 Cookie 为空，无法拉取模型目录".to_string());
    }
    let base_origin = resolve_doubao_origin(origin);
    let client = match scope.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sc) => crate::outbound::http_client_for_account(sc),
        None => crate::outbound::http_client(),
    };
    let query = build_doubao_query_string(scope, raw_cookie);
    let base_hdrs = build_headers(raw_cookie);

    let mut discovered: Vec<DoubaoModelSpec> = Vec::new();
    let mut seen_wire: HashSet<String> = HashSet::new();
    let mut auth_error: Option<String> = None;

    // 1. POST /alice/slot/action_bar_v3/brief_list
    let brief_url = format!("{base_origin}/alice/slot/action_bar_v3/brief_list?{query}");
    let mut brief_req = client
        .post(&brief_url)
        .timeout(Duration::from_secs(20))
        .header("Content-Type", "application/json");
    for (k, v) in &base_hdrs {
        if k.eq_ignore_ascii_case("accept") {
            brief_req = brief_req.header("Accept", "application/json");
        } else {
            brief_req = brief_req.header(k.as_str(), v.as_str());
        }
    }
    if let Ok(resp) = brief_req
        .json(&json!({ "language_code": "zh", "bot_id": DEFAULT_BOT_ID }))
        .send()
        .await
    {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status == 401 || status == 403 {
            auth_error = Some(format!(
                "豆包登录态已失效（brief_list 返回 HTTP {status}），请重新登录"
            ));
        } else if let Some(err) = classify_doubao_error("豆包", status, &text) {
            if err.kind == crate::error::UpstreamKind::Auth {
                auth_error = Some(err.message);
            }
        }
        if (200..300).contains(&status) {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                for spec in parse_brief_list_models(&val) {
                    if seen_wire.insert(spec.model_item_key.clone()) {
                        discovered.push(spec);
                    }
                }
            }
        }
    }

    // 2. GET /chat/ SSR HTML 提取完整豆包工作 office & chat 模型目录（并覆盖/补充富元数据）
    let chat_url = format!("{base_origin}/chat/?{query}");
    let mut chat_req = client.get(&chat_url).timeout(Duration::from_secs(25));
    for (k, v) in &base_hdrs {
        if k.eq_ignore_ascii_case("accept") {
            chat_req = chat_req.header("Accept", "text/html,application/xhtml+xml");
        } else {
            chat_req = chat_req.header(k.as_str(), v.as_str());
        }
    }
    if let Ok(resp) = chat_req.send().await {
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            auth_error.get_or_insert_with(|| {
                format!("豆包登录态已失效（/chat/ 返回 HTTP {status}），请重新登录")
            });
        } else if (200..300).contains(&status) {
            if let Ok(html) = resp.text().await {
                let ssr_specs = parse_chat_page_models(&html);
                if !ssr_specs.is_empty() {
                    // SSR office 目录元数据最完整（含 mode_id / memory_profile / effort），优先更新同名条目
                    let mut by_key: HashMap<String, usize> = discovered
                        .iter()
                        .enumerate()
                        .map(|(i, s)| (s.model_item_key.clone(), i))
                        .collect();
                    for spec in ssr_specs {
                        if let Some(&idx) = by_key.get(&spec.model_item_key) {
                            discovered[idx] = spec;
                        } else {
                            by_key.insert(spec.model_item_key.clone(), discovered.len());
                            discovered.push(spec);
                        }
                    }
                }
            }
        }
    }

    if discovered.is_empty() {
        if let Some(err) = auth_error {
            return Err(err);
        }
        return Ok(SEED_MODELS.iter().map(|s| (*s).to_string()).collect());
    }

    cache_model_specs(&discovered);

    let mut ids = Vec::with_capacity(discovered.len());
    let mut seen_id = HashSet::new();
    for spec in &discovered {
        if !spec.friendly_id.is_empty() && seen_id.insert(spec.friendly_id.clone()) {
            ids.push(spec.friendly_id.clone());
        }
    }
    if ids.is_empty() {
        return Ok(SEED_MODELS.iter().map(|s| (*s).to_string()).collect());
    }
    Ok(ids)
}

/// 识别豆包上游返回的业务错误体或 WebGuard 挑战（例如 `code: 710012001` 登录已过期、HTTP 412、
/// `710020202` 请求参数超限/会话失效、内容审核拦截与额度耗尽），防止网关把 200 错误页误判成空回复。
pub fn classify_doubao_error(
    provider_name: &str,
    status: u16,
    body: &str,
) -> Option<crate::error::UpstreamError> {
    if status == 412 {
        return Some(crate::error::UpstreamError::new(
            crate::error::UpstreamKind::RateLimit,
            429,
            format!(
                "豆包「{provider_name}」触发 WebGuard 风控挑战（HTTP 412）— 请在豆包页面完成验证或切换其他账号"
            ),
        ));
    }
    let trimmed = body.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(trimmed).ok()?;
    // 正常流式帧或聊天响应绝不误判为错误
    if status == 200
        && (v.get("choices").is_some()
            || v.get("patch_op").is_some()
            || v.get("event").is_some()
            || v.get("ack_client_meta").is_some()
            || v.get("end_type").is_some())
    {
        return None;
    }
    let parse_code = |val: &Value| -> Option<i64> {
        val.as_i64()
            .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    };
    let code = v
        .get("code")
        .and_then(parse_code)
        .or_else(|| v.get("error_code").and_then(parse_code))
        .or_else(|| v.pointer("/data/error_code").and_then(parse_code))
        .or_else(|| v.pointer("/data/code").and_then(parse_code))
        .or_else(|| v.pointer("/error/code").and_then(parse_code))
        .or_else(|| v.get("status_code").and_then(parse_code))?;
    if code == 0 || (code == 200 && status < 400) {
        return None;
    }
    let msg = v
        .get("error_msg")
        .and_then(Value::as_str)
        .or_else(|| v.pointer("/data/error_msg").and_then(Value::as_str))
        .or_else(|| v.get("msg").and_then(Value::as_str))
        .or_else(|| v.pointer("/data/description").and_then(Value::as_str))
        .or_else(|| v.pointer("/data/message").and_then(Value::as_str))
        .or_else(|| v.pointer("/error/message").and_then(Value::as_str))
        .or_else(|| v.get("message").and_then(Value::as_str))
        .unwrap_or("未知错误")
        .trim();
    let lower = msg.to_ascii_lowercase();
    // 710020202 为请求参数错误（单次超 256 KiB 或旧会话 ID 失效），必须在 is_auth 关键字扫描前拦截，
    // 防止消息含 "session" / "过期" 时误判为登录失效导致整个号池被封禁！
    if code == 710020202 {
        return Some(crate::error::UpstreamError::new(
            crate::error::UpstreamKind::BadRequest,
            400,
            format!(
                "豆包「{provider_name}」请求参数无效或超限（code=710020202：{msg}，单次提示上限约 256 KiB 或旧会话已失效）"
            ),
        ));
    }
    let is_auth = code == 710012001
        || code == 10000
        || code == 401
        || lower.contains("login")
        || lower.contains("session")
        || lower.contains("auth")
        || msg.contains("登录")
        || msg.contains("过期")
        || msg.contains("未授权");
    if is_auth {
        return Some(crate::error::UpstreamError::new(
            crate::error::UpstreamKind::Auth,
            401,
            format!(
                "豆包「{provider_name}」登录态已失效（code={code}：{msg}）— 请先打开本机豆包桌面客户端刷新登录，再点击「一键同步本机豆包客户端」"
            ),
        ));
    }
    let is_moderation = msg.contains("涉嫌违反")
        || msg.contains("使用规范")
        || msg.contains("内容安全")
        || lower.contains("sensitive");
    if is_moderation {
        return Some(crate::error::UpstreamError::new(
            crate::error::UpstreamKind::BadRequest,
            400,
            format!("豆包「{provider_name}」内容安全审核拦截（code={code}：{msg}）"),
        ));
    }
    let is_quota = msg.contains("额度")
        || msg.contains("积分不足")
        || msg.contains("用完")
        || msg.contains("次数已达上限")
        || msg.contains("升级会员")
        || lower.contains("quota")
        || lower.contains("exhausted")
        || lower.contains("upgrade");
    if is_quota {
        return Some(crate::error::UpstreamError::new(
            crate::error::UpstreamKind::Quota,
            402,
            format!("豆包「{provider_name}」账号额度已耗尽（code={code}：{msg}）"),
        ));
    }
    let is_challenge = matches!(
        code,
        710022004 | 710010702 | 710020702 | 710022002 | 712010702
    );
    if is_challenge {
        return Some(crate::error::UpstreamError::new(
            crate::error::UpstreamKind::RateLimit,
            429,
            format!(
                "豆包「{provider_name}」触发风控或人机验证（code={code}：{msg}）— 请在豆包页面完成验证或切换其他账号"
            ),
        ));
    }
    let is_rl = status == 429
        || matches!(code, 710022005 | 710022006)
        || lower.contains("rate")
        || lower.contains("limit")
        || msg.contains("频繁")
        || msg.contains("限流");
    if is_rl {
        return Some(crate::error::UpstreamError::new(
            crate::error::UpstreamKind::RateLimit,
            429,
            format!("豆包「{provider_name}」触发频率限制（code={code}：{msg}）"),
        ));
    }
    Some(crate::error::UpstreamError::new(
        crate::error::UpstreamKind::Upstream,
        if status >= 400 { status } else { 502 },
        format!("豆包「{provider_name}」上游返回业务错误（code={code}：{msg}）"),
    ))
}

/// 解析一次豆包 SSE 事件提取出的增量内容与控制信号。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DoubaoSsePiece {
    pub text: Option<String>,
    pub thinking: Option<String>,
    pub brief: Option<String>,
    pub finished: bool,
    pub conversation_id: Option<String>,
    pub error_code: Option<i64>,
    pub error_msg: Option<String>,
}

/// 组装发往 `https://www.doubao.com/chat/completion` 的请求头（自动归一化 JSON/Cookie 凭证、提取 CSRF 与生成浏览器客户端提示头）。
pub fn build_headers(raw_cookie: &str) -> Vec<(String, String)> {
    let cookie = normalize_cookie_header(raw_cookie);
    let csrf = extract_cookie_value(&cookie, "passport_csrf_token")
        .or_else(|| extract_cookie_value(&cookie, "passport_csrf_token_default"));
    let flow_trace = format!("04-{}", Uuid::new_v4().simple());
    let mut headers = vec![
        ("Cookie".into(), cookie),
        ("Origin".into(), DEFAULT_ORIGIN.into()),
        ("Referer".into(), format!("{DEFAULT_ORIGIN}/chat/")),
        ("Accept".into(), "text/event-stream".into()),
        ("Accept-Language".into(), "zh-CN,zh;q=0.9".into()),
        ("Agw-Js-Conv".into(), "str".into()),
        ("User-Agent".into(), DEFAULT_UA.into()),
        ("last-event-id".into(), "undefined".into()),
        (
            "sec-ch-ua".into(),
            "\"Chromium\";v=\"147\", \"Not.A/Brand\";v=\"8\", \"Google Chrome\";v=\"147\"".into(),
        ),
        ("sec-ch-ua-mobile".into(), "?0".into()),
        ("sec-ch-ua-platform".into(), "\"macOS\"".into()),
        ("sec-fetch-dest".into(), "empty".into()),
        ("sec-fetch-mode".into(), "cors".into()),
        ("sec-fetch-site".into(), "same-origin".into()),
        ("x-flow-trace".into(), flow_trace),
    ];
    if let Some(token) = csrf {
        headers.push(("x-tt-passport-csrf-token".into(), token));
    }
    headers
}

fn extract_cookie_value(raw_cookie: &str, name: &str) -> Option<String> {
    let stripped = normalize_cookie_header(raw_cookie);
    for part in stripped.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            if k.trim() == name {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn stable_numeric_id(seed: &str, salt: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("doubao:{salt}:{seed}").as_bytes());
    let n = u64::from_be_bytes(digest[..8].try_into().expect("8 bytes"));
    let id = 7_000_000_000_000_000_000u64 + (n % 999_999_999_999_999_999u64);
    id.to_string()
}

/// 附带可选固定设备指纹（`pinned_machine_id`）的豆包 `/chat/completion` URL 构造器。
/// 统一复用 [`build_browser_query`]，保证与 `brief_list`/`preference/get`/对话请求共享同一套
/// `device_id`/`web_id`/`tea_uuid`/`fp`/`msToken`/`web_tab_id`，消除多指纹漂移触发 `710022004` 滑块。
pub fn completion_url_with_pin(
    endpoint_url: &str,
    provider_id: Option<&str>,
    raw_cookie: &str,
    pinned_machine_id: Option<&str>,
) -> String {
    let trimmed = endpoint_url.trim();
    if trimmed.contains('?') || !trimmed.to_ascii_lowercase().contains("www.doubao.com") {
        return trimmed.to_string();
    }
    let query = build_browser_query_with_pin(provider_id, None, raw_cookie, pinned_machine_id);
    format!("{trimmed}?{query}")
}

/// 按统一账号 `scope`（如 `"doubao:{id}"` / `"provider:{id}"`）构造豆包 `/chat/completion` URL。
pub fn completion_url_for_account(base_url: &str, scope: Option<&str>, raw_cookie: &str) -> String {
    let trimmed = base_url.trim();
    if trimmed.contains('?') || !trimmed.to_ascii_lowercase().contains("www.doubao.com") {
        return trimmed.to_string();
    }
    let query = build_browser_query(scope, raw_cookie);
    format!("{trimmed}?{query}")
}

/// 同时按 `provider_id`（`scope`）与 `provider_name` 命中固定机器码构造豆包 `/chat/completion` URL。
pub fn completion_url_for_provider(
    endpoint_url: &str,
    provider_id: Option<&str>,
    provider_name: Option<&str>,
    raw_cookie: &str,
) -> String {
    let trimmed = endpoint_url.trim();
    if trimmed.contains('?') || !trimmed.to_ascii_lowercase().contains("www.doubao.com") {
        return trimmed.to_string();
    }
    let query = build_browser_query_with_pin(provider_id, provider_name, raw_cookie, None);
    format!("{trimmed}?{query}")
}

/// 当请求目标为 `www.doubao.com` 且尚未附带查询参数时，补齐豆包 Web/桌面端统一的浏览器查询参数。
pub fn completion_url(endpoint_url: &str, provider_id: Option<&str>, raw_cookie: &str) -> String {
    completion_url_for_account(endpoint_url, provider_id, raw_cookie)
}

/// 豆包单次提示安全字节上限（预留 JSON 转义与请求封装余量，防止触发 262,144 字节 `710020202` 拒绝）。
pub const DEFAULT_DOUBAO_MAX_PROMPT_BYTES: usize = 235_000;
const MAX_DOUBAO_PROMPT_BYTES: usize = DEFAULT_DOUBAO_MAX_PROMPT_BYTES;

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn tail_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len().saturating_sub(max_bytes);
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn format_doubao_turn(role: &str, content: &str) -> String {
    let trimmed = content.trim();
    match role.trim().to_ascii_lowercase().as_str() {
        "user" => format!("用户：{trimmed}"),
        "assistant" => format!("助手：{trimmed}"),
        "system" | "developer" => format!("系统：{trimmed}"),
        "tool" => format!("工具结果：{trimmed}"),
        "" => trimmed.to_string(),
        other => format!("{other}：{trimmed}"),
    }
}

/// 将系统提示与多轮对话组装为豆包单文本块，并严格控制在 `max_bytes`（默认 235,000 字节）以内：
/// 超长时**优先丢弃较早的中间轮次**，始终保留系统提示词与最新一条用户消息，绝不截断末尾提问。
pub fn format_prompt_for_doubao(
    system: Option<&str>,
    turns: &[(String, String)],
    max_bytes: usize,
) -> String {
    let limit = if max_bytes == 0 {
        DEFAULT_DOUBAO_MAX_PROMPT_BYTES
    } else {
        max_bytes
    };
    let sys_part = system
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("系统：{s}"));

    let formatted: Vec<(bool, String)> = turns
        .iter()
        .filter_map(|(role, content)| {
            let trimmed = content.trim();
            if trimmed.is_empty() {
                return None;
            }
            let is_user = role.trim().eq_ignore_ascii_case("user");
            Some((is_user, format_doubao_turn(role, trimmed)))
        })
        .collect();

    if formatted.is_empty() {
        return sys_part
            .map(|s| truncate_utf8_bytes(&s, limit).to_string())
            .unwrap_or_default();
    }

    // 快速路径：全部轮次直接放得下
    let mut full_parts: Vec<&str> = Vec::with_capacity(formatted.len() + 1);
    if let Some(ref sys) = sys_part {
        full_parts.push(sys.as_str());
    }
    for (_, text) in &formatted {
        full_parts.push(text.as_str());
    }
    let full = full_parts.join("\n");
    if full.len() <= limit {
        return full;
    }

    // 找到锚点：最后一条用户消息（若全是非 user，则取最后一条消息）
    let anchor_idx = formatted
        .iter()
        .rposition(|(is_user, _)| *is_user)
        .unwrap_or(formatted.len() - 1);
    let anchor = &formatted[anchor_idx].1;
    let older = &formatted[..anchor_idx];
    let newer = &formatted[anchor_idx + 1..];

    // 计算仅保留 system + anchor 的开销；若连两者都超限，优先保住最新用户消息末尾
    let sep_len = if sys_part.is_some() { 1 } else { 0 };
    let sys_len = sys_part.as_ref().map_or(0, String::len);
    if sys_len + sep_len + anchor.len() > limit {
        if let Some(ref sys) = sys_part {
            // 为 anchor 留足空间，必要时先缩减 system，再保留 anchor 的前缀+尾部
            let min_sys = sys.len().min(limit / 3);
            if anchor.len() < limit {
                let sys_budget = limit - anchor.len() - 1;
                let kept_sys = truncate_utf8_bytes(sys, sys_budget);
                return if kept_sys.is_empty() {
                    anchor.clone()
                } else {
                    format!("{kept_sys}\n{anchor}")
                };
            }
            let kept_sys = truncate_utf8_bytes(sys, min_sys);
            let anchor_budget =
                limit.saturating_sub(kept_sys.len() + if kept_sys.is_empty() { 0 } else { 1 });
            let prefix = "用户：";
            let kept_anchor = if anchor.starts_with(prefix) && anchor_budget > prefix.len() {
                let body = &anchor[prefix.len()..];
                let tail = tail_utf8_bytes(body, anchor_budget - prefix.len());
                format!("{prefix}{tail}")
            } else {
                tail_utf8_bytes(anchor, anchor_budget).to_string()
            };
            return if kept_sys.is_empty() {
                kept_anchor
            } else {
                format!("{kept_sys}\n{kept_anchor}")
            };
        } else {
            let prefix = "用户：";
            return if anchor.starts_with(prefix) && limit > prefix.len() {
                let body = &anchor[prefix.len()..];
                let tail = tail_utf8_bytes(body, limit - prefix.len());
                format!("{prefix}{tail}")
            } else {
                tail_utf8_bytes(anchor, limit).to_string()
            };
        }
    }

    // system + anchor 放得下：从新到旧尽量多保留最近对话，优先丢弃最老的中间轮次
    let mut used = sys_len + sep_len + anchor.len();
    let mut kept_newer: Vec<&str> = Vec::new();
    for (_, text) in newer.iter().rev() {
        let need = 1 + text.len();
        if used + need <= limit {
            used += need;
            kept_newer.push(text.as_str());
        } else {
            break;
        }
    }
    kept_newer.reverse();

    const OMIT_MARKER: &str = "[...已省略较早对话...]";
    let mut kept_older: Vec<&str> = Vec::new();
    let mut dropped_any = false;
    for (rev_idx, (_, text)) in older.iter().rev().enumerate() {
        let remaining_older = older.len() - 1 - rev_idx;
        let marker_reserve = if remaining_older > 0 {
            1 + OMIT_MARKER.len()
        } else {
            0
        };
        let need = 1 + text.len();
        if used + need + marker_reserve <= limit {
            used += need;
            kept_older.push(text.as_str());
        } else {
            dropped_any = true;
            break;
        }
    }
    kept_older.reverse();

    let mut out_parts: Vec<&str> = Vec::with_capacity(kept_older.len() + kept_newer.len() + 3);
    if let Some(ref sys) = sys_part {
        out_parts.push(sys.as_str());
    }
    if dropped_any && used + 1 + OMIT_MARKER.len() <= limit {
        out_parts.push(OMIT_MARKER);
    }
    out_parts.extend(kept_older);
    out_parts.push(anchor.as_str());
    out_parts.extend(kept_newer);
    out_parts.join("\n")
}

// ---------- 线程安全多轮会话复用缓存（按账号 scope + 模型键隔离） ----------

const DOUBAO_CONV_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const DOUBAO_CONV_CACHE_CAP: usize = 512;

type DoubaoConversationCache = Mutex<HashMap<(String, String), (String, Instant)>>;

static DOUBAO_CONVERSATION_CACHE: OnceLock<DoubaoConversationCache> = OnceLock::new();

fn doubao_conversation_cache() -> &'static DoubaoConversationCache {
    DOUBAO_CONVERSATION_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn conv_cache_key(scope: &str, model_key: &str) -> (String, String) {
    let sc = scope.trim().to_ascii_lowercase();
    let mk = resolve_model_key(model_key).trim().to_ascii_lowercase();
    (sc, mk)
}

/// 查询指定账号与模型的可复用豆包 `conversation_id`（超时自动失效）。
pub fn cached_conversation_id(scope: &str, model_key: &str) -> Option<String> {
    let key = conv_cache_key(scope, model_key);
    if key.0.is_empty() || key.1.is_empty() {
        return None;
    }
    let mut map = doubao_conversation_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if let Some((cid, ts)) = map.get(&key) {
        if now.saturating_duration_since(*ts) < DOUBAO_CONV_CACHE_TTL && !cid.is_empty() {
            return Some(cid.clone());
        }
        map.remove(&key);
    }
    None
}

/// 记录上游 `SSE_ACK` 返回的 `conversation_id` 供同账号后续轮次复用。
pub fn record_conversation_id(scope: &str, model_key: &str, conv_id: &str) {
    let key = conv_cache_key(scope, model_key);
    let cid = conv_id.trim();
    if key.0.is_empty() || key.1.is_empty() || cid.is_empty() {
        return;
    }
    let mut map = doubao_conversation_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    map.retain(|_, (_, ts)| now.saturating_duration_since(*ts) < DOUBAO_CONV_CACHE_TTL);
    if map.len() >= DOUBAO_CONV_CACHE_CAP && !map.contains_key(&key) {
        if let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, (_, ts))| *ts)
            .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_key);
        }
    }
    map.insert(key, (cid.to_string(), now));
}

/// 清除已失效或被上游 `710020202` 拒绝的缓存 `conversation_id`（`model_key` 为空时清除该账号全部缓存）。
pub fn clear_conversation_id(scope: &str, model_key: &str) {
    let sc = scope.trim().to_ascii_lowercase();
    if sc.is_empty() {
        return;
    }
    let mut map = doubao_conversation_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if model_key.trim().is_empty() {
        map.retain(|(k_sc, _), _| k_sc != &sc);
    } else {
        let key = conv_cache_key(scope, model_key);
        map.remove(&key);
    }
}

fn parse_reasoning_effort_level(effort: Option<&str>, fallback: u8) -> (u8, bool) {
    let Some(raw) = effort.map(str::trim).filter(|s| !s.is_empty()) else {
        return (fallback.clamp(3, 7), false);
    };
    match raw.to_ascii_lowercase().as_str() {
        "none" | "off" | "0" | "disabled" => (fallback.clamp(3, 7), true),
        "minimal" | "low" | "3" => (3, false),
        "medium" | "mid" | "4" => (4, false),
        "high" | "5" => (5, false),
        "xhigh" | "6" => (6, false),
        "max" | "7" => (7, false),
        _ => (fallback.clamp(3, 7), false),
    }
}

/// 构造豆包 `/chat/completion` 请求 JSON（支持多轮会话复用 `conversation_id`、工作模式完整
/// `general_task_param`/`agent_task_param`/`recovery_option`、推理强度 `reasoning_effort` 与关闭思考开关）。
pub fn encode_chat_body_with_options(
    model: &str,
    prompt: &str,
    conversation_id: Option<&str>,
    reasoning_effort: Option<&str>,
    thinking_disabled: bool,
) -> Value {
    let msg_id = Uuid::new_v4().to_string();
    let block_id = Uuid::new_v4().to_string();
    let unique_key = Uuid::new_v4().to_string();
    let local_conv = format!("local_{}", &Uuid::new_v4().simple().to_string()[..16]);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let now_sec = now_ms / 1000;
    let safe_prompt = truncate_utf8_bytes(prompt, MAX_DOUBAO_PROMPT_BYTES);
    let spec = resolve_model_spec(model);
    let model_key = spec.model_item_key;
    let (effort_num, effort_disables_think) =
        parse_reasoning_effort_level(reasoning_effort, spec.default_effort);
    let effort_str = effort_num.to_string();
    let effective_thinking_disabled = thinking_disabled || effort_disables_think;
    let need_deep_think = if effective_thinking_disabled {
        0
    } else {
        spec.need_deep_think
    };
    let is_work = spec.agent_mode == 1;
    let conv_id = conversation_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let need_create_conversation = conv_id.is_empty();

    let agg_conv_mode = if is_work {
        "2"
    } else if need_deep_think > 0 {
        "1"
    } else {
        ""
    };

    let mut model_extra_params = serde_json::Map::new();
    if let Some(mp) = spec.memory_profile.filter(|s| !s.is_empty()) {
        model_extra_params.insert("memory_profile".into(), Value::String(mp));
    }
    if let Some(tw) = spec.total_window_size.filter(|s| !s.is_empty()) {
        model_extra_params.insert("total_window_size".into(), Value::String(tw));
    }

    let mut model_config = json!({
        "model_item_key": model_key,
        "reasoning_effort": effort_num,
    });
    if !model_extra_params.is_empty() {
        model_config["model_extra_params"] = Value::Object(model_extra_params);
    }

    let agent_task_param = json!({
        "runtime_type": 2,
        "sandbox_auth_type": 1,
        "device_name": "DESKTOP",
        "folder_name": "",
        "local_app_id": DOUBAO_PASSPORT_AID,
        "local_device_id": "",
        "workspace": "",
    });
    let general_task_param = if is_work {
        json!({
            "action": 0,
            "thread_local_message_id": [msg_id],
            "client_option": {
                "enable_sandbox": true,
                "os": "macOS",
                "shared_folder_path": [],
                "workspace": "",
                "sandbox_auth_type": 1,
            },
            "runtime_type": 2,
            "agent_task_param": agent_task_param,
            "server_do_compare": true,
        })
    } else {
        json!({
            "server_do_compare": true,
        })
    };
    let general_task_param_str = general_task_param.to_string();

    let mut conversation_init_ext = json!({
        "model_item_key": model_key,
        "reasoning_effort": effort_str,
        "mode_id": spec.mode_id,
    });
    if is_work {
        conversation_init_ext["agent_task_param"] = Value::String(agent_task_param.to_string());
    }

    let conv_init_opt = json!({ "need_ack_conversation": true });

    json!({
        "client_meta": {
            "local_conversation_id": local_conv,
            "conversation_id": conv_id,
            "bot_id": DEFAULT_BOT_ID,
            "last_section_id": "",
            "last_message_index": Value::Null,
        },
        "messages": [
            {
                "local_message_id": msg_id,
                "content_block": [
                    {
                        "block_type": 10000,
                        "content": {
                            "text_block": {
                                "text": safe_prompt,
                                "icon_url": "",
                                "icon_url_dark": "",
                                "summary": "",
                            },
                            "pc_event_block": "",
                        },
                        "block_id": block_id,
                        "parent_id": "",
                        "meta_info": [],
                        "append_fields": [],
                    }
                ],
                "message_status": 0,
            }
        ],
        "option": {
            "create_time_ms": now_ms,
            "answer_with_suggest": false,
            "agent_mode": spec.agent_mode,
            "need_deep_think": need_deep_think,
            "unique_key": unique_key,
            "start_seq": 0,
            "need_create_conversation": need_create_conversation,
            "conversation_init_option": conv_init_opt,
            "sse_recv_event_options": { "support_chunk_delta": true },
            "support_lazy_fetch_stream": true,
            "is_old_user": true,
            "general_task_param": general_task_param,
            "recovery_option": {
                "is_recovery": false,
                "req_create_time_sec": now_sec,
                "append_sse_event_scene": 0,
            },
            "message_storage_type": 0,
            "conversation_mode": spec.conversation_mode,
            "conversation_init_ext": conversation_init_ext,
            "model_config": model_config,
            "aggregate_params": {
                "mention_skill_list": "[]",
                "mention_plugin_list": "[]",
                "mention_ext": "[{}]",
                "conversation_mode": agg_conv_mode,
                "mode_id": spec.mode_id,
                "model_item_key": model_key,
                "agent_mode": spec.agent_mode.to_string(),
                "reasoning_effort": effort_str,
                "provider_id": "",
            },
        },
        "user_context": [],
        "ext": {
            "general_task_param": general_task_param_str,
            "use_deep_think": need_deep_think.to_string(),
            "agent_mode": spec.agent_mode.to_string(),
            "conversation_init_option": conv_init_opt.to_string(),
            "sub_conv_firstmet_type": "1",
            "is_finish": "1",
            "commerce_credit_config_enable": "0",
        },
    })
}

/// 构造豆包 `/chat/completion` 请求 JSON（向后兼容入口，委托至 [`encode_chat_body_with_options`]）。
pub fn encode_chat_body(model: &str, prompt_text: &str) -> Value {
    encode_chat_body_with_options(model, prompt_text, None, None, false)
}

const RECENT_THINKING_BLOCK_CAP: usize = 256;
static RECENT_THINKING_BLOCKS: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();

fn remember_thinking_block_id(id: &str) {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return;
    }
    let q = RECENT_THINKING_BLOCKS.get_or_init(|| Mutex::new(VecDeque::new()));
    if let Ok(mut guard) = q.lock() {
        if !guard.iter().any(|s| s == trimmed) {
            if guard.len() >= RECENT_THINKING_BLOCK_CAP {
                guard.pop_front();
            }
            guard.push_back(trimmed.to_string());
        }
    }
}

fn is_recent_thinking_block_id(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return false;
    }
    RECENT_THINKING_BLOCKS
        .get()
        .and_then(|q| q.lock().ok())
        .is_some_and(|guard| guard.iter().any(|s| s == trimmed))
}

/// 豆包流内块目标类型（用于精准分流 `CHUNK_DELTA` 与 `STREAM_CHUNK`，杜绝思考链泄漏到助手正文）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoubaoBlockKind {
    Thinking,
    Text,
}

/// 有状态豆包 SSE 解析器：
/// - 跟踪 `10040` 思考父块 ID、每块 `DoubaoBlockKind` 与当前活跃目标 `active_target`；
/// - 维护每块 `emitted` 已输出文本，按 `patch_op[].patch_type`（`1` 追加 / 其他累积覆盖求后缀差）彻底消除重复；
/// - 过滤 UI 占位思考标题并对真实标题去重；
/// - 识别 `SSE_ACK` `conversation_id`、`STREAM_ERROR`、`agent_err_real_answer` 与 `block_type = 10082` 澄清提问终止信号。
#[derive(Debug, Default)]
pub struct DoubaoSseState {
    pub thinking_ids: HashSet<String>,
    pub block_kinds: HashMap<String, DoubaoBlockKind>,
    pub active_target: Option<DoubaoBlockKind>,
    pub active_block_key: Option<String>,
    pub message_id: String,
    pub emitted: HashMap<String, String>,
    pub seen_titles: HashSet<String>,
}

impl DoubaoSseState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn parse_event(&mut self, event: &str, v: &Value) -> DoubaoSsePiece {
        parse_sse_event_with_state(self, event, v)
    }

    fn select_message(&mut self, message_id: Option<&str>) {
        let Some(next) = message_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if self.message_id.is_empty() {
            self.message_id = next.to_string();
            let migrated: Vec<(String, String)> = self
                .emitted
                .keys()
                .filter_map(|k| {
                    k.strip_prefix("default:")
                        .map(|rest| (k.clone(), format!("{next}:{rest}")))
                })
                .collect();
            for (old_k, new_k) in migrated {
                if let Some(val) = self.emitted.remove(&old_k) {
                    self.emitted
                        .entry(new_k)
                        .and_modify(|existing| {
                            if val.len() > existing.len() {
                                *existing = val.clone();
                            }
                        })
                        .or_insert(val);
                }
            }
            if let Some(rest) = self
                .active_block_key
                .as_deref()
                .and_then(|k| k.strip_prefix("default:"))
            {
                self.active_block_key = Some(format!("{next}:{rest}"));
            }
            return;
        }
        if self.message_id != next {
            self.message_id = next.to_string();
            self.block_kinds.clear();
            self.active_target = None;
            self.active_block_key = None;
        }
    }
}

fn is_placeholder_thinking_title(raw: &str) -> bool {
    let trimmed = raw.trim().trim_end_matches(['.', '。', '…', ' ', '\t']);
    if trimmed.is_empty() {
        return true;
    }
    if matches!(
        trimmed,
        "思考中"
            | "正在思考"
            | "正在思考中"
            | "已完成思考"
            | "已深度思考"
            | "已完成深度思考"
            | "深度思考"
            | "深度思考中"
            | "思考完成"
            | "正在生成图片"
            | "正在生图"
            | "已完成图片生成"
            | "已完成生图"
    ) {
        return true;
    }
    if trimmed.starts_with("已完成思考")
        || trimmed.starts_with("已深度思考")
        || trimmed.starts_with("已完成深度思考")
    {
        let rest = trimmed
            .strip_prefix("已完成深度思考")
            .or_else(|| trimmed.strip_prefix("已完成思考"))
            .or_else(|| trimmed.strip_prefix("已深度思考"))
            .unwrap_or("")
            .trim();
        if rest.is_empty()
            || ((rest.starts_with('（') && rest.ends_with('）'))
                || (rest.starts_with('(') && rest.ends_with(')')))
        {
            return true;
        }
    }
    let low = trimmed.to_ascii_lowercase();
    matches!(low.as_str(), "thinking" | "thought")
}

fn append_line_piece(dst: &mut String, piece: &str) {
    if piece.is_empty() {
        return;
    }
    if !dst.is_empty() && !dst.ends_with('\n') {
        dst.push('\n');
    }
    dst.push_str(piece);
}

fn reconcile_block_text(
    state: &mut DoubaoSseState,
    block_key: &str,
    kind: DoubaoBlockKind,
    text: &str,
    is_append: bool,
) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let kind_tag = match kind {
        DoubaoBlockKind::Thinking => "thinking",
        DoubaoBlockKind::Text => "text",
    };
    let emitted_key = format!("{block_key}|{kind_tag}");
    let prev = state.emitted.get(&emitted_key).cloned().unwrap_or_default();

    let (delta, next) = if is_append {
        if !prev.is_empty() && text.len() > prev.len() && text.starts_with(&prev) {
            // 某些 patch_type=1 帧仍回传累积快照：仅输出增量尾部，杜绝重复。
            (text[prev.len()..].to_string(), text.to_string())
        } else {
            (text.to_string(), format!("{prev}{text}"))
        }
    } else if text.starts_with(&prev) {
        let tail = &text[prev.len()..];
        if tail.is_empty() {
            return None;
        }
        (tail.to_string(), text.to_string())
    } else if prev.starts_with(text) {
        return None;
    } else {
        (text.to_string(), format!("{prev}{text}"))
    };

    if delta.is_empty() {
        return None;
    }
    state.emitted.insert(emitted_key, next);
    Some(delta)
}

fn extract_ext_expose_reason(v: &Value) -> Option<String> {
    for ptr in ["/content/ext", "/message/ext", "/ext"] {
        let Some(ext_val) = v.pointer(ptr) else {
            continue;
        };
        if let Some(reason) = ext_val
            .get("expose_reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(reason.to_string());
        }
        if let Some(raw_str) = ext_val.as_str() {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw_str) {
                if let Some(reason) = parsed
                    .get("expose_reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(reason.to_string());
                }
            }
        }
    }
    None
}

fn extract_content_blocks(
    blocks: &[Value],
    is_append: bool,
    texts: &mut String,
    thinkings: &mut String,
    finished: &mut bool,
    frame_thinking_ids: &mut HashSet<String>,
    state: &mut DoubaoSseState,
) {
    // 第一遍：收集所有 `10040` 思考容器块 ID
    for b in blocks {
        if b.get("block_type").and_then(Value::as_i64) == Some(10040) {
            if let Some(id) = b
                .get("block_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                frame_thinking_ids.insert(id.to_string());
                remember_thinking_block_id(id);
                state.thinking_ids.insert(id.to_string());
                state
                    .block_kinds
                    .insert(id.to_string(), DoubaoBlockKind::Thinking);
            }
        }
    }

    // 第二遍：提取正文、真实思考内容与交互提问块
    for b in blocks {
        let block_id = b
            .get("block_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let block_is_finish = b.get("is_finish").and_then(Value::as_bool) == Some(true);
        let msg_prefix = if state.message_id.is_empty() {
            "default"
        } else {
            state.message_id.as_str()
        };

        match b.get("block_type").and_then(Value::as_i64) {
            Some(10040) => {
                let bkey = if block_id.is_empty() {
                    format!("{msg_prefix}:10040")
                } else {
                    format!("{msg_prefix}:{block_id}")
                };
                if !block_is_finish {
                    state.active_target = Some(DoubaoBlockKind::Thinking);
                    state.active_block_key = Some(bkey.clone());
                } else if state.active_block_key.as_deref() == Some(bkey.as_str())
                    || state.active_target == Some(DoubaoBlockKind::Thinking)
                {
                    state.active_target = None;
                    state.active_block_key = None;
                }

                // 优先提取真实的嵌套思考文本/摘要，过滤 UI 占位标题
                let mut got_real = false;
                for ptr in [
                    "/content/thinking_block/text",
                    "/content/thinking_block/content",
                    "/content/thinking_block/summary",
                    "/content/text_block/text",
                ] {
                    if let Some(s) = b
                        .pointer(ptr)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if let Some(delta) = reconcile_block_text(
                            state,
                            &bkey,
                            DoubaoBlockKind::Thinking,
                            s,
                            is_append,
                        ) {
                            thinkings.push_str(&delta);
                        }
                        got_real = true;
                        break;
                    }
                }
                if !got_real {
                    if let Some(nested) = b
                        .pointer("/content/thinking_block/content_block")
                        .and_then(Value::as_array)
                    {
                        for (idx, nb) in nested.iter().enumerate() {
                            if let Some(s) = nb
                                .pointer("/content/text_block/text")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                let nkey = format!("{bkey}:nested:{idx}");
                                if let Some(delta) = reconcile_block_text(
                                    state,
                                    &nkey,
                                    DoubaoBlockKind::Thinking,
                                    s,
                                    is_append,
                                ) {
                                    thinkings.push_str(&delta);
                                }
                                got_real = true;
                            }
                        }
                    }
                }
                if !got_real {
                    let fallback_title = [
                        "/content/thinking_block/finish_title",
                        "/content/thinking_block/unfold_streaming_title",
                        "/content/thinking_block/streaming_title",
                    ]
                    .iter()
                    .find_map(|ptr| {
                        b.pointer(ptr)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !is_placeholder_thinking_title(s))
                    });
                    if let Some(title) = fallback_title {
                        if state.seen_titles.insert(title.to_string()) {
                            append_line_piece(thinkings, title);
                        }
                    }
                }
            }
            Some(10000) => {
                let Some(tb) = b.pointer("/content/text_block") else {
                    continue;
                };
                let parent_id = b
                    .get("parent_id")
                    .or_else(|| b.get("parent_block_id"))
                    .or_else(|| b.pointer("/control_info/parent_block_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let icon_deep_think = ["icon_url", "icon_url_dark"].iter().any(|k| {
                    tb.get(*k)
                        .and_then(Value::as_str)
                        .is_some_and(|u| u.to_ascii_lowercase().contains("deep_think"))
                });
                let parent_is_thinking = !parent_id.is_empty()
                    && (frame_thinking_ids.contains(parent_id)
                        || state.thinking_ids.contains(parent_id)
                        || matches!(
                            state.block_kinds.get(parent_id),
                            Some(DoubaoBlockKind::Thinking)
                        )
                        || is_recent_thinking_block_id(parent_id)
                        || parent_id.to_ascii_lowercase().contains("think"));
                let self_is_thinking = !block_id.is_empty()
                    && (frame_thinking_ids.contains(block_id)
                        || state.thinking_ids.contains(block_id)
                        || matches!(
                            state.block_kinds.get(block_id),
                            Some(DoubaoBlockKind::Thinking)
                        ));
                let kind = if icon_deep_think || parent_is_thinking || self_is_thinking {
                    DoubaoBlockKind::Thinking
                } else {
                    DoubaoBlockKind::Text
                };

                let bkey = if block_id.is_empty() {
                    format!("{msg_prefix}:default")
                } else {
                    format!("{msg_prefix}:{block_id}")
                };
                if !block_id.is_empty() {
                    state.block_kinds.insert(block_id.to_string(), kind);
                    if kind == DoubaoBlockKind::Thinking {
                        state.thinking_ids.insert(block_id.to_string());
                        remember_thinking_block_id(block_id);
                    }
                }
                if !block_is_finish {
                    state.active_target = Some(kind);
                    state.active_block_key = Some(bkey.clone());
                } else if state.active_block_key.as_deref() == Some(bkey.as_str())
                    || state.active_target == Some(kind)
                {
                    state.active_target = None;
                    state.active_block_key = None;
                }

                let Some(t) = tb
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                if let Some(delta) = reconcile_block_text(state, &bkey, kind, t, is_append) {
                    match kind {
                        DoubaoBlockKind::Thinking => thinkings.push_str(&delta),
                        DoubaoBlockKind::Text => texts.push_str(&delta),
                    }
                }
            }
            Some(10082) => {
                // 豆包交互式澄清提问块：仅当非未完成分片（is_finish != Some(false)）且已完成或已产出提问文本时
                // 才标记 finished = true，防止流式空壳首帧提前截断澄清问题，同时避免挂死等待 SSE_REPLY_END。
                let raw_is_finish = b.get("is_finish").and_then(Value::as_bool);
                let ask_key = if block_id.is_empty() {
                    format!("{msg_prefix}:ask")
                } else {
                    format!("{msg_prefix}:{block_id}")
                };
                let mut ask_buf = String::new();
                if let Some(questions) = b
                    .pointer("/content/interaction_ask_block/questions")
                    .and_then(Value::as_array)
                {
                    for q in questions {
                        if let Some(title) = q
                            .get("title")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            append_line_piece(&mut ask_buf, title);
                        }
                    }
                } else if let Some(title) = b
                    .pointer("/content/interaction_ask_block/title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    append_line_piece(&mut ask_buf, title);
                }
                if !ask_buf.is_empty() {
                    if let Some(delta) = reconcile_block_text(
                        state,
                        &ask_key,
                        DoubaoBlockKind::Text,
                        &ask_buf,
                        false,
                    ) {
                        append_line_piece(texts, &delta);
                    }
                }
                if raw_is_finish != Some(false) && (block_is_finish || !ask_buf.is_empty()) {
                    *finished = true;
                }
            }
            _ => {}
        }
    }
}

/// 有状态解析豆包单条 SSE 事件（`SSE_ACK` / `CHUNK_DELTA` / `STREAM_CHUNK` / `STREAM_MSG_NOTIFY` /
/// `FULL_MSG_NOTIFY` / `STREAM_ERROR` / `SSE_REPLY_END`）。
pub fn parse_sse_event_with_state(
    state: &mut DoubaoSseState,
    event_name: &str,
    v: &Value,
) -> DoubaoSsePiece {
    let mut out = DoubaoSsePiece::default();
    let msg_id = v
        .get("message_id")
        .or_else(|| v.pointer("/meta/message_id"))
        .or_else(|| v.pointer("/message/message_id"))
        .and_then(value_as_trimmed_string);
    state.select_message(msg_id.as_deref());

    match event_name.trim() {
        "SSE_ACK" => {
            out.conversation_id = v
                .pointer("/ack_client_meta/conversation_id")
                .or_else(|| v.get("conversation_id"))
                .or_else(|| v.pointer("/client_meta/conversation_id"))
                .or_else(|| v.pointer("/meta/conversation_id"))
                .and_then(value_as_trimmed_string);
        }
        "STREAM_ERROR" => {
            let code = v
                .get("error_code")
                .and_then(json_i64)
                .or_else(|| v.get("code").and_then(json_i64))
                .or_else(|| v.pointer("/data/error_code").and_then(json_i64))
                .or_else(|| v.pointer("/data/code").and_then(json_i64));
            let msg = v
                .get("error_msg")
                .and_then(Value::as_str)
                .or_else(|| v.pointer("/data/error_msg").and_then(Value::as_str))
                .or_else(|| v.get("msg").and_then(Value::as_str))
                .or_else(|| v.get("message").and_then(Value::as_str))
                .or_else(|| v.pointer("/data/description").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Doubao stream error");
            out.error_code = code;
            out.error_msg = Some(msg.to_string());
        }
        "CHUNK_DELTA" => {
            if let Some(t) = v
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let block_id = v
                    .get("block_id")
                    .or_else(|| v.get("id"))
                    .and_then(value_as_trimmed_string);
                let kind = match v.get("_thinking").and_then(Value::as_bool) {
                    Some(true) => DoubaoBlockKind::Thinking,
                    Some(false) => DoubaoBlockKind::Text,
                    None => {
                        if let Some(ref bid) = block_id {
                            if let Some(&k) = state.block_kinds.get(bid) {
                                k
                            } else if state.thinking_ids.contains(bid)
                                || is_recent_thinking_block_id(bid)
                            {
                                DoubaoBlockKind::Thinking
                            } else {
                                state.active_target.unwrap_or(DoubaoBlockKind::Text)
                            }
                        } else {
                            state.active_target.unwrap_or(DoubaoBlockKind::Text)
                        }
                    }
                };
                let msg_prefix = if state.message_id.is_empty() {
                    "default"
                } else {
                    state.message_id.as_str()
                };
                let bkey = block_id
                    .as_deref()
                    .map(|bid| format!("{msg_prefix}:{bid}"))
                    .or_else(|| {
                        (state.active_target == Some(kind))
                            .then(|| state.active_block_key.clone())
                            .flatten()
                    })
                    .unwrap_or_else(|| format!("{msg_prefix}:default"));
                let kind_tag = match kind {
                    DoubaoBlockKind::Thinking => "thinking",
                    DoubaoBlockKind::Text => "text",
                };
                let emitted_key = format!("{bkey}|{kind_tag}");
                state.emitted.entry(emitted_key).or_default().push_str(t);
                match kind {
                    DoubaoBlockKind::Thinking => out.thinking = Some(t.to_string()),
                    DoubaoBlockKind::Text => out.text = Some(t.to_string()),
                }
            }
        }
        "STREAM_CHUNK" | "STREAM_MSG_NOTIFY" | "FULL_MSG_NOTIFY" => {
            if event_name.trim() == "STREAM_MSG_NOTIFY" {
                if let Some(reason) = extract_ext_expose_reason(v) {
                    if reason.contains("agent_err_real_answer") {
                        out.error_code = Some(710010702);
                        out.error_msg = Some("豆包工作模式任务运行时异常，请重试".to_string());
                        return out;
                    }
                }
            }
            let mut texts = String::new();
            let mut thinkings = String::new();
            let mut finished = false;
            let mut frame_thinking_ids = HashSet::new();

            if let Some(blocks) = v
                .pointer("/content/content_block")
                .and_then(Value::as_array)
            {
                extract_content_blocks(
                    blocks,
                    false,
                    &mut texts,
                    &mut thinkings,
                    &mut finished,
                    &mut frame_thinking_ids,
                    state,
                );
            }
            if let Some(ops) = v.get("patch_op").and_then(Value::as_array) {
                for op in ops {
                    let is_append = op.get("patch_type").and_then(json_i64) == Some(1);
                    if let Some(blocks) = op
                        .pointer("/patch_value/content_block")
                        .and_then(Value::as_array)
                    {
                        extract_content_blocks(
                            blocks,
                            is_append,
                            &mut texts,
                            &mut thinkings,
                            &mut finished,
                            &mut frame_thinking_ids,
                            state,
                        );
                    }
                }
            }
            if event_name.trim() == "FULL_MSG_NOTIFY" {
                let user_type = v
                    .pointer("/message/user_type")
                    .and_then(|u| {
                        u.as_i64()
                            .or_else(|| u.as_str().and_then(|s| s.parse().ok()))
                    })
                    .unwrap_or(2);
                if user_type == 2 {
                    if let Some(blocks) = v
                        .pointer("/message/content_block")
                        .and_then(Value::as_array)
                    {
                        extract_content_blocks(
                            blocks,
                            false,
                            &mut texts,
                            &mut thinkings,
                            &mut finished,
                            &mut frame_thinking_ids,
                            state,
                        );
                    } else if let Some(raw_content) =
                        v.pointer("/message/content").and_then(Value::as_str)
                    {
                        if let Ok(Value::Array(blocks)) = serde_json::from_str::<Value>(raw_content)
                        {
                            extract_content_blocks(
                                &blocks,
                                false,
                                &mut texts,
                                &mut thinkings,
                                &mut finished,
                                &mut frame_thinking_ids,
                                state,
                            );
                        }
                    }
                }
            }

            if !texts.is_empty() {
                out.text = Some(texts);
            }
            if !thinkings.is_empty() {
                out.thinking = Some(thinkings);
            }
            if finished {
                out.finished = true;
            }
        }
        "SSE_REPLY_END" => {
            out.finished = true;
            if let Some(brief) = v
                .pointer("/msg_finish_attr/brief")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out.brief = Some(brief.to_string());
            }
        }
        _ => {}
    }
    out
}

/// 解析豆包单条 SSE 事件（无状态兼容入口，委托至 [`parse_sse_event_with_state`]）。
pub fn parse_sse_event(event: &str, v: &Value) -> DoubaoSsePiece {
    let mut state = DoubaoSseState::new();
    parse_sse_event_with_state(&mut state, event, v)
}

// ---------- 本机豆包桌面客户端一键探测与收割 ----------

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn doubao_profile_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            roots.push(home.join("Library/Application Support/Doubao"));
            roots.push(home.join("Library/Application Support/DoubaoWork"));
            roots.push(home.join("Library/Application Support/Doubao/User Data"));
            roots.push(home.join("Library/Application Support/DoubaoWork/User Data"));
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(app_data) = std::env::var_os("APPDATA").map(PathBuf::from) {
            roots.push(app_data.join("DoubaoWork/User Data"));
            roots.push(app_data.join("DoubaoWork"));
            roots.push(app_data.join("Doubao/User Data"));
            roots.push(app_data.join("Doubao"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            roots.push(local.join("DoubaoWork/User Data"));
            roots.push(local.join("DoubaoWork"));
            roots.push(local.join("Doubao/User Data"));
            roots.push(local.join("Doubao"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            roots.push(home.join(".config/Doubao"));
            roots.push(home.join(".config/DoubaoWork"));
        }
    }
    roots
}

const CHROMIUM_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;

fn now_chromium_utc_micros() -> i64 {
    let unix_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    unix_secs
        .saturating_add(CHROMIUM_EPOCH_OFFSET_SECS)
        .saturating_mul(1_000_000)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn push_partition_cookies(parent_dir: &Path, out: &mut Vec<PathBuf>) {
    let partitions_dir = parent_dir.join("Partitions");
    if let Ok(parts) = std::fs::read_dir(&partitions_dir) {
        for part in parts.flatten() {
            let pdir = part.path();
            if pdir.is_dir() {
                out.push(pdir.join("Network/Cookies"));
                out.push(pdir.join("Cookies"));
            }
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn push_aha_user_cookies(root: &Path, out: &mut Vec<PathBuf>) {
    let users_dir = root.join("aha/users");
    if let Ok(users) = std::fs::read_dir(&users_dir) {
        for user in users.flatten() {
            let pdir = user.path().join("profile_explorer");
            if pdir.is_dir() {
                out.push(pdir.join("Network/Cookies"));
                out.push(pdir.join("Cookies"));
            }
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn doubao_cookies_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in doubao_profile_roots() {
        // 扫描豆包/豆包工作 `aha/users/*/profile_explorer/{Network/Cookies, Cookies}`、
        // Chromium Profile 目录（Default、Profile 1、Profile 2 ...）及 Electron Partitions/*。
        push_aha_user_cookies(&root, &mut out);
        push_partition_cookies(&root, &mut out);
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name == "Default" || name.starts_with("Profile") {
                    let dir = entry.path();
                    if dir.is_dir() {
                        out.push(dir.join("Network/Cookies"));
                        out.push(dir.join("Cookies"));
                        push_partition_cookies(&dir, &mut out);
                    }
                }
            }
        }
        out.push(root.join("Default/Network/Cookies"));
        out.push(root.join("Default/Cookies"));
        out.push(root.join("Network/Cookies"));
        out.push(root.join("Cookies"));
    }
    let mut seen = HashSet::new();
    out.into_iter()
        .filter(|p| seen.insert(p.clone()))
        .filter(|p| std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false))
        .collect()
}

const DOUBAO_COOKIES_WHERE: &str =
    "(host_key IN ('.doubao.com', 'www.doubao.com', 'doubao.com', 'samantha.doubao.com', 'passport.doubao.com') OR host_key LIKE '%.doubao.com') AND (expires_utc = 0 OR expires_utc > ?1)";

/// 快速评估单个 Cookies 库是否含有效未过期豆包登录会话，按「有未过期认证 Cookie 优先 → 最近活跃时间最新 → 条目最多」择优。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn score_cookies_file(path: &Path) -> (u8, i64, usize) {
    let Ok(copy) = super::common::TempSqliteCopy::copy_from(path, "aetherhub-doubao") else {
        return (0, 0, 0);
    };
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        &copy.db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return (0, 0, 0);
    };
    let now_chrome = now_chromium_utc_micros();
    let auth_sql = format!(
        "SELECT EXISTS(SELECT 1 FROM cookies WHERE {DOUBAO_COOKIES_WHERE} AND name IN ('sessionid', 'sessionid_ss', 'sid_tt', 'sid_guard'))"
    );
    let has_session: i64 = conn
        .query_row(&auth_sql, [now_chrome], |r| r.get(0))
        .unwrap_or(0);
    let stats_sql = format!(
        "SELECT COUNT(*), COALESCE(MAX(last_access_utc), 0) FROM cookies WHERE {DOUBAO_COOKIES_WHERE}"
    );
    let (count, latest_access): (i64, i64) = conn
        .query_row(&stats_sql, [now_chrome], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap_or((0, 0));
    (
        if has_session > 0 { 1 } else { 0 },
        latest_access,
        count.max(0) as usize,
    )
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn find_local_cookies_path() -> Option<PathBuf> {
    doubao_cookies_candidates()
        .into_iter()
        .max_by_key(|p| score_cookies_file(p))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn extract_plist_short_version(plist_text: &str) -> Option<String> {
    let key_marker = "<key>CFBundleShortVersionString</key>";
    let idx = plist_text.find(key_marker)?;
    let rest = &plist_text[idx + key_marker.len()..];
    let open = rest.find("<string>")?;
    let after_open = &rest[open + "<string>".len()..];
    let close = after_open.find("</string>")?;
    let ver = after_open[..close].trim();
    (!ver.is_empty()).then(|| ver.to_string())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn detect_local_app_version() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        for plist_path in [
            "/Applications/Doubao.app/Contents/Info.plist",
            "/Applications/DoubaoWork.app/Contents/Info.plist",
        ] {
            if let Ok(text) = std::fs::read_to_string(Path::new(plist_path)) {
                if let Some(ver) = extract_plist_short_version(&text) {
                    return Some(ver);
                }
            }
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
mod cc {
    use std::ffi::c_void;

    pub const K_CC_DECRYPT: u32 = 1;
    #[cfg(test)]
    pub const K_CC_ENCRYPT: u32 = 0;
    pub const K_CC_ALGORITHM_AES128: u32 = 0;
    pub const K_CC_OPTION_PKCS7_PADDING: u32 = 1;
    pub const K_CC_SUCCESS: i32 = 0;

    #[link(name = "System")]
    extern "C" {
        pub fn CCCrypt(
            op: u32,
            alg: u32,
            options: u32,
            key: *const c_void,
            key_length: usize,
            iv: *const c_void,
            data_in: *const c_void,
            data_in_length: usize,
            data_out: *mut c_void,
            data_out_available: usize,
            data_out_moved: *mut usize,
        ) -> i32;
    }
}

#[cfg(target_os = "macos")]
fn derive_chromium_macos_key(master_password: &str) -> [u8; 16] {
    use std::num::NonZeroU32;
    let mut key = [0u8; 16];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA1,
        NonZeroU32::new(1003).expect("non-zero iterations"),
        b"saltysalt",
        master_password.as_bytes(),
        &mut key,
    );
    key
}

#[cfg(target_os = "macos")]
fn decrypt_chromium_v10_cookie(
    encrypted: &[u8],
    key: &[u8; 16],
    host_key: &str,
    meta_version: i64,
) -> Option<String> {
    if encrypted.len() < 3 {
        return None;
    }
    let payload = if encrypted.starts_with(b"v10") || encrypted.starts_with(b"v11") {
        &encrypted[3..]
    } else {
        encrypted
    };
    if payload.is_empty() || payload.len() % 16 != 0 {
        return None;
    }
    let iv = [0x20u8; 16];
    let mut out = vec![0u8; payload.len() + 16];
    let mut moved: usize = 0;
    // SAFETY: CommonCrypto CCCrypt is a standard macOS libSystem C function; all buffer pointers
    // and lengths are valid for the duration of the call.
    let status = unsafe {
        cc::CCCrypt(
            cc::K_CC_DECRYPT,
            cc::K_CC_ALGORITHM_AES128,
            cc::K_CC_OPTION_PKCS7_PADDING,
            key.as_ptr().cast(),
            key.len(),
            iv.as_ptr().cast(),
            payload.as_ptr().cast(),
            payload.len(),
            out.as_mut_ptr().cast(),
            out.len(),
            &mut moved,
        )
    };
    if status != cc::K_CC_SUCCESS || moved > out.len() {
        return None;
    }
    out.truncate(moved);
    let plain_slice = if meta_version >= 24 && out.len() >= 32 {
        use sha2::{Digest, Sha256};
        let trimmed_host = host_key.trim_start_matches('.');
        let dotted_host = format!(".{trimmed_host}");
        let candidates = [host_key, trimmed_host, dotted_host.as_str()];
        if candidates
            .iter()
            .any(|cand| out[..32] == Sha256::digest(cand.as_bytes())[..])
        {
            &out[32..]
        } else {
            &out[..]
        }
    } else {
        &out[..]
    };
    let text = String::from_utf8(plain_slice.to_vec()).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

#[cfg(target_os = "macos")]
fn read_doubao_keychain_password() -> Result<String> {
    let attempts: &[(&str, Option<&str>)] = &[
        ("Doubao Safe Storage", Some("Doubao")),
        ("Doubao Safe Storage", None),
        ("DoubaoWork Safe Storage", Some("DoubaoWork")),
        ("DoubaoWork Safe Storage", None),
        ("Doubao Browser Safe Storage", Some("Doubao Browser")),
        ("Doubao Browser Safe Storage", None),
    ];
    let mut last_err = String::new();
    for &(service, account) in attempts {
        let mut cmd = std::process::Command::new("security");
        cmd.arg("find-generic-password").arg("-s").arg(service);
        if let Some(acct) = account {
            cmd.arg("-a").arg(acct);
        }
        cmd.arg("-w");
        if let Ok(output) = cmd.output() {
            if output.status.success() {
                let pass = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !pass.is_empty() {
                    return Ok(pass);
                }
            } else {
                last_err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            }
        }
    }
    Err(AppError::invalid(format!(
        "无法从 macOS 钥匙串读取豆包桌面端加密密钥（Doubao Safe Storage）：{last_err}"
    ))
    .with_hint(
        "请先在本机打开豆包桌面客户端并完成登录，在系统弹窗询问钥匙串授权时点「始终允许」。",
    ))
}

/// 探测本机是否已安装并登录豆包桌面客户端（仅只读探测，绝不读取/返回明文凭据）。
pub fn probe_local_doubao() -> DoubaoLocalProbe {
    #[cfg(not(target_os = "macos"))]
    {
        return DoubaoLocalProbe {
            present: false,
            app_version: None,
            cookies_path: None,
            cookie_count: 0,
            message: "当前系统暂不支持直接解密豆包桌面端加密 Cookies，请改用内置「官方隔离窗口登录」（支持扫码/短信验证码）一键接入。".to_string(),
        };
    }

    #[cfg(target_os = "macos")]
    {
        let app_version = detect_local_app_version();
        let Some(cookies_path) = find_local_cookies_path() else {
            return DoubaoLocalProbe {
                present: false,
                app_version,
                cookies_path: None,
                cookie_count: 0,
                message: "未检测到本机豆包桌面客户端数据目录（请先安装并登录豆包桌面端）"
                    .to_string(),
            };
        };
        let path_str = cookies_path.display().to_string();
        let copy = match super::common::TempSqliteCopy::copy_from(&cookies_path, "aetherhub-doubao")
        {
            Ok(c) => c,
            Err(e) => {
                return DoubaoLocalProbe {
                    present: true,
                    app_version,
                    cookies_path: Some(path_str),
                    cookie_count: 0,
                    message: format!("检测到豆包客户端但无法读取 Cookies 文件：{e}"),
                };
            }
        };
        let now_chrome = now_chromium_utc_micros();
        let count_sql = format!("SELECT COUNT(*) FROM cookies WHERE {DOUBAO_COOKIES_WHERE}");
        let count: usize = rusqlite::Connection::open_with_flags(
            &copy.db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()
        .and_then(|conn| {
            conn.query_row(&count_sql, [now_chrome], |r| r.get::<_, i64>(0))
                .ok()
        })
        .map(|n| n.max(0) as usize)
        .unwrap_or(0);

        let ver_hint = app_version
            .as_deref()
            .map(|v| format!(" v{v}"))
            .unwrap_or_default();
        let message = if count > 0 {
            format!("已检测到本机豆包桌面端{ver_hint}（发现 {count} 条会话记录），可一键同步接入")
        } else {
            format!("已检测到豆包桌面端{ver_hint}，但尚未发现有效登录态，请先在豆包桌面端登录账号")
        };
        DoubaoLocalProbe {
            present: true,
            app_version,
            cookies_path: Some(path_str),
            cookie_count: count,
            message,
        }
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn extract_cookies_from_sqlite(
    db_path: &Path,
    #[cfg(target_os = "macos")] derived_key: Option<&[u8; 16]>,
    #[cfg(not(target_os = "macos"))] _derived_key: Option<&[u8; 16]>,
) -> Result<String> {
    let conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| AppError::invalid(format!("打开豆包桌面端 Cookies 库失败：{e}")))?;

    let meta_version: i64 = conn
        .query_row(
            "SELECT CAST(value AS TEXT) FROM meta WHERE key = 'version'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);

    let now_chrome = now_chromium_utc_micros();
    let query_sql = format!(
        "SELECT host_key, name, value, encrypted_value \
         FROM cookies \
         WHERE {DOUBAO_COOKIES_WHERE} \
         ORDER BY last_access_utc DESC, expires_utc DESC"
    );
    let mut stmt = conn
        .prepare(&query_sql)
        .map_err(|e| AppError::invalid(format!("读取豆包桌面端 Cookies 表失败：{e}")))?;

    let rows = stmt
        .query_map([now_chrome], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })
        .map_err(|e| AppError::invalid(format!("查询豆包桌面端 Cookies 失败：{e}")))?;

    let mut seen = HashSet::new();
    let mut pairs = Vec::new();
    let mut has_auth_session = false;

    for row in rows.flatten() {
        let (host_key, name, plain_val, enc_val) = row;
        let name = name.trim().to_string();
        if name.is_empty() || seen.contains(&name) {
            continue;
        }
        let val = if !plain_val.trim().is_empty() {
            Some(plain_val.trim().to_string())
        } else if !enc_val.is_empty() {
            #[cfg(target_os = "macos")]
            {
                derived_key
                    .and_then(|k| decrypt_chromium_v10_cookie(&enc_val, k, &host_key, meta_version))
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (host_key, meta_version);
                None
            }
        } else {
            None
        };
        if let Some(v) = val {
            // 仅保留可见 ASCII 字节（0x20..=0x7e），避免单条损坏密文引入非法字符导致整条 Cookie 请求头被 reqwest 拒绝。
            if !v.is_empty() && v.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
                // 仅在解密/提取产生有效非空值后再标记已收录，避免某条坏密文把后续新鲜记录挡掉。
                seen.insert(name.clone());
                if matches!(
                    name.as_str(),
                    "sessionid" | "sessionid_ss" | "sid_guard" | "sid_tt"
                ) {
                    has_auth_session = true;
                }
                pairs.push(format!("{name}={v}"));
            }
        }
    }

    if pairs.is_empty() || !has_auth_session {
        #[cfg(target_os = "macos")]
        let hint = "请确认已在豆包桌面客户端登录账号，并允许读取「Doubao Safe Storage」钥匙串项。";
        #[cfg(not(target_os = "macos"))]
        let hint = "当前系统暂不支持直接解密豆包桌面端加密 Cookies，请改用内置「官方隔离窗口登录」（支持扫码/短信验证码）一键接入。";
        return Err(AppError::invalid(
            "未从本机豆包桌面端提取到有效登录态（缺少 sessionid / sid_guard）。",
        )
        .with_hint(hint));
    }

    Ok(pairs.join("; "))
}

fn harvest_local_doubao_cookie_header() -> Result<String> {
    #[cfg(not(target_os = "macos"))]
    {
        return Err(
            AppError::invalid("当前系统暂不支持直接解密读取本机豆包桌面端 Cookies。").with_hint(
                "请使用内置「官方隔离窗口登录」（支持扫码/短信验证码）一键接入豆包账号。",
            ),
        );
    }

    #[cfg(target_os = "macos")]
    {
        let cookies_path = find_local_cookies_path().ok_or_else(|| {
            AppError::invalid("未找到本机豆包桌面客户端的 Cookies 库。")
                .with_hint("请先安装并登录豆包桌面端（Doubao.app），然后重试一键同步。")
        })?;
        let copy = super::common::TempSqliteCopy::copy_from(&cookies_path, "aetherhub-doubao")
            .map_err(|e| AppError::invalid(format!("复制豆包桌面端 Cookies 失败：{e}")))?;

        let master = read_doubao_keychain_password()?;
        let derived_key = Some(derive_chromium_macos_key(&master));

        extract_cookies_from_sqlite(&copy.db_path, derived_key.as_ref())
    }
}

fn next_unused_name_or_exact(existing_names: &[String], base: &str) -> String {
    let trimmed = base.trim();
    let used: HashSet<String> = existing_names
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    if !trimmed.is_empty() && !used.contains(&trimmed.to_ascii_lowercase()) {
        return trimmed.to_string();
    }
    for n in 2usize..=10_000 {
        let candidate = format!("{trimmed}-{n}");
        if !used.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    format!("{trimmed}-{}", &Uuid::new_v4().simple().to_string()[..6])
}

fn uid_tail6(uid: &str) -> String {
    let trimmed = uid.trim();
    if trimmed.len() > 6 {
        trimmed[trimmed.len() - 6..].to_string()
    } else {
        trimmed.to_string()
    }
}

fn upsert_local_doubao_with_cookie(
    db: &Db,
    secrets: &dyn SecretStore,
    cookie_header: String,
) -> Result<KeyProvider> {
    let all_providers = key_providers::list(db).unwrap_or_default();
    let all_names: Vec<String> = all_providers.iter().map(|p| p.name.clone()).collect();
    let incoming_id = extract_account_identity(&cookie_header);

    // 优先按账号身份（multi_sids / uid_tt / passport_user_id / sid hash）精准匹配已有豆包账号
    let mut matched: Option<KeyProvider> = None;
    if let Some(ref target_id) = incoming_id {
        for p in &all_providers {
            if p.api_format != ApiFormat::Doubao {
                continue;
            }
            if let Ok(secret) = key_providers::load_key(secrets, &p.id) {
                if extract_account_identity(secret.expose()).as_deref() == Some(target_id.as_str())
                {
                    matched = Some(p.clone());
                    break;
                }
            }
        }
    } else {
        // 极端情况下 Cookie 无任何可识别身份时，仅当「豆包桌面端」存在且自身也无身份时才复用
        for p in &all_providers {
            if p.api_format == ApiFormat::Doubao
                && p.name.eq_ignore_ascii_case(LOCAL_DESKTOP_PROVIDER_NAME)
            {
                let stored_id = key_providers::load_key(secrets, &p.id)
                    .ok()
                    .and_then(|s| extract_account_identity(s.expose()));
                if stored_id.is_none() {
                    matched = Some(p.clone());
                    break;
                }
            }
        }
    }

    let (id, name, mut models, enabled) = if let Some(existing) = matched {
        (
            Some(existing.id),
            existing.name,
            existing.models,
            existing.enabled,
        )
    } else {
        // 未命中同账号：若「豆包桌面端」已被其他账号占用，绝不覆写，自动生成独立新行名
        let desired_name = if !all_names
            .iter()
            .any(|n| n.trim().eq_ignore_ascii_case(LOCAL_DESKTOP_PROVIDER_NAME))
        {
            LOCAL_DESKTOP_PROVIDER_NAME.to_string()
        } else if let Some(uid) = extract_uid_from_cookie(&cookie_header) {
            let candidate = format!("{LOCAL_DESKTOP_PROVIDER_NAME}-u{}", uid_tail6(&uid));
            next_unused_name_or_exact(&all_names, &candidate)
        } else {
            next_unused_name_or_exact(&all_names, LOCAL_DESKTOP_PROVIDER_NAME)
        };
        (None, desired_name, Vec::new(), true)
    };

    for m in SEED_MODELS {
        if !models.iter().any(|x| x.eq_ignore_ascii_case(m)) {
            models.push((*m).to_string());
        }
    }

    let input = KeyProviderInput {
        id,
        name,
        website: Some(DEFAULT_ORIGIN.to_string()),
        base_url: DEFAULT_ORIGIN.to_string(),
        api_format: ApiFormat::Doubao,
        auth_field: AuthField::AuthToken,
        api_key: Some(cookie_header),
        models,
        enabled: Some(enabled),
    };
    key_providers::save(db, secrets, input)
}

/// 从本机豆包桌面客户端一键收割登录态凭据，按账号身份（UID）安全写入/更新豆包号池：
/// 同账号原地更新，切换为其他账号时自动新建独立行，绝不覆写已有账号。
pub fn import_local_doubao(db: &Db, secrets: &dyn SecretStore) -> Result<KeyProvider> {
    let cookie_header = harvest_local_doubao_cookie_header()?;
    upsert_local_doubao_with_cookie(db, secrets, cookie_header)
}

/// 仅当后台自动重同步开启且当前号池账号身份与本机 `Doubao.app` 登录账号身份精确一致时才允许覆盖写回，
/// 杜绝本机切换账号后静默把账号 1 覆写成账号 2 的 Cookie。
pub(crate) fn should_resync_local_doubao(
    auto_resync_local: bool,
    stored_identity: Option<&str>,
    local_identity: Option<&str>,
) -> bool {
    if !auto_resync_local {
        return false;
    }
    match (
        stored_identity.map(str::trim).filter(|s| !s.is_empty()),
        local_identity.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(stored), Some(local)) => stored == local,
        _ => false,
    }
}

fn resolve_doubao_origin(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return DEFAULT_ORIGIN.to_string();
    }
    if let Ok(parsed) = reqwest::Url::parse(trimmed) {
        let origin = parsed.origin().ascii_serialization();
        if origin != "null" && !origin.is_empty() {
            return origin;
        }
    }
    trimmed.to_string()
}

/// 豆包登录态双段探活结果：
/// - `Verified`：上游明确确认已登录（`/passport/account/info/v2/` 成功，或回退 `/samantha/user/preference/get` 返回 `code == 0`）；
/// - `Unauthenticated`：上游明确判定未登录或会话过期（HTTP 401/403、Passport `error_code == 13`、或 `preference/get` 返回 `code == 710012001` / 未登录文案）；
/// - `Unverified`：非鉴权类瞬态故障（5xx、网络抖动或上游接口限权/格式变更），不得误判为已过期。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoubaoAccountProbe {
    Verified {
        user_id: Option<String>,
        screen_name: Option<String>,
    },
    Unauthenticated(String),
    Unverified {
        user_id: Option<String>,
        note: String,
    },
}

fn extract_json_user_id(data: &Value) -> Option<String> {
    for key in ["user_id_str", "user_id"] {
        if let Some(v) = data.get(key) {
            if let Some(s) = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "0")
            {
                return Some(s.to_string());
            }
            if let Some(n) = v.as_i64().filter(|&n| n > 0) {
                return Some(n.to_string());
            }
            if let Some(n) = v.as_u64().filter(|&n| n > 0) {
                return Some(n.to_string());
            }
        }
    }
    None
}

async fn probe_doubao_account_info_with_cookies(
    client: &reqwest::Client,
    origin: &str,
    raw_cookie: &str,
    scope: Option<&str>,
) -> (DoubaoAccountProbe, Vec<String>) {
    let base_origin = resolve_doubao_origin(origin);
    let cookie_val = normalize_cookie_header(raw_cookie);
    let csrf = extract_cookie_value(&cookie_val, "passport_csrf_token")
        .or_else(|| extract_cookie_value(&cookie_val, "passport_csrf_token_default"));
    let mut set_cookies = Vec::new();
    let mut step_a_uid: Option<String> = None;
    let step_a_note: Option<String>;

    // Step A: GET {origin}/passport/account/info/v2/?aid=497858&device_platform=web
    let info_url = format!(
        "{base_origin}/passport/account/info/v2/?aid={DOUBAO_PASSPORT_AID}&device_platform=web"
    );
    let mut info_req = client
        .get(&info_url)
        .timeout(Duration::from_secs(15))
        .header("Cookie", &cookie_val)
        .header("Origin", &base_origin)
        .header("Referer", format!("{base_origin}/chat/"))
        .header("Accept", "application/json, text/plain, */*")
        .header("User-Agent", DEFAULT_UA)
        .header("Accept-Language", "zh-CN,zh;q=0.9");
    if let Some(ref tok) = csrf {
        info_req = info_req.header("x-tt-passport-csrf-token", tok.as_str());
    }

    match info_req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            capture_set_cookies(resp.headers(), &mut set_cookies);
            let body_text = resp.text().await.unwrap_or_default();
            if status == 401 || status == 403 {
                return (
                    DoubaoAccountProbe::Unauthenticated(format!(
                        "Passport 账号信息接口返回 HTTP {status}"
                    )),
                    set_cookies,
                );
            }
            if (200..300).contains(&status) {
                if let Ok(v) = serde_json::from_str::<Value>(body_text.trim()) {
                    let data = v.get("data");
                    let err_code = data
                        .and_then(|d| d.get("error_code"))
                        .and_then(json_i64)
                        .or_else(|| v.get("error_code").and_then(json_i64));
                    let msg_str = v
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let desc = data
                        .and_then(|d| {
                            d.get("description")
                                .or_else(|| d.get("message"))
                                .and_then(Value::as_str)
                        })
                        .or_else(|| v.get("description").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("");

                    if err_code == Some(13)
                        || desc.contains("未登录")
                        || desc.contains("登录已过期")
                    {
                        let reason = if desc.is_empty() {
                            "Passport 返回未登录（error_code=13）".to_string()
                        } else {
                            format!(
                                "Passport 返回未登录（error_code={}：{desc}）",
                                err_code.unwrap_or(13)
                            )
                        };
                        return (DoubaoAccountProbe::Unauthenticated(reason), set_cookies);
                    }

                    let uid = data
                        .and_then(extract_json_user_id)
                        .or_else(|| extract_uid_from_cookie(&cookie_val));
                    let screen_name = data.and_then(|d| {
                        ["screen_name", "name", "mobile"]
                            .iter()
                            .find_map(|k| d.get(*k).and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    });
                    let has_identity =
                        data.and_then(extract_json_user_id).is_some() || screen_name.is_some();
                    let ok_flag = msg_str.eq_ignore_ascii_case("success") || err_code == Some(0);

                    if ok_flag
                        && err_code.unwrap_or(0) == 0
                        && (has_identity || msg_str.eq_ignore_ascii_case("success"))
                        && (screen_name.is_some() || data.and_then(extract_json_user_id).is_some())
                    {
                        return (
                            DoubaoAccountProbe::Verified {
                                user_id: uid,
                                screen_name,
                            },
                            set_cookies,
                        );
                    }

                    step_a_uid = uid;
                    step_a_note = Some(format!(
                        "Passport v2 未确认身份（error_code={:?}，desc={desc}）",
                        err_code
                    ));
                } else {
                    step_a_note = Some("Passport v2 响应非有效 JSON".into());
                }
            } else {
                step_a_note = Some(format!("Passport v2 返回 HTTP {status}"));
            }
        }
        Err(err) => {
            step_a_note = Some(format!("Passport v2 网络请求失败：{err}"));
        }
    }

    // Step B: 实测存活探针 POST {origin}/samantha/user/preference/get?{build_browser_query(...)}
    let pref_query = build_browser_query(scope, &cookie_val);
    let pref_url = format!("{base_origin}/samantha/user/preference/get?{pref_query}");
    let mut pref_req = client
        .post(&pref_url)
        .timeout(Duration::from_secs(15))
        .header("Content-Type", "application/json")
        .header("Cookie", &cookie_val)
        .header("Origin", &base_origin)
        .header("Referer", format!("{base_origin}/chat/"))
        .header("Accept", "application/json, text/plain, */*")
        .header("Agw-Js-Conv", "str")
        .header("User-Agent", DEFAULT_UA)
        .header("Accept-Language", "zh-CN,zh;q=0.9");
    if let Some(ref tok) = csrf {
        pref_req = pref_req.header("x-tt-passport-csrf-token", tok.as_str());
    }

    let fallback_uid = step_a_uid.or_else(|| extract_uid_from_cookie(&cookie_val));

    match pref_req.json(&json!({})).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            capture_set_cookies(resp.headers(), &mut set_cookies);
            let body_text = resp.text().await.unwrap_or_default();
            if status == 401 || status == 403 {
                return (
                    DoubaoAccountProbe::Unauthenticated(format!(
                        "preference/get 返回 HTTP {status}"
                    )),
                    set_cookies,
                );
            }
            if status == 200 {
                if let Ok(v) = serde_json::from_str::<Value>(body_text.trim()) {
                    let code = v.get("code").and_then(json_i64);
                    let msg = v
                        .get("msg")
                        .or_else(|| v.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if code == Some(710012001)
                        || msg.contains("未登录")
                        || msg.contains("登录已过期")
                    {
                        let reason = if msg.is_empty() {
                            "豆包登录态已过期（code=710012001）".to_string()
                        } else {
                            format!(
                                "豆包登录态已过期（code={}：{msg}）",
                                code.unwrap_or(710012001)
                            )
                        };
                        return (DoubaoAccountProbe::Unauthenticated(reason), set_cookies);
                    }
                    if code == Some(0) {
                        return (
                            DoubaoAccountProbe::Verified {
                                user_id: fallback_uid,
                                screen_name: None,
                            },
                            set_cookies,
                        );
                    }
                    return (
                        DoubaoAccountProbe::Unverified {
                            user_id: fallback_uid,
                            note: format!(
                                "preference/get 返回非确定业务码（code={code:?}，msg={msg}）"
                            ),
                        },
                        set_cookies,
                    );
                }
            }
            (
                DoubaoAccountProbe::Unverified {
                    user_id: fallback_uid,
                    note: format!(
                        "preference/get 返回 HTTP {status}（{}）",
                        step_a_note.unwrap_or_default()
                    ),
                },
                set_cookies,
            )
        }
        Err(err) => (
            DoubaoAccountProbe::Unverified {
                user_id: fallback_uid,
                note: format!("preference/get 请求网络异常：{err}"),
            },
            set_cookies,
        ),
    }
}

/// 豆包双段只读探活入口：先探测 `/passport/account/info/v2/`，遇到无权限（`error_code=16`）或瞬态异常时
/// 自动回退至实测存活端点 `POST /samantha/user/preference/get`。支持自定义 `origin` 以便本地 mock 测验。
pub async fn probe_doubao_account_info(
    client: &reqwest::Client,
    origin: &str,
    raw_cookie: &str,
) -> DoubaoAccountProbe {
    probe_doubao_account_info_with_cookies(client, origin, raw_cookie, None)
        .await
        .0
}

/// 带账号 `scope` 的豆包双段只读探活入口，复用账号固定设备指纹。
pub async fn probe_doubao_account_info_for_scope(
    client: &reqwest::Client,
    origin: &str,
    raw_cookie: &str,
    scope: Option<&str>,
) -> DoubaoAccountProbe {
    probe_doubao_account_info_with_cookies(client, origin, raw_cookie, scope)
        .await
        .0
}

fn absorb_set_cookie_vec(
    secrets: &dyn SecretStore,
    provider_id: &str,
    existing_cookie: &str,
    set_cookies: &[String],
) -> bool {
    if set_cookies.is_empty() {
        return false;
    }
    let mut hdrs = reqwest::header::HeaderMap::new();
    for sc in set_cookies {
        if let Ok(hv) = reqwest::header::HeaderValue::from_str(sc) {
            hdrs.append(reqwest::header::SET_COOKIE, hv);
        }
    }
    super::absorb_and_persist_set_cookies(secrets, provider_id, existing_cookie, &hdrs)
}

/// 豆包轻量只读保活（`probe_doubao_account_info`：`/passport/account/info/v2/` → `/samantha/user/preference/get`）：
/// - 严格通过 `http_client_for_account("doubao:{id}")` 走账号隔离代理；
/// - `Verified`：确认存活并吸收响应中的 `Set-Cookie` 原子写回 SQLite；
/// - `Unauthenticated`：明确未登录/过期，仅在同账号身份精确一致且允许自动重同步时从本机 `Doubao.app` 热同步；
/// - `Unverified`：非鉴权类瞬态故障，仅记录警告日志，绝不误判为过期。
pub async fn keepalive_doubao(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    auto_resync_local: bool,
) -> super::PoolKeepaliveOutcome {
    let Ok(secret) = key_providers::load_key(secrets, &provider.id) else {
        return super::PoolKeepaliveOutcome::Skipped("读取豆包 Cookie 凭证失败".into());
    };
    let current_cookie = secret.expose().trim().to_string();
    if current_cookie.is_empty() {
        return super::PoolKeepaliveOutcome::Skipped("豆包 Cookie 凭证为空".into());
    }

    let origin = resolve_doubao_origin(&provider.base_url);
    let scope = format!("doubao:{}", provider.id);
    let client = crate::outbound::http_client_for_account(&scope);
    let (probe, set_cookies) =
        probe_doubao_account_info_with_cookies(&client, &origin, &current_cookie, Some(&scope))
            .await;

    match probe {
        DoubaoAccountProbe::Verified { .. } => {
            let cookie_updated =
                absorb_set_cookie_vec(secrets, &provider.id, &current_cookie, &set_cookies);
            if cookie_updated {
                super::PoolKeepaliveOutcome::Refreshed
            } else {
                super::PoolKeepaliveOutcome::HeartbeatOk
            }
        }
        DoubaoAccountProbe::Unauthenticated(reason) => {
            let stored_identity = extract_account_identity(&current_cookie);
            if auto_resync_local && stored_identity.is_some() && find_local_cookies_path().is_some()
            {
                if let Ok(fresh_cookie) = harvest_local_doubao_cookie_header() {
                    let local_identity = extract_account_identity(&fresh_cookie);
                    if should_resync_local_doubao(
                        auto_resync_local,
                        stored_identity.as_deref(),
                        local_identity.as_deref(),
                    ) && fresh_cookie != current_cookie
                        && super::persist_provider_secret(secrets, &provider.id, &fresh_cookie)
                            .is_ok()
                    {
                        return super::PoolKeepaliveOutcome::ResyncedLocal;
                    }
                }
            }
            super::PoolKeepaliveOutcome::Skipped(format!(
                "豆包「{}」登录态已失效（{reason}）",
                provider.name
            ))
        }
        DoubaoAccountProbe::Unverified { note, .. } => {
            tracing::warn!(
                provider = %provider.name,
                provider_id = %provider.id,
                note = %note,
                "豆包保活探活遇到非鉴权瞬态异常，本次跳过而不伪报健康"
            );
            super::PoolKeepaliveOutcome::Skipped(format!(
                "豆包「{}」探活未确认（{note}）",
                provider.name
            ))
        }
    }
}

// ---------- 内置扫码登录 & 手机短信验证码登录（免打开豆包客户端，支持直加多号） ----------

const DOUBAO_PASSPORT_AID: &str = "497858";
const DOUBAO_QR_TTL: Duration = Duration::from_secs(10 * 60);
const DOUBAO_SMS_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoQrStart {
    pub session_id: String,
    pub qr_image_data_url: String,
    pub qr_url: String,
    pub expire_time: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoQrPoll {
    /// `new` | `scanned` | `confirmed` | `expired` | `error`
    pub status: String,
    pub message: String,
    pub provider: Option<KeyProvider>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoSmsSendResult {
    pub session_id: String,
    pub message: String,
    pub captcha_required: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoSmsLoginResult {
    pub provider: KeyProvider,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoLoginSavedAccount {
    pub provider_id: String,
    pub name: String,
    pub display_name: Option<String>,
    pub verified: bool,
}

struct QrSession {
    token: String,
    jar: Arc<reqwest::cookie::Jar>,
    client: reqwest::Client,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    created_at: Instant,
}

struct SmsSession {
    formatted_phone: String,
    jar: Arc<reqwest::cookie::Jar>,
    client: reqwest::Client,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    created_at: Instant,
}

fn qr_sessions() -> &'static Mutex<HashMap<String, QrSession>> {
    static HUB: OnceLock<Mutex<HashMap<String, QrSession>>> = OnceLock::new();
    HUB.get_or_init(|| Mutex::new(HashMap::new()))
}

fn sms_sessions() -> &'static Mutex<HashMap<String, SmsSession>> {
    static HUB: OnceLock<Mutex<HashMap<String, SmsSession>>> = OnceLock::new();
    HUB.get_or_init(|| Mutex::new(HashMap::new()))
}

fn json_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn capture_set_cookies(headers: &reqwest::header::HeaderMap, out: &mut Vec<String>) {
    for hv in headers.get_all(reqwest::header::SET_COOKIE) {
        if let Ok(raw) = hv.to_str() {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
    }
    if let Some(ms_tok) = headers
        .get("x-ms-token")
        .and_then(|hv| hv.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('\r') && !s.contains('\n'))
    {
        out.push(format!("msToken={ms_tok}"));
    }
}

/// 从 `reqwest::cookie::Jar` 中提取字节 Passport 所需的 `passport_csrf_token`
/// （优先 `passport_csrf_token`，其次回退 `passport_csrf_token_default`）。
fn extract_csrf_from_jar(jar: &reqwest::cookie::Jar) -> Option<String> {
    const URLS: &[&str] = &[
        "https://www.doubao.com/",
        "https://passport.doubao.com/",
        "https://doubao.com/",
    ];
    let mut default_fallback = None;
    for raw_url in URLS {
        let Ok(url) = reqwest::Url::parse(raw_url) else {
            continue;
        };
        let Some(hv) = jar.cookies(&url) else {
            continue;
        };
        let Ok(cookie_str) = hv.to_str() else {
            continue;
        };
        if let Some(tok) = extract_cookie_value(cookie_str, "passport_csrf_token") {
            return Some(tok);
        }
        if default_fallback.is_none() {
            default_fallback = extract_cookie_value(cookie_str, "passport_csrf_token_default");
        }
    }
    default_fallback
}

/// 跨豆包全域名汇总 `jar` 内的有效 Cookie，并与 Passport 响应头直接捕获的原始 `Set-Cookie`
/// 增量合并去重，确保 `sessionid` / `sessionid_ss` / `sid_guard` / `sid_tt` / `ttwid` /
/// `passport_csrf_token` / `odin_tt` 绝不漏收。
fn harvest_doubao_cookies(jar: &reqwest::cookie::Jar, extra_set_cookies: &[String]) -> String {
    const URLS: &[&str] = &[
        "https://doubao.com/",
        "https://passport.doubao.com/",
        "https://www.doubao.com/",
        "https://www.doubao.com/chat/completion",
    ];
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut index_by_name: HashMap<String, usize> = HashMap::new();

    for raw_url in URLS {
        let Ok(url) = reqwest::Url::parse(raw_url) else {
            continue;
        };
        let Some(hv) = jar.cookies(&url) else {
            continue;
        };
        let Ok(cookie_str) = hv.to_str() else {
            continue;
        };
        for part in cookie_str.split(';') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            let name = k.trim();
            let val = v.trim();
            if name.is_empty()
                || val.is_empty()
                || name.contains('\r')
                || name.contains('\n')
                || val.contains('\r')
                || val.contains('\n')
            {
                continue;
            }
            if let Some(&idx) = index_by_name.get(name) {
                pairs[idx].1 = val.to_string();
            } else {
                let idx = pairs.len();
                pairs.push((name.to_string(), val.to_string()));
                index_by_name.insert(name.to_string(), idx);
            }
        }
    }

    let base = pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");

    super::merge_cookie_header(&base, extra_set_cookies).unwrap_or(base)
}

fn has_doubao_auth_session(cookie_header: &str) -> bool {
    ["sessionid", "sessionid_ss", "sid_guard", "sid_tt"]
        .iter()
        .any(|name| extract_cookie_value(cookie_header, name).is_some())
}

fn next_unused_doubao_name(existing_names: &[String], prefix: &str) -> String {
    let used: HashSet<String> = existing_names
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    for n in 1usize..=10_000 {
        let candidate = format!("{prefix}-{n}");
        if !used.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
    }
    format!("{prefix}-{}", &Uuid::new_v4().simple().to_string()[..6])
}

/// 字节跳动 Passport 表单字段的 XOR-5 十六进制编码（`mix_mode=1`）。
fn xor5_hex(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.as_bytes() {
        let _ = write!(&mut out, "{:02x}", b ^ 5);
    }
    out
}

/// 规整手机号为字节 Passport 要求的 `"+<区号> <手机号>"` 格式（默认中国大陆 `+86`）。
fn normalize_doubao_phone(phone: &str, country_code: Option<&str>) -> Result<String> {
    let trimmed = phone.trim();
    if trimmed.is_empty() {
        return Err(AppError::invalid("手机号不能为空"));
    }

    let clean_cc = |raw: &str| -> Result<String> {
        let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
        if digits.is_empty() || digits.len() > 4 {
            return Err(AppError::invalid(format!("国家/地区区号格式无效：{raw}")));
        }
        Ok(format!("+{digits}"))
    };

    let explicit_cc = country_code
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(clean_cc)
        .transpose()?;

    let (cc, subscriber) = if let Some(after_plus) = trimmed.strip_prefix('+') {
        if let Some((head, tail)) = after_plus.split_once(char::is_whitespace) {
            let parsed_cc = clean_cc(head)?;
            let digits: String = tail.chars().filter(char::is_ascii_digit).collect();
            (explicit_cc.unwrap_or(parsed_cc), digits)
        } else {
            let all_digits: String = after_plus.chars().filter(char::is_ascii_digit).collect();
            if let Some(cc) = explicit_cc {
                let cc_digits = cc.trim_start_matches('+');
                let sub = all_digits
                    .strip_prefix(cc_digits)
                    .unwrap_or(&all_digits)
                    .to_string();
                (cc, sub)
            } else if let Some(rest) = all_digits.strip_prefix("86").filter(|r| r.len() >= 10) {
                ("+86".to_string(), rest.to_string())
            } else if let Some(rest) = all_digits
                .strip_prefix("852")
                .or_else(|| all_digits.strip_prefix("853"))
                .or_else(|| all_digits.strip_prefix("886"))
                .filter(|r| r.len() >= 7)
            {
                let prefix_len = all_digits.len() - rest.len();
                (format!("+{}", &all_digits[..prefix_len]), rest.to_string())
            } else if let Some(rest) = all_digits.strip_prefix('1').filter(|r| r.len() == 10) {
                ("+1".to_string(), rest.to_string())
            } else {
                ("+86".to_string(), all_digits)
            }
        }
    } else {
        let cc = explicit_cc.unwrap_or_else(|| "+86".to_string());
        let digits: String = trimmed.chars().filter(char::is_ascii_digit).collect();
        (cc, digits)
    };

    if subscriber.len() < 6 || subscriber.len() > 15 {
        return Err(AppError::invalid("手机号格式无效，请检查后重试"));
    }

    Ok(format!("{cc} {subscriber}"))
}

fn phone_last4(formatted_phone: &str) -> Option<String> {
    let sub = formatted_phone
        .split_once(' ')
        .map_or(formatted_phone, |(_, s)| s);
    let digits: String = sub.chars().filter(char::is_ascii_digit).collect();
    if digits.len() >= 4 {
        Some(digits[digits.len() - 4..].to_string())
    } else {
        None
    }
}

fn build_qr_client(
    jar: Arc<reqwest::cookie::Jar>,
    proxy_url: Option<&str>,
) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .cookie_provider(jar)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .user_agent(DEFAULT_UA);
    let resolved_proxy = proxy_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            crate::outbound::current_proxy()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    if let Some(url) = resolved_proxy {
        let proxy = reqwest::Proxy::all(&url)
            .map_err(|e| AppError::invalid(format!("代理节点地址不合法（{url}）：{e}")))?
            .no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
        builder = builder.no_proxy().proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| AppError::internal(format!("初始化豆包登录客户端失败：{e}")))
}

async fn finalize_doubao_login_cookies(
    client: &reqwest::Client,
    jar: &reqwest::cookie::Jar,
    redirect_url: Option<&str>,
    extra_set_cookies: &mut Vec<String>,
) -> (String, Option<String>, Option<String>) {
    if let Some(redirect) = redirect_url
        .map(str::trim)
        .filter(|s| s.starts_with("http"))
    {
        if let Ok(r) = client
            .get(redirect)
            .header("Referer", format!("{DEFAULT_ORIGIN}/"))
            .send()
            .await
        {
            capture_set_cookies(r.headers(), extra_set_cookies);
        }
    }
    if let Ok(r) = client
        .get(format!("{DEFAULT_ORIGIN}/chat/"))
        .header("Referer", format!("{DEFAULT_ORIGIN}/"))
        .send()
        .await
    {
        capture_set_cookies(r.headers(), extra_set_cookies);
    }
    let preliminary = harvest_doubao_cookies(jar, extra_set_cookies);
    let (probe, probe_cookies) =
        probe_doubao_account_info_with_cookies(client, DEFAULT_ORIGIN, &preliminary, None).await;
    extra_set_cookies.extend(probe_cookies);

    let (screen_name, user_id) = match probe {
        DoubaoAccountProbe::Verified {
            user_id,
            screen_name,
        } => (screen_name, user_id),
        DoubaoAccountProbe::Unverified { user_id, .. } => (None, user_id),
        DoubaoAccountProbe::Unauthenticated(_) => (None, extract_uid_from_cookie(&preliminary)),
    };

    (
        harvest_doubao_cookies(jar, extra_set_cookies),
        screen_name,
        user_id,
    )
}

fn pin_doubao_machine_id_in_db(db: &Db, provider_id: &str, provider_name: &str) {
    let pin_key = provider_name.trim().to_ascii_lowercase();
    let id_key = provider_id.trim().to_ascii_lowercase();
    if pin_key.is_empty() && id_key.is_empty() {
        return;
    }
    let mut policy: crate::priority::RoutingPolicy = aetherhub_store::settings::get_or(
        db,
        crate::service::SETTING_ROUTING_POLICY,
        crate::priority::RoutingPolicy::default(),
    );
    let existing = (!id_key.is_empty())
        .then(|| policy.account_machine_pins.get(&id_key).cloned())
        .flatten()
        .or_else(|| {
            (!pin_key.is_empty())
                .then(|| policy.account_machine_pins.get(&pin_key).cloned())
                .flatten()
        });
    let chosen = existing.unwrap_or_else(crate::outbound::generate_machine_id_hex);
    let mut changed = false;
    if !pin_key.is_empty() && policy.account_machine_pins.get(&pin_key) != Some(&chosen) {
        policy.account_machine_pins.insert(pin_key, chosen.clone());
        changed = true;
    }
    if !id_key.is_empty() && policy.account_machine_pins.get(&id_key) != Some(&chosen) {
        policy.account_machine_pins.insert(id_key, chosen);
        changed = true;
    }
    if changed {
        let cleaned = policy.cleaned();
        let _ =
            aetherhub_store::settings::set(db, crate::service::SETTING_ROUTING_POLICY, &cleaned);
        let mut pin_map: HashMap<String, String> = HashMap::new();
        for (k, v) in &cleaned.account_machine_pins {
            pin_map.insert(k.clone(), v.clone());
        }
        crate::outbound::set_account_machine_pins(pin_map);
    }
}

fn resolve_proxy_node_id_by_url(db: &Db, proxy_url: &str) -> Option<String> {
    let target = proxy_url.trim().trim_end_matches('/');
    if target.is_empty() {
        return None;
    }
    aetherhub_store::proxy_nodes::list_nodes(db)
        .into_iter()
        .find(|n| {
            n.enabled
                && n.url
                    .trim()
                    .trim_end_matches('/')
                    .eq_ignore_ascii_case(target)
        })
        .map(|n| n.id)
}

#[allow(clippy::too_many_arguments)]
fn save_doubao_login_provider(
    db: &Db,
    secrets: &dyn SecretStore,
    account_name: Option<String>,
    default_prefix: &str,
    preferred_default_name: Option<String>,
    cookie_header: String,
    proxy_node_id: Option<&str>,
    proxy_url: Option<&str>,
    auto_pin_machine_id: bool,
) -> Result<(KeyProvider, String)> {
    save_doubao_login_provider_with_uid(
        db,
        secrets,
        account_name,
        default_prefix,
        preferred_default_name,
        cookie_header,
        None,
        proxy_node_id,
        proxy_url,
        auto_pin_machine_id,
    )
}

#[allow(clippy::too_many_arguments)]
fn save_doubao_login_provider_with_uid(
    db: &Db,
    secrets: &dyn SecretStore,
    account_name: Option<String>,
    default_prefix: &str,
    preferred_default_name: Option<String>,
    cookie_header: String,
    probed_uid: Option<&str>,
    proxy_node_id: Option<&str>,
    proxy_url: Option<&str>,
    auto_pin_machine_id: bool,
) -> Result<(KeyProvider, String)> {
    let all_providers = key_providers::list(db).unwrap_or_default();
    let all_names: Vec<String> = all_providers.iter().map(|p| p.name.clone()).collect();
    let incoming_id = extract_account_identity(&cookie_header).or_else(|| {
        probed_uid
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|u| format!("doubao:uid:{u}"))
    });
    let custom_name = account_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // 仅在 ApiFormat::Doubao 内按账号身份精确匹配同账号；绝不因同名而覆写不同豆包账号或其他平台！
    let mut matched_same_account: Option<KeyProvider> = None;
    if let Some(ref target_id) = incoming_id {
        for p in &all_providers {
            if p.api_format != ApiFormat::Doubao {
                continue;
            }
            if let Ok(secret) = key_providers::load_key(secrets, &p.id) {
                if extract_account_identity(secret.expose()).as_deref() == Some(target_id.as_str())
                {
                    matched_same_account = Some(p.clone());
                    break;
                }
            }
        }
    }

    let (existing_id, name, mut models, enabled) = if let Some(existing) = matched_same_account {
        let chosen_name = match custom_name {
            Some(ref custom) if custom.eq_ignore_ascii_case(&existing.name) => {
                existing.name.clone()
            }
            Some(ref custom) => {
                let collides_other = all_providers
                    .iter()
                    .any(|p| p.id != existing.id && p.name.trim().eq_ignore_ascii_case(custom));
                if collides_other {
                    existing.name.clone()
                } else {
                    custom.clone()
                }
            }
            None => existing.name.clone(),
        };
        (
            Some(existing.id),
            chosen_name,
            existing.models,
            existing.enabled,
        )
    } else {
        // 不同账号：即使请求名与现有账号（含其他平台）冲突，也自动消歧为 name-2 / name-3，绝不覆写！
        let chosen_name = match custom_name {
            Some(custom) => next_unused_name_or_exact(&all_names, &custom),
            None => match preferred_default_name
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                Some(pref) => next_unused_name_or_exact(&all_names, &pref),
                None => next_unused_doubao_name(&all_names, default_prefix),
            },
        };
        (None, chosen_name, Vec::new(), true)
    };

    for m in SEED_MODELS {
        if !models.iter().any(|x| x.eq_ignore_ascii_case(m)) {
            models.push((*m).to_string());
        }
    }

    let input = KeyProviderInput {
        id: existing_id,
        name,
        website: Some(DEFAULT_ORIGIN.into()),
        base_url: DEFAULT_ORIGIN.into(),
        api_format: ApiFormat::Doubao,
        auth_field: AuthField::AuthToken,
        api_key: Some(cookie_header),
        models,
        enabled: Some(enabled),
    };
    let saved = key_providers::save(db, secrets, input)?;
    let mut bound_note = String::new();
    let effective_node_id = proxy_node_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| proxy_url.and_then(|u| resolve_proxy_node_id_by_url(db, u)));
    if let Some(node_id) = effective_node_id.as_deref() {
        if let Err(err) =
            aetherhub_store::proxy_nodes::bind_account(db, "doubao", &saved.id, Some(node_id))
        {
            tracing::warn!(%err, account = %saved.id, node = %node_id, "豆包登录自动绑定代理节点失败");
        } else {
            bound_note = "，并已自动绑定所选专属代理线路".to_string();
        }
    }
    if auto_pin_machine_id {
        pin_doubao_machine_id_in_db(db, &saved.id, &saved.name);
    }
    Ok((saved, bound_note))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QrPollState {
    New,
    Scanned,
    Confirmed {
        redirect_url: Option<String>,
    },
    Expired {
        message: String,
    },
    RiskBlocked {
        code: i64,
        message: String,
    },
    Error {
        code: i64,
        message: String,
        fatal: bool,
    },
    Other {
        status: String,
        message: String,
    },
}

fn parse_qr_poll_response(body: &Value) -> QrPollState {
    let Some(data) = body.get("data") else {
        return QrPollState::Error {
            code: -1,
            message: "豆包扫码接口返回格式异常".into(),
            fatal: false,
        };
    };

    let err_code = data
        .get("error_code")
        .and_then(json_i64)
        .or_else(|| body.get("error_code").and_then(json_i64))
        .unwrap_or(0);
    if err_code != 0 {
        if err_code == 2046 {
            return QrPollState::RiskBlocked {
                code: 2046,
                message: "触发字节安全风控（code=2046：为保证账号安全，暂不支持此操作），请改用上方「官方隔离窗口登录」（自带完整浏览器与代理环境，支持扫码/短信/滑块并自动入库）".into(),
            };
        }
        let desc = data
            .get("description")
            .or_else(|| data.get("message"))
            .and_then(Value::as_str)
            .or_else(|| body.get("description").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("上游状态校验异常");
        let desc_lower = desc.to_ascii_lowercase();
        let is_expired = matches!(err_code, 2047 | 2048 | 10018 | 10019)
            || desc.contains("过期")
            || desc.contains("失效")
            || desc_lower.contains("expired")
            || desc_lower.contains("invalid token");
        if is_expired {
            return QrPollState::Expired {
                message: format!("二维码已过期或失效（code={err_code}：{desc}），请重新获取"),
            };
        }
        let fatal = !matches!(err_code, 7 | 429 | 500 | 502 | 503 | 504);
        return QrPollState::Error {
            code: err_code,
            message: format!("豆包扫码状态校验失败（code={err_code}）：{desc}"),
            fatal,
        };
    }

    let status_norm = match data.get("status") {
        Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };

    match status_norm.as_str() {
        "new" | "1" => QrPollState::New,
        "scanned" | "2" => QrPollState::Scanned,
        "expired" | "refused" | "cancelled" | "canceled" | "4" | "5" => QrPollState::Expired {
            message: "二维码已过期或已取消，请重新获取".into(),
        },
        "confirmed" | "3" => {
            let redirect_url = data
                .get("redirect_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| s.starts_with("http"))
                .map(str::to_string);
            QrPollState::Confirmed { redirect_url }
        }
        "" => {
            let desc = data
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("豆包扫码接口未返回有效状态");
            QrPollState::Error {
                code: -1,
                message: desc.to_string(),
                fatal: false,
            }
        }
        other => QrPollState::Other {
            status: other.to_string(),
            message: data
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("等待扫码确认…")
                .to_string(),
        },
    }
}

/// 主动取消并清理一个正在等待中的豆包扫码会话。
pub fn cancel_qr_login(session_id: &str) -> bool {
    qr_sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session_id)
        .is_some()
}

/// 在扫码确认前更新该扫码会话的自定义账号备注名。
pub fn set_qr_session_name(session_id: &str, name: Option<String>) -> bool {
    let mut map = qr_sessions().lock().unwrap_or_else(|e| e.into_inner());
    let Some(session) = map.get_mut(session_id) else {
        return false;
    };
    session.account_name = name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    true
}

/// 发起一次豆包官方 Passport 扫码登录，返回二维码图片 Data URL 与会话 ID。
/// 支持指定专属代理节点；扫码确认后会自动把该账号绑定至该节点，实现扫码即隔离。
pub async fn start_qr_login(
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    proxy_url: Option<String>,
) -> Result<DoubaoQrStart> {
    let jar = Arc::new(reqwest::cookie::Jar::default());
    let client = build_qr_client(jar.clone(), proxy_url.as_deref())?;

    // 预热豆包主站，让 jar 提前种入 `ttwid` / `passport_csrf_token`。
    let _ = client
        .get(format!("{DEFAULT_ORIGIN}/"))
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .send()
        .await;

    let url = format!(
        "{DEFAULT_ORIGIN}/passport/web/get_qrcode/?aid={DOUBAO_PASSPORT_AID}&account_sdk_source=web&service=https%3A%2F%2Fwww.doubao.com&next=https%3A%2F%2Fwww.doubao.com%2Fchat%2F"
    );
    let mut req = client
        .get(&url)
        .header("Origin", DEFAULT_ORIGIN)
        .header("Referer", format!("{DEFAULT_ORIGIN}/"));
    if let Some(csrf) = extract_csrf_from_jar(&jar) {
        req = req.header("x-tt-passport-csrf-token", csrf);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| AppError::network(format!("获取豆包登录二维码失败：{e}")))?;
    let body: Value = resp
        .json()
        .await
        .map_err(|e| AppError::upstream(format!("解析豆包二维码响应失败：{e}")))?;
    let data = body
        .get("data")
        .ok_or_else(|| AppError::upstream("豆包扫码接口未返回 data 字段"))?;
    let err_code = data.get("error_code").and_then(json_i64).unwrap_or(0);
    if err_code != 0 {
        let desc = data
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("上游拒绝生成二维码");
        return Err(AppError::upstream(format!(
            "获取豆包二维码失败（code={err_code}）：{desc}"
        )));
    }
    let token = data
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::upstream("豆包二维码响应缺少 token"))?
        .to_string();
    let qr_b64 = data
        .get("qrcode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::upstream("豆包二维码响应缺少 qrcode 图片数据"))?;
    let qr_image_data_url = if qr_b64.starts_with("data:") {
        qr_b64.to_string()
    } else {
        format!("data:image/png;base64,{qr_b64}")
    };
    let qr_url = data
        .get("qrcode_index_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let expire_time = data.get("expire_time").and_then(json_i64).unwrap_or(0);

    let session_id = Uuid::new_v4().to_string();
    let cleaned_name = account_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let cleaned_node_id = proxy_node_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    {
        let mut map = qr_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        map.retain(|_, s| now.saturating_duration_since(s.created_at) < DOUBAO_QR_TTL);
        map.insert(
            session_id.clone(),
            QrSession {
                token,
                jar,
                client,
                account_name: cleaned_name,
                proxy_node_id: cleaned_node_id,
                created_at: now,
            },
        );
    }

    Ok(DoubaoQrStart {
        session_id,
        qr_image_data_url,
        qr_url,
        expire_time,
    })
}

/// 轮询豆包扫码登录状态；确认登录后自动跟随回调收集完整 Cookie 并保存进豆包号池。
pub async fn poll_qr_login(
    session_id: &str,
    db: &Db,
    secrets: &dyn SecretStore,
) -> Result<DoubaoQrPoll> {
    let (token, jar, client, account_name, proxy_node_id) = {
        let mut map = qr_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = map.get(session_id) else {
            return Ok(DoubaoQrPoll {
                status: "expired".into(),
                message: "扫码会话已过期，请点击刷新二维码".into(),
                provider: None,
            });
        };
        if Instant::now().saturating_duration_since(s.created_at) >= DOUBAO_QR_TTL {
            map.remove(session_id);
            return Ok(DoubaoQrPoll {
                status: "expired".into(),
                message: "扫码会话已过期，请点击刷新二维码".into(),
                provider: None,
            });
        }
        (
            s.token.clone(),
            s.jar.clone(),
            s.client.clone(),
            s.account_name.clone(),
            s.proxy_node_id.clone(),
        )
    };

    let encoded_token = encode_query_component(&token);
    let url = format!(
        "{DEFAULT_ORIGIN}/passport/web/check_qrconnect/?aid={DOUBAO_PASSPORT_AID}&account_sdk_source=web&service=https%3A%2F%2Fwww.doubao.com&next=https%3A%2F%2Fwww.doubao.com%2Fchat%2F&token={encoded_token}"
    );
    let mut req = client
        .get(&url)
        .header("Origin", DEFAULT_ORIGIN)
        .header("Referer", format!("{DEFAULT_ORIGIN}/"))
        .header("Accept", "application/json, text/plain, */*");
    if let Some(csrf) = extract_csrf_from_jar(&jar) {
        req = req.header("x-tt-passport-csrf-token", csrf);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| AppError::network(format!("轮询豆包扫码状态失败：{e}")))?;

    let mut extra_set_cookies = Vec::new();
    capture_set_cookies(resp.headers(), &mut extra_set_cookies);

    let body: Value = resp
        .json()
        .await
        .map_err(|e| AppError::upstream(format!("解析豆包扫码状态失败：{e}")))?;

    match parse_qr_poll_response(&body) {
        QrPollState::New => Ok(DoubaoQrPoll {
            status: "new".into(),
            message: "请使用手机「豆包」或「抖音」App 扫码登录".into(),
            provider: None,
        }),
        QrPollState::Scanned => Ok(DoubaoQrPoll {
            status: "scanned".into(),
            message: "已扫码，请在手机端点击「确认登录」…".into(),
            provider: None,
        }),
        QrPollState::Expired { message } => {
            cancel_qr_login(session_id);
            Ok(DoubaoQrPoll {
                status: "expired".into(),
                message,
                provider: None,
            })
        }
        QrPollState::RiskBlocked { code: _, message } => {
            cancel_qr_login(session_id);
            Ok(DoubaoQrPoll {
                status: "risk_blocked".into(),
                message,
                provider: None,
            })
        }
        QrPollState::Error {
            code: _,
            message,
            fatal,
        } => {
            if fatal {
                cancel_qr_login(session_id);
            }
            Ok(DoubaoQrPoll {
                status: "error".into(),
                message,
                provider: None,
            })
        }
        QrPollState::Confirmed { redirect_url } => {
            let (cookie_header, screen_name, probed_uid) = finalize_doubao_login_cookies(
                &client,
                &jar,
                redirect_url.as_deref(),
                &mut extra_set_cookies,
            )
            .await;

            cancel_qr_login(session_id);

            if cookie_header.is_empty() || !has_doubao_auth_session(&cookie_header) {
                return Ok(DoubaoQrPoll {
                    status: "error".into(),
                    message: "扫码已确认，但未收到有效登录态 Cookie，请重试".into(),
                    provider: None,
                });
            }

            let preferred_name =
                screen_name
                    .as_deref()
                    .map(|d| format!("豆包-{d}"))
                    .or_else(|| {
                        probed_uid
                            .or_else(|| extract_uid_from_cookie(&cookie_header))
                            .map(|u| format!("豆包-u{}", uid_tail6(&u)))
                    });
            let (saved, bound_note) = save_doubao_login_provider(
                db,
                secrets,
                account_name,
                "豆包扫码",
                preferred_name,
                cookie_header,
                proxy_node_id.as_deref(),
                None,
                true,
            )?;

            Ok(DoubaoQrPoll {
                status: "confirmed".into(),
                message: format!(
                    "扫码登录成功，已导入「{}」并加入豆包号池{bound_note}",
                    saved.name
                ),
                provider: Some(saved),
            })
        }
        QrPollState::Other { status, message } => Ok(DoubaoQrPoll {
            status,
            message,
            provider: None,
        }),
    }
}

async fn post_doubao_passport_form(
    client: &reqwest::Client,
    jar: &reqwest::cookie::Jar,
    url: &str,
    form_body: &str,
    extra_set_cookies: &mut Vec<String>,
) -> Result<Value> {
    let mut req = client
        .post(url)
        .header("Origin", DEFAULT_ORIGIN)
        .header("Referer", format!("{DEFAULT_ORIGIN}/"))
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json, text/plain, */*")
        .body(form_body.to_string());
    if let Some(csrf) = extract_csrf_from_jar(jar) {
        req = req.header("x-tt-passport-csrf-token", csrf);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| AppError::network(format!("请求豆包 Passport 接口失败：{e}")))?;
    capture_set_cookies(resp.headers(), extra_set_cookies);
    resp.json()
        .await
        .map_err(|e| AppError::upstream(format!("解析豆包 Passport 响应失败：{e}")))
}

fn extract_passport_error(body: &Value) -> (i64, String) {
    let data = body.get("data");
    let code = data
        .and_then(|d| d.get("error_code"))
        .and_then(json_i64)
        .or_else(|| body.get("error_code").and_then(json_i64))
        .unwrap_or_else(|| {
            if body
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case("error"))
            {
                -1
            } else {
                0
            }
        });
    let desc = data
        .and_then(|d| {
            d.get("description")
                .or_else(|| d.get("message"))
                .and_then(Value::as_str)
        })
        .or_else(|| body.get("description").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("上游返回未知错误")
        .to_string();
    (code, desc)
}

/// 发送豆包手机短信登录验证码（官方 Web Passport 接口）。
/// 若触发风控滑块/人机验证或频率限制，不会绕过验证码，而是明确返回 `captcha_required: true` 引导改用扫码或桌面端同步。
pub async fn send_sms_code(
    phone: &str,
    country_code: Option<&str>,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    proxy_url: Option<String>,
) -> Result<DoubaoSmsSendResult> {
    let formatted_phone = normalize_doubao_phone(phone, country_code)?;
    let jar = Arc::new(reqwest::cookie::Jar::default());
    let client = build_qr_client(jar.clone(), proxy_url.as_deref())?;

    // 预热豆包主站及 Passport 端点以种入 `ttwid` 和 `passport_csrf_token`。
    let _ = client
        .get(format!("{DEFAULT_ORIGIN}/"))
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "zh-CN,zh;q=0.9")
        .send()
        .await;
    let _ = client
        .get(format!(
            "{DEFAULT_ORIGIN}/passport/web/get_qrcode/?aid={DOUBAO_PASSPORT_AID}&account_sdk_source=web&service=https%3A%2F%2Fwww.doubao.com"
        ))
        .header("Origin", DEFAULT_ORIGIN)
        .header("Referer", format!("{DEFAULT_ORIGIN}/"))
        .send()
        .await;

    let form_body = format!(
        "mobile={}&type=24&mix_mode=1&auto_read=0",
        xor5_hex(&formatted_phone)
    );
    let url = format!(
        "{DEFAULT_ORIGIN}/passport/web/send_code/?aid={DOUBAO_PASSPORT_AID}&account_sdk_source=web&language=zh"
    );
    let mut _ignored_cookies = Vec::new();
    let body =
        post_doubao_passport_form(&client, &jar, &url, &form_body, &mut _ignored_cookies).await?;
    let Some(data) = body.get("data") else {
        return Err(AppError::upstream("豆包短信验证码接口未返回 data 字段"));
    };

    let (err_code, desc) = extract_passport_error(&body);
    let has_captcha = data
        .get("captcha")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || data
            .get("verify_center_decision_conf")
            .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));

    if err_code == 0 && !has_captcha {
        let session_id = Uuid::new_v4().to_string();
        let cleaned_name = account_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let cleaned_node_id = proxy_node_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        {
            let mut map = sms_sessions().lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            map.retain(|_, s| now.saturating_duration_since(s.created_at) < DOUBAO_SMS_TTL);
            map.insert(
                session_id.clone(),
                SmsSession {
                    formatted_phone,
                    jar,
                    client,
                    account_name: cleaned_name,
                    proxy_node_id: cleaned_node_id,
                    created_at: now,
                },
            );
        }
        return Ok(DoubaoSmsSendResult {
            session_id,
            message: "验证码已发送，请查收短信并输入 6 位验证码".into(),
            captcha_required: false,
        });
    }

    if has_captcha || matches!(err_code, 1105 | 1101 | 1102 | 7) {
        return Ok(DoubaoSmsSendResult {
            session_id: String::new(),
            message: format!(
                "豆包风控触发人机验证或频率限制（code={err_code}：{desc}），请切换纯净代理节点、改用左侧「扫码登录」或在本机豆包桌面端登录后点击「一键同步」"
            ),
            captcha_required: true,
        });
    }

    Err(AppError::upstream(format!(
        "发送豆包短信验证码失败（code={err_code}）：{desc}"
    )))
}

/// 提交豆包短信验证码完成登录，收集完整 Cookie 并保存进豆包号池。
pub async fn complete_sms_login(
    session_id: &str,
    code: &str,
    db: &Db,
    secrets: &dyn SecretStore,
) -> Result<DoubaoSmsLoginResult> {
    let code_trimmed = code.trim();
    if code_trimmed.len() < 4 || !code_trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Err(AppError::invalid("请输入有效的数字短信验证码"));
    }

    let (formatted_phone, jar, client, account_name, proxy_node_id) = {
        let mut map = sms_sessions().lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = map.get(session_id) else {
            return Err(AppError::invalid(
                "短信验证会话不存在或已过期，请重新获取验证码",
            ));
        };
        if Instant::now().saturating_duration_since(s.created_at) >= DOUBAO_SMS_TTL {
            map.remove(session_id);
            return Err(AppError::invalid("短信验证码会话已过期，请重新获取验证码"));
        }
        (
            s.formatted_phone.clone(),
            s.jar.clone(),
            s.client.clone(),
            s.account_name.clone(),
            s.proxy_node_id.clone(),
        )
    };

    let form_body = format!(
        "mobile={}&code={}&mix_mode=1",
        xor5_hex(&formatted_phone),
        xor5_hex(code_trimmed)
    );
    let primary_url = format!(
        "{DEFAULT_ORIGIN}/passport/web/sms_login_only/?aid={DOUBAO_PASSPORT_AID}&account_sdk_source=web&language=zh"
    );
    let mut extra_set_cookies = Vec::new();
    let mut body = post_doubao_passport_form(
        &client,
        &jar,
        &primary_url,
        &form_body,
        &mut extra_set_cookies,
    )
    .await?;

    let (mut err_code, mut desc) = extract_passport_error(&body);
    if matches!(err_code, 1009 | 16) {
        let fallback_url = format!(
            "{DEFAULT_ORIGIN}/passport/web/sms_login/?aid={DOUBAO_PASSPORT_AID}&account_sdk_source=web&language=zh"
        );
        body = post_doubao_passport_form(
            &client,
            &jar,
            &fallback_url,
            &form_body,
            &mut extra_set_cookies,
        )
        .await?;
        let pair = extract_passport_error(&body);
        err_code = pair.0;
        desc = pair.1;
    }

    if err_code != 0 {
        let desc_lower = desc.to_ascii_lowercase();
        let is_expired = matches!(err_code, 1202 | 1203)
            || desc.contains("过期")
            || desc.contains("失效")
            || desc_lower.contains("expired");
        if is_expired {
            sms_sessions()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(session_id);
        }
        return Err(AppError::upstream(format!(
            "豆包短信登录失败（code={err_code}）：{desc}"
        )));
    }

    let redirect_url = body
        .pointer("/data/redirect_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with("http"));

    let (cookie_header, screen_name, probed_uid) =
        finalize_doubao_login_cookies(&client, &jar, redirect_url, &mut extra_set_cookies).await;

    sms_sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session_id);

    if cookie_header.is_empty() || !has_doubao_auth_session(&cookie_header) {
        return Err(AppError::upstream(
            "短信验证已通过，但未收到有效登录态 Cookie，请重试",
        ));
    }

    let preferred_name = phone_last4(&formatted_phone)
        .map(|last4| format!("豆包-尾号{last4}"))
        .or_else(|| screen_name.as_deref().map(|d| format!("豆包-{d}")))
        .or_else(|| {
            probed_uid
                .or_else(|| extract_uid_from_cookie(&cookie_header))
                .map(|u| format!("豆包-u{}", uid_tail6(&u)))
        });
    let (saved, bound_note) = save_doubao_login_provider(
        db,
        secrets,
        account_name,
        "豆包短信",
        preferred_name,
        cookie_header,
        proxy_node_id.as_deref(),
        None,
        true,
    )?;

    Ok(DoubaoSmsLoginResult {
        message: format!(
            "短信登录成功，已导入「{}」并加入豆包号池{bound_note}",
            saved.name
        ),
        provider: saved,
    })
}

/// 可指定上游 `origin` 的豆包隔离 WebView Cookie 登录完成与入库入口（便于本地 Mock E2E 测验）：
/// - 经 [`probe_doubao_account_info`] 双段校验（`/passport/account/info/v2/` → `/samantha/user/preference/get`）；
/// - **仅当**上游明确返回 `DoubaoAccountProbe::Unauthenticated` 时返回 `Err` 让 WebView 继续等待；
/// - `Verified` 与非鉴权降级的 `Unverified`（已持有核心登录 Cookie）均立即安全落库、按身份去重并绑定代理与固定设备指纹。
pub async fn complete_webview_cookie_login_with_origin(
    db: &Db,
    secrets: &Arc<dyn SecretStore>,
    origin: &str,
    raw_cookie: &str,
    account_name: Option<&str>,
    proxy_url: Option<&str>,
    auto_pin_machine_id: bool,
) -> std::result::Result<DoubaoLoginSavedAccount, String> {
    let mut clean_cookie = normalize_cookie_header(raw_cookie);

    if clean_cookie.is_empty() || !has_doubao_auth_session(&clean_cookie) {
        return Err("未检测到有效的豆包登录态 Cookie（sessionid / sid_guard / sid_tt）".into());
    }

    let mut verified = false;
    let mut display_name: Option<String> = None;
    let mut probed_uid: Option<String> = extract_uid_from_cookie(&clean_cookie);

    if let Ok(client) = build_qr_client(Arc::new(reqwest::cookie::Jar::default()), proxy_url) {
        let (probe, set_cookies) =
            probe_doubao_account_info_with_cookies(&client, origin, &clean_cookie, account_name)
                .await;
        if let Some(merged) = super::merge_cookie_header(&clean_cookie, &set_cookies) {
            clean_cookie = merged;
        }
        match probe {
            DoubaoAccountProbe::Verified {
                user_id,
                screen_name,
            } => {
                verified = true;
                if user_id.is_some() {
                    probed_uid = user_id;
                }
                display_name = screen_name;
            }
            DoubaoAccountProbe::Unauthenticated(reason) => {
                return Err(format!(
                    "豆包登录态尚未完成校验（{reason}），等待页面完成登录"
                ));
            }
            DoubaoAccountProbe::Unverified { user_id, note } => {
                if user_id.is_some() {
                    probed_uid = user_id;
                }
                tracing::warn!(
                    note = %note,
                    "豆包 WebView 探活遇到非鉴权瞬态异常，已持有有效会话 Cookie，降级落库不阻塞登录"
                );
            }
        }
    }

    let probed_uid_copy = probed_uid.clone();
    let preferred_name = display_name
        .as_deref()
        .map(|d| format!("豆包-{d}"))
        .or_else(|| {
            probed_uid
                .or_else(|| extract_uid_from_cookie(&clean_cookie))
                .map(|u| format!("豆包-u{}", uid_tail6(&u)))
        });
    let (saved, _) = save_doubao_login_provider_with_uid(
        db,
        secrets.as_ref(),
        account_name.map(str::to_string),
        "豆包扫码",
        preferred_name,
        clean_cookie,
        probed_uid_copy.as_deref(),
        None,
        proxy_url,
        auto_pin_machine_id,
    )
    .map_err(|e| e.message)?;

    Ok(DoubaoLoginSavedAccount {
        provider_id: saved.id,
        name: saved.name,
        display_name,
        verified,
    })
}

/// 隔离 WebView 登录捕获到豆包登录态 Cookie 后，走同一代理校验并写入豆包号池。
pub async fn complete_webview_cookie_login(
    db: &Db,
    secrets: &Arc<dyn SecretStore>,
    cookie_header: &str,
    account_name: Option<&str>,
    proxy_url: Option<&str>,
) -> std::result::Result<DoubaoLoginSavedAccount, String> {
    complete_webview_cookie_login_with_origin(
        db,
        secrets,
        DEFAULT_ORIGIN,
        cookie_header,
        account_name,
        proxy_url,
        true,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_doubao_work_mode_request() {
        let body = encode_chat_body("doubao-seed-2.0-pro", "你好，介绍下 Rust");
        assert_eq!(body["option"]["agent_mode"], 1);
        assert_eq!(body["option"]["conversation_mode"], 2);
        // 历史别名 doubao-seed-2.0-pro 映射到 doubao-2.1-pro（model_item_key="5"）
        assert_eq!(body["option"]["model_config"]["model_item_key"], "5");
        assert_eq!(
            body["option"]["model_config"]["model_extra_params"]["total_window_size"],
            "256000"
        );
        assert_eq!(
            body["messages"][0]["content_block"][0]["content"]["text_block"]["text"],
            "你好，介绍下 Rust"
        );
    }

    #[test]
    fn parses_chunk_delta_stream_chunk_and_reply_end() {
        let d = parse_sse_event("CHUNK_DELTA", &json!({"text": "Hello"}));
        assert_eq!(d.text.as_deref(), Some("Hello"));
        assert!(!d.finished);

        let sc = parse_sse_event(
            "STREAM_CHUNK",
            &json!({
                "patch_op": [{
                    "patch_value": {
                        "content_block": [
                            {"block_type": 10040, "content": {"thinking_block": {"streaming_title": "思考中"}}},
                            {"block_type": 10000, "content": {"text_block": {"text": "正文"}}}
                        ]
                    }
                }]
            }),
        );
        // UI 占位标题「思考中」必须被过滤，不污染思考流
        assert!(sc.thinking.is_none());
        assert_eq!(sc.text.as_deref(), Some("正文"));

        let end = parse_sse_event(
            "SSE_REPLY_END",
            &json!({"end_type": 1, "msg_finish_attr": {"brief": "完整回答"}}),
        );
        assert!(end.finished);
        assert_eq!(end.brief.as_deref(), Some("完整回答"));
    }

    #[test]
    fn build_headers_strips_cookie_prefix_and_sets_agw_js_conv() {
        let h = build_headers("Cookie: sessionid=abc; ttwid=def");
        assert_eq!(h[0], ("Cookie".into(), "sessionid=abc; ttwid=def".into()));
        assert!(h.iter().any(|(k, v)| k == "Agw-Js-Conv" && v == "str"));
    }

    #[test]
    fn completion_url_appends_stable_params_for_doubao_web() {
        let u1 = completion_url(
            "https://www.doubao.com/chat/completion",
            Some("prov-1"),
            "sessionid=abc",
        );
        let u2 = completion_url(
            "https://www.doubao.com/chat/completion",
            Some("prov-1"),
            "sessionid=xyz",
        );
        assert_eq!(
            u1, u2,
            "同 provider_id 必须生成稳定 device_id/web_id/tea_uuid"
        );
        assert!(u1.contains("aid=497858"));
        assert!(u1.contains("device_platform=web"));
        assert!(u1.contains("samantha_web=1"));
        assert!(u1.contains("use-olympus-account=1"));
        assert!(u1.contains("device_id="));
        assert!(u1.contains("web_id="));
        assert!(u1.contains("tea_uuid="));

        // 已有 query 参数或非 www.doubao.com 原样保留
        let custom = completion_url(
            "https://www.doubao.com/chat/completion?aid=1",
            Some("prov-1"),
            "sessionid=abc",
        );
        assert_eq!(custom, "https://www.doubao.com/chat/completion?aid=1");
        let proxy = completion_url(
            "https://relay.example.com/chat/completion",
            Some("prov-1"),
            "sessionid=abc",
        );
        assert_eq!(proxy, "https://relay.example.com/chat/completion");
    }

    #[test]
    fn sqlite_cookie_extractor_filters_expired_and_picks_freshest_after_decrypt() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("Cookies");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO meta (key, value) VALUES ('version', '24');
             CREATE TABLE cookies (
                 host_key TEXT NOT NULL,
                 name TEXT NOT NULL,
                 value TEXT NOT NULL,
                 encrypted_value BLOB NOT NULL,
                 expires_utc INTEGER NOT NULL,
                 last_access_utc INTEGER NOT NULL
             );",
        )
        .unwrap();
        let now_chrome = now_chromium_utc_micros();
        let expired = now_chrome - 10_000_000;
        let future = now_chrome + 86_400_000_000;

        // 1. 过期的 www.doubao.com sessionid（即便 last_access 更新，必须被过滤掉）
        conn.execute(
            "INSERT INTO cookies VALUES ('www.doubao.com', 'sessionid', 'expired_sid', X'', ?1, ?2)",
            rusqlite::params![expired, now_chrome + 999],
        )
        .unwrap();
        // 2. 新鲜但损坏密文的 .doubao.com sessionid（解密失败不应占用 seen！）
        conn.execute(
            "INSERT INTO cookies VALUES ('.doubao.com', 'sessionid', '', X'763130deadbeef', ?1, ?2)",
            rusqlite::params![future, now_chrome + 500],
        )
        .unwrap();
        // 3. 稍旧但有效明文的 .doubao.com sessionid（新鲜于更老的 www.doubao.com）
        conn.execute(
            "INSERT INTO cookies VALUES ('.doubao.com', 'sessionid', 'fresh_dot_sid', X'', ?1, ?2)",
            rusqlite::params![future, now_chrome + 200],
        )
        .unwrap();
        // 4. 更老的 www.doubao.com sessionid（不得压过更新的 .doubao.com）
        conn.execute(
            "INSERT INTO cookies VALUES ('www.doubao.com', 'sessionid', 'stale_www_sid', X'', ?1, ?2)",
            rusqlite::params![future, now_chrome + 100],
        )
        .unwrap();
        // 5. 子域名 passport.doubao.com 的有效 cookie
        conn.execute(
            "INSERT INTO cookies VALUES ('passport.doubao.com', 'sid_tt', 'tt_val', X'', 0, ?1)",
            rusqlite::params![now_chrome + 150],
        )
        .unwrap();
        drop(conn);

        let header = extract_cookies_from_sqlite(&db_path, None).unwrap();
        assert!(header.contains("sessionid=fresh_dot_sid"), "got: {header}");
        assert!(header.contains("sid_tt=tt_val"), "got: {header}");
        assert!(!header.contains("expired_sid"), "got: {header}");
        assert!(!header.contains("stale_www_sid"), "got: {header}");

        let score = score_cookies_file(&db_path);
        assert_eq!(score.0, 1);
        assert_eq!(score.2, 4);
    }

    #[test]
    fn extract_plist_short_version_parses_info_plist() {
        let sample = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.bot.pc.doubao</string>
  <key>CFBundleShortVersionString</key>
  <string>2.37.18</string>
</dict></plist>"#;
        assert_eq!(
            extract_plist_short_version(sample).as_deref(),
            Some("2.37.18")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn decrypt_chromium_v10_cookie_strips_v24_domain_hash() {
        use sha2::{Digest, Sha256};

        let key = derive_chromium_macos_key("test-doubao-master-secret");
        let host = ".doubao.com";
        let cookie_val = "session_abc_123456";
        let mut plaintext = Sha256::digest(host.as_bytes()).to_vec();
        plaintext.extend_from_slice(cookie_val.as_bytes());

        let iv = [0x20u8; 16];
        let mut cipher = vec![0u8; plaintext.len() + 32];
        let mut moved: usize = 0;
        let rc = unsafe {
            cc::CCCrypt(
                cc::K_CC_ENCRYPT,
                cc::K_CC_ALGORITHM_AES128,
                cc::K_CC_OPTION_PKCS7_PADDING,
                key.as_ptr().cast(),
                key.len(),
                iv.as_ptr().cast(),
                plaintext.as_ptr().cast(),
                plaintext.len(),
                cipher.as_mut_ptr().cast(),
                cipher.len(),
                &mut moved,
            )
        };
        assert_eq!(rc, cc::K_CC_SUCCESS);
        cipher.truncate(moved);
        let mut v10 = b"v10".to_vec();
        v10.extend_from_slice(&cipher);

        let decrypted = decrypt_chromium_v10_cookie(&v10, &key, host, 24);
        assert_eq!(decrypted.as_deref(), Some(cookie_val));
    }

    #[test]
    fn doubao_resync_guard_requires_matching_account_identity() {
        assert!(should_resync_local_doubao(
            true,
            Some("doubao:uid:123456"),
            Some("doubao:uid:123456")
        ));
        assert!(!should_resync_local_doubao(
            false,
            Some("doubao:uid:123456"),
            Some("doubao:uid:123456")
        ));
        // 不同账号绝不允许互相覆盖
        assert!(!should_resync_local_doubao(
            true,
            Some("doubao:uid:123456"),
            Some("doubao:uid:999999")
        ));
        // 任一侧缺少可验证身份时绝不覆盖
        assert!(!should_resync_local_doubao(
            true,
            None,
            Some("doubao:uid:123456")
        ));
        assert!(!should_resync_local_doubao(
            true,
            Some("doubao:uid:123456"),
            None
        ));
        assert_eq!(
            resolve_doubao_origin("https://relay.example.com/chat/completion"),
            "https://relay.example.com"
        );
        assert_eq!(resolve_doubao_origin(""), DEFAULT_ORIGIN);
    }

    #[test]
    fn xor5_hex_and_phone_normalization() {
        // '+' (0x2b ^ 5 = 0x2e), '8' (0x38 ^ 5 = 0x3d), '6' (0x36 ^ 5 = 0x33), ' ' (0x20 ^ 5 = 0x25)
        assert_eq!(xor5_hex("+86 "), "2e3d3325");
        assert_eq!(xor5_hex("123456"), "343736313033");

        assert_eq!(
            normalize_doubao_phone("13800138000", None).unwrap(),
            "+86 13800138000"
        );
        assert_eq!(
            normalize_doubao_phone("138-0013 8000", Some("+86")).unwrap(),
            "+86 13800138000"
        );
        assert_eq!(
            normalize_doubao_phone("9123-4567", Some("+852")).unwrap(),
            "+852 91234567"
        );
        assert_eq!(
            normalize_doubao_phone("415 555 0199", Some("1")).unwrap(),
            "+1 4155550199"
        );
        assert_eq!(
            normalize_doubao_phone("+86 13800138000", None).unwrap(),
            "+86 13800138000"
        );
        assert_eq!(
            normalize_doubao_phone("+8613800138000", None).unwrap(),
            "+86 13800138000"
        );
        assert_eq!(phone_last4("+86 13800138123").as_deref(), Some("8123"));
        assert!(normalize_doubao_phone("", None).is_err());
        assert!(normalize_doubao_phone("123", None).is_err());
        assert!(normalize_doubao_phone("not-a-phone", None).is_err());
    }

    #[test]
    fn qr_status_parser_handles_strings_ints_and_error_code_2035() {
        // String statuses
        assert_eq!(
            parse_qr_poll_response(&json!({"data": {"status": "new"}})),
            QrPollState::New
        );
        assert_eq!(
            parse_qr_poll_response(&json!({"data": {"status": "1"}})),
            QrPollState::New
        );
        assert_eq!(
            parse_qr_poll_response(&json!({"data": {"status": "scanned"}})),
            QrPollState::Scanned
        );
        assert_eq!(
            parse_qr_poll_response(&json!({"data": {"status": "2"}})),
            QrPollState::Scanned
        );
        assert_eq!(
            parse_qr_poll_response(&json!({
                "data": {
                    "status": "confirmed",
                    "redirect_url": "https://www.doubao.com/chat/"
                }
            })),
            QrPollState::Confirmed {
                redirect_url: Some("https://www.doubao.com/chat/".into())
            }
        );
        assert!(matches!(
            parse_qr_poll_response(&json!({"data": {"status": "expired"}})),
            QrPollState::Expired { .. }
        ));
        assert!(matches!(
            parse_qr_poll_response(&json!({"data": {"status": "5"}})),
            QrPollState::Expired { .. }
        ));

        // Integer statuses 1..=5
        assert_eq!(
            parse_qr_poll_response(&json!({"data": {"status": 1}})),
            QrPollState::New
        );
        assert_eq!(
            parse_qr_poll_response(&json!({"data": {"status": 2}})),
            QrPollState::Scanned
        );
        assert_eq!(
            parse_qr_poll_response(&json!({"data": {"status": 3}})),
            QrPollState::Confirmed { redirect_url: None }
        );
        assert!(matches!(
            parse_qr_poll_response(&json!({"data": {"status": 4}})),
            QrPollState::Expired { .. }
        ));
        assert!(matches!(
            parse_qr_poll_response(&json!({"data": {"status": 5}})),
            QrPollState::Expired { .. }
        ));

        // error_code 2035 ("非法请求") MUST NOT fall back to New!
        let err_2035 = parse_qr_poll_response(&json!({
            "message": "error",
            "data": {
                "error_code": 2035,
                "description": "非法请求"
            }
        }));
        assert_eq!(
            err_2035,
            QrPollState::Error {
                code: 2035,
                message: "豆包扫码状态校验失败（code=2035）：非法请求".into(),
                fatal: true,
            }
        );

        // Expired token error_code maps to Expired (2047)
        let err_expired = parse_qr_poll_response(&json!({
            "message": "error",
            "data": {
                "error_code": 2047,
                "description": "二维码已过期"
            }
        }));
        assert!(matches!(err_expired, QrPollState::Expired { .. }));

        // error_code 2046 MUST NOT be misclassified as Expired — it is ByteDance WebGuard risk control
        let err_2046 = parse_qr_poll_response(&json!({
            "message": "error",
            "data": {
                "error_code": 2046,
                "description": "为保证账号安全，暂不支持此操作"
            }
        }));
        assert!(
            !matches!(err_2046, QrPollState::Expired { .. }),
            "code=2046 must not be misclassified as Expired"
        );
        match err_2046 {
            QrPollState::RiskBlocked { code, message } => {
                assert_eq!(code, 2046);
                assert!(
                    message.contains("2046"),
                    "message should mention 2046: {message}"
                );
                assert!(
                    message.contains("官方隔离窗口登录"),
                    "message should guide user to isolated webview login: {message}"
                );
            }
            other => panic!("expected RiskBlocked for code=2046, got {other:?}"),
        }
    }

    #[test]
    fn next_unused_doubao_name_avoids_overwriting_existing_accounts() {
        assert_eq!(next_unused_doubao_name(&[], "豆包扫码"), "豆包扫码-1");

        // Deleting 豆包扫码-1 leaves 豆包扫码-2; next auto name must pick 豆包扫码-1, never 豆包扫码-2!
        let after_delete_1 = vec!["豆包扫码-2".to_string()];
        assert_eq!(
            next_unused_doubao_name(&after_delete_1, "豆包扫码"),
            "豆包扫码-1"
        );

        let gap = vec![
            "豆包桌面端".to_string(),
            "豆包扫码-1".to_string(),
            "豆包扫码-3".to_string(),
        ];
        assert_eq!(next_unused_doubao_name(&gap, "豆包扫码"), "豆包扫码-2");

        let contiguous = vec!["豆包短信-1".to_string(), "豆包短信-2".to_string()];
        assert_eq!(
            next_unused_doubao_name(&contiguous, "豆包短信"),
            "豆包短信-3"
        );
    }

    #[test]
    fn harvest_doubao_cookies_merges_jar_and_extra_set_cookies() {
        let jar = reqwest::cookie::Jar::default();
        let www_url = reqwest::Url::parse("https://www.doubao.com/").unwrap();
        let passport_url = reqwest::Url::parse("https://passport.doubao.com/").unwrap();
        let root_url = reqwest::Url::parse("https://doubao.com/").unwrap();

        jar.add_cookie_str("ttwid=ttwid_val; Domain=.doubao.com; Path=/", &www_url);
        jar.add_cookie_str(
            "passport_csrf_token_default=csrf_def; Domain=.doubao.com; Path=/",
            &passport_url,
        );
        assert_eq!(
            extract_csrf_from_jar(&jar).as_deref(),
            Some("csrf_def"),
            "should fall back to passport_csrf_token_default"
        );
        jar.add_cookie_str(
            "passport_csrf_token=csrf_old; Domain=.doubao.com; Path=/",
            &passport_url,
        );
        assert_eq!(
            extract_csrf_from_jar(&jar).as_deref(),
            Some("csrf_old"),
            "should prefer passport_csrf_token over default"
        );
        jar.add_cookie_str(
            "sid_guard=guard_live; Domain=.doubao.com; Path=/",
            &root_url,
        );
        jar.add_cookie_str(
            "sid_tt=sid_tt_val; Domain=passport.doubao.com; Path=/",
            &passport_url,
        );

        let extra_set_cookies = vec![
            "sessionid=live_sid; Path=/; HttpOnly; Domain=.doubao.com".to_string(),
            "sessionid_ss=live_sid_ss; Path=/; HttpOnly".to_string(),
            "odin_tt=odin_val; Path=/".to_string(),
            "passport_csrf_token=csrf_new; Path=/".to_string(),
            // Deletion instruction must NOT wipe valid sid_guard from jar!
            "sid_guard=deleted; Max-Age=0; Path=/".to_string(),
        ];

        let merged = harvest_doubao_cookies(&jar, &extra_set_cookies);
        assert_eq!(
            extract_cookie_value(&merged, "sessionid").as_deref(),
            Some("live_sid")
        );
        assert_eq!(
            extract_cookie_value(&merged, "sessionid_ss").as_deref(),
            Some("live_sid_ss")
        );
        assert_eq!(
            extract_cookie_value(&merged, "sid_guard").as_deref(),
            Some("guard_live")
        );
        assert_eq!(
            extract_cookie_value(&merged, "sid_tt").as_deref(),
            Some("sid_tt_val")
        );
        assert_eq!(
            extract_cookie_value(&merged, "ttwid").as_deref(),
            Some("ttwid_val")
        );
        assert_eq!(
            extract_cookie_value(&merged, "passport_csrf_token").as_deref(),
            Some("csrf_new")
        );
        assert_eq!(
            extract_cookie_value(&merged, "odin_tt").as_deref(),
            Some("odin_val")
        );
        assert!(has_doubao_auth_session(&merged));
        assert_eq!(
            merged.matches("passport_csrf_token=").count(),
            1,
            "cookie names must be deduplicated: {merged}"
        );
    }

    #[test]
    fn completion_url_with_pin_derives_stable_device_ids_from_pinned_machine_id() {
        let base = "https://www.doubao.com/chat/completion";
        let pin_a_1 =
            completion_url_with_pin(base, Some("prov-1"), "sessionid=a", Some("pin-alpha"));
        let pin_a_2 =
            completion_url_with_pin(base, Some("prov-2"), "sessionid=b", Some("pin-alpha"));
        let pin_b = completion_url_with_pin(base, Some("prov-1"), "sessionid=a", Some("pin-beta"));
        let unpinned = completion_url_with_pin(base, Some("prov-1"), "sessionid=a", None);
        let blank_pin = completion_url_with_pin(base, Some("prov-1"), "sessionid=a", Some("   "));

        assert_eq!(
            pin_a_1, pin_a_2,
            "same pinned_machine_id must produce identical device_id/web_id/tea_uuid"
        );
        assert_ne!(
            pin_a_1, pin_b,
            "different pinned_machine_id must produce distinct device_id/web_id/tea_uuid"
        );
        assert_ne!(
            pin_a_1, unpinned,
            "pinned_machine_id must override provider_id seed"
        );
        assert_eq!(
            blank_pin, unpinned,
            "blank pinned_machine_id must fall back to provider_id"
        );
        assert!(pin_a_1.contains("device_id="));
        assert!(pin_a_1.contains("web_id="));
        assert!(pin_a_1.contains("tea_uuid="));

        // Existing query params and non-doubao URLs remain untouched
        assert_eq!(
            completion_url_with_pin(
                "https://www.doubao.com/chat/completion?aid=1",
                Some("prov-1"),
                "sessionid=a",
                Some("pin-alpha"),
            ),
            "https://www.doubao.com/chat/completion?aid=1"
        );
        assert_eq!(
            completion_url_with_pin(
                "https://relay.example.com/chat/completion",
                Some("prov-1"),
                "sessionid=a",
                Some("pin-alpha"),
            ),
            "https://relay.example.com/chat/completion"
        );
    }

    #[test]
    fn resolve_model_key_and_canonical_friendly_id_cover_work_chat_and_raw_passthrough() {
        assert_eq!(resolve_model_key("auto"), "9");
        assert_eq!(resolve_model_key("doubao-2.1-pro"), "5");
        assert_eq!(resolve_model_key("doubao-2.1-lite"), "seed-lite-7b");
        assert_eq!(resolve_model_key("doubao-2.1-turbo"), "3");
        assert_eq!(resolve_model_key("doubao-fast"), "0");
        assert_eq!(
            resolve_model_key("deepseek-v4.1-flash"),
            "person-deepseek-v4-1-flash-261017"
        );
        assert_eq!(
            resolve_model_key("deepseek-v3.2"),
            "person-deepseek-v4-1-flash-261017"
        );
        assert_eq!(
            resolve_model_key("deepseek-r1"),
            "person-deepseek-v4-pro-ga-260813"
        );
        assert_eq!(
            resolve_model_key("kimi-k3.1-pro"),
            "person-kimi-k3-1-pro-261111"
        );
        assert_eq!(
            resolve_model_key("kimi-k3.1-pro-fast"),
            "person-kimi-k3-1-pro-highspeed-261111"
        );
        assert_eq!(resolve_model_key("glm-5.4"), "person-glm-5-4");
        assert_eq!(resolve_model_key("qwen4-max"), "person-qwen4-max");
        // 原始 upstream key 直接透传
        assert_eq!(
            resolve_model_key("person-future-model-270101"),
            "person-future-model-270101"
        );

        assert_eq!(canonical_friendly_id("9"), "auto");
        assert_eq!(canonical_friendly_id("5"), "doubao-2.1-pro");
        assert_eq!(
            canonical_friendly_id("person-kimi-k3-1-pro-261111"),
            "kimi-k3.1-pro"
        );
        assert_eq!(
            canonical_friendly_id("person-deepseek-v4-1-flash-261201"),
            "deepseek-v4.1-flash"
        );
        assert_eq!(
            canonical_friendly_id("person-brand-new-999"),
            "person-brand-new-999"
        );
    }

    #[test]
    fn encodes_doubao_work_vs_chat_models_across_all_three_mirrored_locations() {
        let kimi = encode_chat_body("kimi-k3.1-pro", "测试工作模式");
        assert_eq!(kimi["option"]["agent_mode"], 1);
        assert_eq!(kimi["option"]["conversation_mode"], 2);
        assert_eq!(kimi["option"]["need_deep_think"], 10001);
        assert_eq!(
            kimi["option"]["conversation_init_ext"]["model_item_key"],
            "person-kimi-k3-1-pro-261111"
        );
        assert_eq!(kimi["option"]["conversation_init_ext"]["mode_id"], "3");
        assert_eq!(
            kimi["option"]["conversation_init_ext"]["reasoning_effort"],
            "5"
        );
        assert_eq!(
            kimi["option"]["model_config"]["model_item_key"],
            "person-kimi-k3-1-pro-261111"
        );
        assert_eq!(kimi["option"]["model_config"]["reasoning_effort"], 5);
        assert_eq!(
            kimi["option"]["model_config"]["model_extra_params"]["memory_profile"],
            "300k_230"
        );
        assert_eq!(
            kimi["option"]["aggregate_params"]["model_item_key"],
            "person-kimi-k3-1-pro-261111"
        );
        assert_eq!(kimi["option"]["aggregate_params"]["mode_id"], "3");

        let ds = encode_chat_body("deepseek-v4.1-flash", "测试 DeepSeek");
        assert_eq!(
            ds["option"]["model_config"]["model_item_key"],
            "person-deepseek-v4-1-flash-261017"
        );

        let fast = encode_chat_body("doubao-fast", "快速回答");
        assert_eq!(fast["option"]["agent_mode"], 2);
        assert_eq!(fast["option"]["need_deep_think"], 0);
        assert_eq!(fast["option"]["conversation_init_ext"]["mode_id"], "1");
        assert_eq!(fast["option"]["model_config"]["model_item_key"], "0");
        assert_eq!(fast["option"]["aggregate_params"]["mode_id"], "1");

        // build_headers 自动注入 x-tt-passport-csrf-token 与 x-flow-trace
        let hdrs = build_headers("sessionid=abc; passport_csrf_token=csrf_xyz");
        assert!(hdrs
            .iter()
            .any(|(k, v)| k == "x-tt-passport-csrf-token" && v == "csrf_xyz"));
        assert!(hdrs
            .iter()
            .any(|(k, v)| k == "x-flow-trace" && v.starts_with("04-")));
    }

    #[test]
    fn parses_brief_list_and_ssr_chat_page_model_catalogs() {
        let brief = json!({
            "code": 0,
            "data": {
                "entry_list": [
                    {
                        "action_bar_key": "other_bar",
                        "active_switch_conf": {
                            "menu_conf": {
                                "item_list": [{ "model_item_key": "0", "name": "极速" }]
                            }
                        }
                    },
                    {
                        "action_bar_key": "coco_deep_thinking",
                        "active_switch_conf": {
                            "menu_conf_v2": {
                                "model_list": {
                                    "item_list": [
                                        {
                                            "model_item_key": "person-deepseek-v4-1-flash-261017",
                                            "name": "DeepSeek V4.1 Flash",
                                            "default_mode": "3",
                                            "model_extra_params": { "memory_profile": "300k_230", "total_window_size": "300000" },
                                            "reasoning_effort_config": { "default_level": 5 }
                                        },
                                        {
                                            "model_item_key": "5",
                                            "name": "豆包 2.1 Pro"
                                        }
                                    ]
                                }
                            }
                        }
                    }
                ]
            }
        });
        let brief_models = parse_brief_list_models(&brief);
        assert_eq!(brief_models.len(), 3);
        assert_eq!(brief_models[0].friendly_id, "deepseek-v4.1-flash");
        assert_eq!(brief_models[1].friendly_id, "doubao-2.1-pro");
        assert_eq!(brief_models[2].friendly_id, "doubao-fast");

        let html = r#"<html><script>window.__INITIAL__={"noise":"{\"x\":1}","modeSelectData": {"menuConfV2":{"mode_list":{"item_list":[{"default_conversation_mode":"chat","mode_id":"1","agent_mode":2,"model_list":{"item_list":[{"model_item_key":"0","name":"快速"}]}},{"default_conversation_mode":"office","mode_id":"3","agent_mode":1,"model_list":{"item_list":[{"model_item_key":"person-kimi-k3-1-pro-261111","name":"Kimi K3.1 Pro","model_extra_params":{"memory_profile":"300k_230","total_window_size":"300000"},"reasoning_effort_config":{"default_level":6}},{"model_item_key":"person-brand-new-v9","name":"Brand New"}]}}]}}}};</script></html>"#;
        let ssr_models = parse_chat_page_models(html);
        assert_eq!(ssr_models.len(), 3);
        assert_eq!(ssr_models[0].model_item_key, "person-kimi-k3-1-pro-261111");
        assert_eq!(ssr_models[0].friendly_id, "kimi-k3.1-pro");
        assert_eq!(ssr_models[0].mode_id, "3");
        assert_eq!(ssr_models[0].agent_mode, 1);
        assert_eq!(ssr_models[0].default_effort, 6);
        assert_eq!(ssr_models[1].model_item_key, "person-brand-new-v9");
        assert_eq!(ssr_models[1].friendly_id, "person-brand-new-v9");
        // 同时解析 chat 模式模型
        assert_eq!(ssr_models[2].model_item_key, "0");
        assert_eq!(ssr_models[2].friendly_id, "doubao-fast");
        assert_eq!(ssr_models[2].mode_id, "1");
        assert_eq!(ssr_models[2].agent_mode, 2);
    }

    #[test]
    fn parses_sse_thinking_blocks_ask_blocks_and_blocks_wildcard_and_classifies_errors() {
        // CHUNK_DELTA with _thinking: true routes to thinking
        let cd_think = parse_sse_event(
            "CHUNK_DELTA",
            &json!({"text": "推理步骤", "_thinking": true}),
        );
        assert_eq!(cd_think.thinking.as_deref(), Some("推理步骤"));
        assert!(cd_think.text.is_none());

        // STREAM_CHUNK with 10040 parent + child 10000 + icon_url deep_think + answer 10000
        let sc = parse_sse_event(
            "STREAM_CHUNK",
            &json!({
                "patch_op": [{
                    "patch_value": {
                        "content_block": [
                            {"block_type": 10040, "block_id": "blk_think_1", "content": {"thinking_block": {"text": "首段思考"}}},
                            {"block_type": 10000, "block_id": "blk_child_1", "parent_id": "blk_think_1", "content": {"text_block": {"text": "子块推理"}}},
                            {"block_type": 10000, "block_id": "blk_icon_1", "parent_id": "", "content": {"text_block": {"text": "图标推理", "icon_url": "https://cdn/deep_think.png"}}},
                            {"block_type": 10000, "block_id": "blk_ans_1", "parent_id": "", "content": {"text_block": {"text": "最终答案"}}}
                        ]
                    }
                }]
            }),
        );
        assert_eq!(sc.thinking.as_deref(), Some("首段思考子块推理图标推理"));
        assert_eq!(sc.text.as_deref(), Some("最终答案"));

        // 跨帧子思考块也能通过已记忆的 blk_think_1 路由到 thinking
        let sc_next = parse_sse_event(
            "STREAM_MSG_NOTIFY",
            &json!({
                "content": {
                    "content_block": [
                        {"block_type": 10000, "block_id": "blk_child_2", "parent_id": "blk_think_1", "content": {"text_block": {"text": "续写推理"}}},
                        {"block_type": 10082, "block_id": "blk_ask_1", "content": {"interaction_ask_block": {"questions": [{"title": "请确认目标语言？"}]}}}
                    ]
                }
            }),
        );
        assert_eq!(sc_next.thinking.as_deref(), Some("续写推理"));
        assert_eq!(sc_next.text.as_deref(), Some("请确认目标语言？"));

        // 未知事件绝不可把任意 JSON 的 "text" 字段当作助手正文输出
        let unknown = parse_sse_event("META_DEBUG", &json!({"text": "should not leak"}));
        assert!(unknown.text.is_none());
        assert!(unknown.thinking.is_none());

        // 错误码识别（含字符串错误码 & /data/error_code）与正常输出防护
        let auth =
            classify_doubao_error("db-1", 200, r#"{"error_code":"710012001","msg":"expired"}"#)
                .unwrap();
        assert_eq!(auth.kind, crate::error::UpstreamKind::Auth);
        let challenge = classify_doubao_error(
            "db-1",
            200,
            r#"{"data":{"error_code":"710022004","description":"verify"}}"#,
        )
        .unwrap();
        assert_eq!(challenge.kind, crate::error::UpstreamKind::RateLimit);
        let rl = classify_doubao_error("db-1", 200, r#"{"error_code":710022005,"msg":"too fast"}"#)
            .unwrap();
        assert_eq!(rl.kind, crate::error::UpstreamKind::RateLimit);
        // 含 patch_op / event / choices 的 200 正常响应绝不误判
        assert!(
            classify_doubao_error("db-1", 200, r#"{"code":710012001,"patch_op":[]}"#).is_none()
        );
        assert!(classify_doubao_error(
            "db-1",
            200,
            r#"{"code":710022004,"choices":[{"text":"ok"}]}"#
        )
        .is_none());
    }

    #[test]
    fn extract_account_identity_prioritizes_multi_sids_uid_and_falls_back_to_sid_hash() {
        assert_eq!(
            extract_account_identity("sessionid=s1; multi_sids=987654321%3Aabc; uid_tt=other")
                .as_deref(),
            Some("doubao:uid:987654321")
        );
        assert_eq!(
            extract_account_identity("multi_sids=11223344:xyz; sessionid=s2").as_deref(),
            Some("doubao:uid:11223344")
        );
        assert_eq!(
            extract_account_identity("uid_tt=u_abc_1; sessionid=s3").as_deref(),
            Some("doubao:uid:u_abc_1")
        );
        assert_eq!(
            extract_account_identity("passport_user_id=778899; sessionid=s4").as_deref(),
            Some("doubao:uid:778899")
        );
        // JSON 包装凭证也能正常提取
        assert_eq!(
            extract_account_identity(r#"{"cookie":"uid_tt_ss=u_ss_42; sessionid=s5"}"#).as_deref(),
            Some("doubao:uid:u_ss_42")
        );
        // 仅含 sessionid 时退回确定性 SHA-256 前 16 位
        let sid_id = extract_account_identity("sessionid=only_sid_token").unwrap();
        assert!(sid_id.starts_with("doubao:sid:"), "got: {sid_id}");
        assert_eq!(sid_id.len(), "doubao:sid:".len() + 16);
        assert_eq!(
            sid_id,
            extract_account_identity("Cookie: sessionid=only_sid_token").unwrap()
        );
        assert!(extract_account_identity("ttwid=anon_only").is_none());
    }

    #[test]
    fn build_browser_query_includes_verified_params_and_is_deterministic_per_cookie() {
        let cookie_a = "multi_sids=100001%3Atok; sessionid=sa; s_v_web_id=verify_custom_fp; msToken=ms_tok_123";
        let cookie_b = "multi_sids=200002%3Atok; sessionid=sb";

        let q_a1 = build_browser_query(Some("preference"), cookie_a);
        let q_a2 = build_browser_query(Some("preference"), cookie_a);
        let q_b = build_browser_query(Some("preference"), cookie_b);

        assert_eq!(q_a1, q_a2, "同账号 Cookie 必须生成确定性查询串");
        assert_ne!(q_a1, q_b, "不同账号 Cookie 必须派生独立设备标识");
        for expected in [
            "aid=497858",
            "real_aid=497858",
            "device_id=",
            "web_id=",
            "tea_uuid=",
            "fp=verify_custom_fp",
            "version_code=20800",
            "pc_version=3.45.7",
            "doubao_device_platform=web",
            "web_platform=browser",
            "language=zh",
            "region=CN",
            "tz_name=Asia%2FShanghai",
            "use-olympus-account=1",
            "web_tab_id=",
            "msToken=ms_tok_123",
        ] {
            assert!(q_a1.contains(expected), "missing `{expected}` in {q_a1}");
        }
        assert!(q_b.contains("fp=verify_"), "fallback fp missing in {q_b}");
        assert!(
            !q_b.contains("msToken="),
            "absent msToken should be omitted"
        );
    }

    async fn spawn_mock_doubao_server(
        passport_status: u16,
        passport_body: &'static str,
        pref_status: u16,
        pref_body: &'static str,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let handle = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.contains("/passport/account/info/v2/") {
                    (passport_status, passport_body)
                } else if first_line.contains("/samantha/user/preference/get") {
                    (pref_status, pref_body)
                } else {
                    (404, r#"{"error":"not found"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (origin, handle)
    }

    #[tokio::test]
    async fn probe_doubao_account_info_falls_back_from_error_16_and_handles_auth_and_unverified() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let cookie = "sessionid=live_sid_1; multi_sids=5566778899%3Aaaa; sid_tt=st1";

        // 1. Passport 返回 error_code: 16（该应用无权限）-> 回退 preference/get 返回 code: 0 -> Verified
        let (origin_ok, h1) = spawn_mock_doubao_server(
            200,
            r#"{"data":{"description":"该应用无权限","error_code":16},"message":"error"}"#,
            200,
            r#"{"code":0,"data":{"theme":"dark"}}"#,
        )
        .await;
        let probe_ok = probe_doubao_account_info(&client, &origin_ok, cookie).await;
        h1.abort();
        assert_eq!(
            probe_ok,
            DoubaoAccountProbe::Verified {
                user_id: Some("5566778899".into()),
                screen_name: None,
            }
        );

        // 2. Passport 返回 error_code: 13（未登录）-> 直接 Unauthenticated
        let (origin_13, h2) = spawn_mock_doubao_server(
            200,
            r#"{"data":{"description":"未登录","error_code":13},"message":"error"}"#,
            200,
            r#"{"code":0}"#,
        )
        .await;
        let probe_13 = probe_doubao_account_info(&client, &origin_13, cookie).await;
        h2.abort();
        assert!(
            matches!(probe_13, DoubaoAccountProbe::Unauthenticated(_)),
            "expected Unauthenticated for error_code=13, got {probe_13:?}"
        );

        // 3. Passport 返回 error_code: 16 -> preference/get 返回 code: 710012001 -> Unauthenticated
        let (origin_expired, h3) = spawn_mock_doubao_server(
            200,
            r#"{"data":{"description":"该应用无权限","error_code":16},"message":"error"}"#,
            200,
            r#"{"code":710012001,"msg":"登录已过期"}"#,
        )
        .await;
        let probe_expired = probe_doubao_account_info(&client, &origin_expired, cookie).await;
        h3.abort();
        assert!(
            matches!(probe_expired, DoubaoAccountProbe::Unauthenticated(_)),
            "expected Unauthenticated for code=710012001, got {probe_expired:?}"
        );

        // 4. 非鉴权 502 -> Unverified，但 complete_webview_cookie_login_with_origin 仍成功落库！
        let (origin_502, h4) = spawn_mock_doubao_server(
            200,
            r#"{"data":{"description":"该应用无权限","error_code":16},"message":"error"}"#,
            502,
            "Bad Gateway",
        )
        .await;
        let db = Db::open_in_memory().unwrap();
        let secrets: Arc<dyn SecretStore> = Arc::new(aetherhub_store::MemorySecrets::new());
        let saved = complete_webview_cookie_login_with_origin(
            &db,
            &secrets,
            &origin_502,
            cookie,
            None,
            None,
            true,
        )
        .await
        .expect("Unverified with valid sessionid must still save");
        h4.abort();
        assert!(!saved.verified);
        assert_eq!(saved.name, "豆包-u778899");
        let list = key_providers::list(&db).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, saved.provider_id);
        let policy: crate::priority::RoutingPolicy = aetherhub_store::settings::get_or(
            &db,
            crate::service::SETTING_ROUTING_POLICY,
            crate::priority::RoutingPolicy::default(),
        );
        let pin = policy
            .account_machine_pins
            .get(&saved.name.to_ascii_lowercase())
            .expect("auto_pin_machine_id must pin a 64-char hex device fingerprint");
        assert_eq!(pin.len(), 64);
    }

    #[test]
    fn multi_account_save_and_local_import_never_overwrite_different_accounts_or_platforms() {
        let db = Db::open_in_memory().unwrap();
        let secrets = aetherhub_store::MemorySecrets::new();

        // 预置一个非豆包平台同名账号，验证绝不会被豆包覆盖
        let other_plat = key_providers::save(
            &db,
            &secrets,
            KeyProviderInput {
                id: None,
                name: "工作号".into(),
                website: Some("https://api.openai.com".into()),
                base_url: "https://api.openai.com/v1".into(),
                api_format: ApiFormat::OpenaiChat,
                auth_field: AuthField::AuthToken,
                api_key: Some("sk-other-platform".into()),
                models: vec!["gpt-4o".into()],
                enabled: Some(true),
            },
        )
        .unwrap();

        // 豆包账号 1 请求同名「工作号」-> 自动消歧为「工作号-2」，绝不覆写 OpenAI 账号
        let (acc1, _) = save_doubao_login_provider(
            &db,
            &secrets,
            Some("工作号".into()),
            "豆包扫码",
            None,
            "sessionid=sid_1; multi_sids=10001%3Aaa".into(),
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(acc1.name, "工作号-2");
        assert_ne!(acc1.id, other_plat.id);

        // 豆包账号 2（不同 UID）请求同名「工作号-2」-> 自动消歧为「工作号-2-2」，绝不覆写账号 1
        let (acc2, _) = save_doubao_login_provider(
            &db,
            &secrets,
            Some("工作号-2".into()),
            "豆包扫码",
            None,
            "sessionid=sid_2; multi_sids=20002%3Abb".into(),
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(acc2.name, "工作号-2-2");
        assert_ne!(acc2.id, acc1.id);

        // 豆包账号 1 再次登录（同 UID 10001）-> 原地更新 acc1，不新增行
        let (acc1_updated, _) = save_doubao_login_provider(
            &db,
            &secrets,
            None,
            "豆包扫码",
            None,
            "sessionid=sid_1_refreshed; multi_sids=10001%3Anew".into(),
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(acc1_updated.id, acc1.id);
        assert_eq!(acc1_updated.name, acc1.name);

        // 本机桌面端导入：先账号 A，再切换为账号 B -> 创建两行，绝不覆盖账号 A
        let local_a = upsert_local_doubao_with_cookie(
            &db,
            &secrets,
            "sessionid=local_a; multi_sids=30003000%3Aaa".into(),
        )
        .unwrap();
        assert_eq!(local_a.name, LOCAL_DESKTOP_PROVIDER_NAME);

        let local_b = upsert_local_doubao_with_cookie(
            &db,
            &secrets,
            "sessionid=local_b; multi_sids=40004000%3Abb".into(),
        )
        .unwrap();
        assert_ne!(local_b.id, local_a.id);
        assert_eq!(
            local_b.name,
            format!("{LOCAL_DESKTOP_PROVIDER_NAME}-u004000")
        );

        // 再次导入账号 A（新 sessionid，同 UID 30003000）-> 原地更新 local_a
        let local_a_again = upsert_local_doubao_with_cookie(
            &db,
            &secrets,
            "sessionid=local_a_new; multi_sids=30003000%3Anew".into(),
        )
        .unwrap();
        assert_eq!(local_a_again.id, local_a.id);
        assert_eq!(local_a_again.name, LOCAL_DESKTOP_PROVIDER_NAME);
    }

    #[test]
    fn stateful_sse_parser_routes_cot_reconciles_snapshots_filters_placeholders_and_handles_errors()
    {
        let mut st = DoubaoSseState::new();

        // 1. SSE_ACK extracts conversation_id
        let ack = parse_sse_event_with_state(
            &mut st,
            "SSE_ACK",
            &json!({"ack_client_meta": {"conversation_id": "conv_998877"}}),
        );
        assert_eq!(ack.conversation_id.as_deref(), Some("conv_998877"));
        assert!(!ack.finished);

        // 2. Placeholder thinking titles are filtered, real title emitted once (deduplicated)
        for placeholder in ["思考中", "正在思考", "已完成思考", "深度思考中", "思考完成"]
        {
            let p = parse_sse_event_with_state(
                &mut st,
                "STREAM_CHUNK",
                &json!({
                    "patch_op": [{
                        "patch_value": {
                            "content_block": [
                                {"block_type": 10040, "block_id": "cot_1", "content": {"thinking_block": {"streaming_title": placeholder}}}
                            ]
                        }
                    }]
                }),
            );
            assert!(
                p.thinking.is_none(),
                "placeholder `{placeholder}` must be filtered"
            );
        }
        let real_title_1 = parse_sse_event_with_state(
            &mut st,
            "STREAM_CHUNK",
            &json!({
                "patch_op": [{
                    "patch_value": {
                        "content_block": [
                            {"block_type": 10040, "block_id": "cot_1", "content": {"thinking_block": {"finish_title": "拆解用户需求"}}}
                        ]
                    }
                }]
            }),
        );
        assert_eq!(real_title_1.thinking.as_deref(), Some("拆解用户需求"));
        let real_title_dup = parse_sse_event_with_state(
            &mut st,
            "STREAM_CHUNK",
            &json!({
                "patch_op": [{
                    "patch_value": {
                        "content_block": [
                            {"block_type": 10040, "block_id": "cot_1", "content": {"thinking_block": {"finish_title": "拆解用户需求"}}}
                        ]
                    }
                }]
            }),
        );
        assert!(
            real_title_dup.thinking.is_none(),
            "duplicate title must be skipped"
        );

        // 3. CHUNK_DELTA without _thinking routes to thinking via block_id & active_target (zero CoT leak!)
        let open_cot_child = parse_sse_event_with_state(
            &mut st,
            "STREAM_CHUNK",
            &json!({
                "patch_op": [{
                    "patch_type": 0,
                    "patch_value": {
                        "content_block": [
                            {"block_type": 10000, "block_id": "cot_text_1", "parent_id": "cot_1", "content": {"text_block": {"text": "先分析"}}}
                        ]
                    }
                }]
            }),
        );
        assert_eq!(open_cot_child.thinking.as_deref(), Some("先分析"));
        assert!(open_cot_child.text.is_none());

        // id-addressed CHUNK_DELTA without _thinking -> must route to thinking
        let delta_by_id = parse_sse_event_with_state(
            &mut st,
            "CHUNK_DELTA",
            &json!({"id": "cot_text_1", "text": "第一步"}),
        );
        assert_eq!(delta_by_id.thinking.as_deref(), Some("第一步"));
        assert!(
            delta_by_id.text.is_none(),
            "CoT must never leak into assistant text"
        );

        // id-less CHUNK_DELTA while active_target == Thinking -> must route to thinking
        let delta_active =
            parse_sse_event_with_state(&mut st, "CHUNK_DELTA", &json!({"text": "第二步"}));
        assert_eq!(delta_active.thinking.as_deref(), Some("第二步"));
        assert!(delta_active.text.is_none());

        // 4. Cumulative STREAM_CHUNK replace computes suffix diff (zero duplication!)
        let ans_1 = parse_sse_event_with_state(
            &mut st,
            "STREAM_CHUNK",
            &json!({
                "patch_op": [{
                    "patch_type": 0,
                    "patch_value": {
                        "content_block": [
                            {"block_type": 10000, "block_id": "ans_1", "parent_id": "", "content": {"text_block": {"text": "你好"}}}
                        ]
                    }
                }]
            }),
        );
        assert_eq!(ans_1.text.as_deref(), Some("你好"));
        assert!(ans_1.thinking.is_none());

        let ans_2 = parse_sse_event_with_state(
            &mut st,
            "STREAM_CHUNK",
            &json!({
                "patch_op": [{
                    "patch_type": 2,
                    "patch_value": {
                        "content_block": [
                            {"block_type": 10000, "block_id": "ans_1", "parent_id": "", "content": {"text_block": {"text": "你好，世界"}}}
                        ]
                    }
                }]
            }),
        );
        assert_eq!(ans_2.text.as_deref(), Some("，世界"));

        // Re-sending identical cumulative snapshot emits nothing
        let ans_dup = parse_sse_event_with_state(
            &mut st,
            "STREAM_CHUNK",
            &json!({
                "patch_op": [{
                    "patch_type": 0,
                    "patch_value": {
                        "content_block": [
                            {"block_type": 10000, "block_id": "ans_1", "parent_id": "", "content": {"text_block": {"text": "你好，世界"}}}
                        ]
                    }
                }]
            }),
        );
        assert!(ans_dup.text.is_none());

        // patch_type == 1 appends cleanly
        let ans_3 = parse_sse_event_with_state(
            &mut st,
            "STREAM_CHUNK",
            &json!({
                "patch_op": [{
                    "patch_type": 1,
                    "patch_value": {
                        "content_block": [
                            {"block_type": 10000, "block_id": "ans_1", "parent_id": "", "content": {"text_block": {"text": "！"}}}
                        ]
                    }
                }]
            }),
        );
        assert_eq!(ans_3.text.as_deref(), Some("！"));

        // 5. block_type == 10082 clarifying question sets finished == true immediately
        let ask = parse_sse_event_with_state(
            &mut st,
            "STREAM_MSG_NOTIFY",
            &json!({
                "content": {
                    "content_block": [
                        {"block_type": 10082, "block_id": "ask_1", "content": {"interaction_ask_block": {"questions": [{"title": "您想用哪种语言？"}]}}}
                    ]
                }
            }),
        );
        assert!(
            ask.finished,
            "10082 clarifying question must set finished=true"
        );
        assert_eq!(ask.text.as_deref(), Some("您想用哪种语言？"));

        // 6. STREAM_ERROR populates error_code & error_msg
        let serr = parse_sse_event_with_state(
            &mut st,
            "STREAM_ERROR",
            &json!({"error_code": 710022004, "error_msg": "rate limited"}),
        );
        assert_eq!(serr.error_code, Some(710022004));
        assert_eq!(serr.error_msg.as_deref(), Some("rate limited"));

        // 7. STREAM_MSG_NOTIFY with expose_reason == agent_err_real_answer sets error & suppresses placeholder answer
        let agent_err = parse_sse_event_with_state(
            &mut st,
            "STREAM_MSG_NOTIFY",
            &json!({
                "content": {
                    "ext": {"expose_reason": "agent_err_real_answer"},
                    "content_block": [
                        {"block_type": 10000, "block_id": "err_blk", "content": {"text_block": {"text": "出了点问题，请稍后重试。"}}}
                    ]
                }
            }),
        );
        assert_eq!(agent_err.error_code, Some(710010702));
        assert_eq!(
            agent_err.error_msg.as_deref(),
            Some("豆包工作模式任务运行时异常，请重试")
        );
        assert!(
            agent_err.text.is_none(),
            "placeholder error text must NOT be emitted as valid assistant text"
        );
    }

    #[test]
    fn classify_doubao_error_distinguishes_invalid_param_quota_412_and_moderation() {
        // 710020202 -> BadRequest (400), NEVER RateLimit!
        let bad_param = classify_doubao_error(
            "db-1",
            200,
            r#"{"error_code":710020202,"error_msg":"common invalid param"}"#,
        )
        .unwrap();
        assert_eq!(bad_param.kind, crate::error::UpstreamKind::BadRequest);
        assert_eq!(bad_param.status, 400);
        assert!(bad_param.message.contains("common invalid param"));

        // Quota exhaustion -> Quota (402)
        for body in [
            r#"{"code":710099001,"error_msg":"今日额度已用完"}"#,
            r#"{"code":710099002,"data":{"error_msg":"积分不足，请升级会员"}}"#,
            r#"{"code":710099003,"msg":"quota exhausted"}"#,
        ] {
            let q = classify_doubao_error("db-1", 200, body).unwrap();
            assert_eq!(q.kind, crate::error::UpstreamKind::Quota, "body={body}");
            assert_eq!(q.status, 402);
        }

        // HTTP 412 with non-JSON body -> RateLimit (WebGuard challenge)
        let wg = classify_doubao_error("db-1", 412, "<html>blocked</html>").unwrap();
        assert_eq!(wg.kind, crate::error::UpstreamKind::RateLimit);

        // Content moderation -> BadRequest (400)
        let mod_err = classify_doubao_error(
            "db-1",
            200,
            r#"{"error_code":710022004,"error_msg":"内容涉嫌违反使用规范"}"#,
        )
        .unwrap();
        assert_eq!(mod_err.kind, crate::error::UpstreamKind::BadRequest);
        assert_eq!(mod_err.status, 400);

        // Guard normal HTTP 200 SSE frames (ack_client_meta / end_type)
        assert!(classify_doubao_error(
            "db-1",
            200,
            r#"{"code":1,"ack_client_meta":{"conversation_id":"c1"}}"#
        )
        .is_none());
        assert!(classify_doubao_error("db-1", 200, r#"{"code":1,"end_type":1}"#).is_none());
    }

    #[test]
    fn format_prompt_for_doubao_drops_old_middle_turns_keeping_system_and_latest_user() {
        let sys = "你是一位严谨的架构师。";
        let turns = vec![
            (
                "user".to_string(),
                format!("第一轮提问：{}", "A".repeat(400)),
            ),
            (
                "assistant".to_string(),
                format!("第一轮回答：{}", "B".repeat(400)),
            ),
            (
                "user".to_string(),
                format!("第二轮提问：{}", "C".repeat(400)),
            ),
            (
                "assistant".to_string(),
                format!("第二轮回答：{}", "D".repeat(400)),
            ),
            (
                "user".to_string(),
                "最新问题：请给出最终修复方案".to_string(),
            ),
        ];
        let capped = format_prompt_for_doubao(Some(sys), &turns, 600);
        assert!(
            capped.len() <= 600,
            "capped length {} exceeded 600",
            capped.len()
        );
        assert!(
            capped.contains(sys),
            "system prompt must be preserved: {capped}"
        );
        assert!(
            capped.contains("最新问题：请给出最终修复方案"),
            "latest user message must be preserved: {capped}"
        );
        assert!(
            !capped.contains("第一轮提问"),
            "oldest middle turn should have been dropped: {capped}"
        );

        // Default budget (max_bytes = 0) caps under 235,000 bytes
        let huge_turns = vec![
            ("user".to_string(), "X".repeat(180_000)),
            ("assistant".to_string(), "Y".repeat(180_000)),
            ("user".to_string(), "FINAL_USER_QUESTION_MARKER".to_string()),
        ];
        let capped_default = format_prompt_for_doubao(Some("SYS_KEEP"), &huge_turns, 0);
        assert!(capped_default.len() <= DEFAULT_DOUBAO_MAX_PROMPT_BYTES);
        assert!(capped_default.contains("SYS_KEEP"));
        assert!(capped_default.contains("FINAL_USER_QUESTION_MARKER"));
    }

    #[test]
    fn headers_json_cookie_catalog_upgrade_filter_aliases_conv_cache_and_work_body() {
        // 1. build_headers handles JSON-wrapped cookies and adds full browser headers
        let h =
            build_headers(r#"{"cookie":"Cookie: sessionid=s_json; passport_csrf_token=tok_1"}"#);
        assert_eq!(
            h[0],
            (
                "Cookie".into(),
                "sessionid=s_json; passport_csrf_token=tok_1".into()
            )
        );
        for required in [
            "Accept-Language",
            "last-event-id",
            "sec-ch-ua",
            "sec-ch-ua-mobile",
            "sec-ch-ua-platform",
            "sec-fetch-dest",
            "sec-fetch-mode",
            "sec-fetch-site",
            "x-tt-passport-csrf-token",
        ] {
            assert!(
                h.iter().any(|(k, _)| k == required),
                "missing header `{required}`"
            );
        }
        assert_eq!(
            normalize_cookie_header_pub(r#"{"auth":{"cookie":"sessionid=abc"}}"#),
            "sessionid=abc"
        );

        // 2. need_upgrade filtering & conversation_mode_list & total_window_size == "256000"
        let brief = json!({
            "code": 0,
            "data": {
                "entry_list": [{
                    "action_bar_key": "coco_deep_thinking",
                    "active_switch_conf": {
                        "menu_conf_v2": {
                            "model_list": {
                                "item_list": [
                                    {
                                        "model_item_key": "5",
                                        "name": "豆包 2.1 Pro",
                                        "conversation_mode_list": ["office"]
                                    },
                                    {
                                        "model_item_key": "paid-vip-only",
                                        "name": "VIP 专属",
                                        "subscribe_config": { "need_upgrade": true }
                                    },
                                    {
                                        "model_item_key": "chat-only-model",
                                        "name": "纯对话模型",
                                        "conversation_mode_list": ["chat"]
                                    }
                                ]
                            }
                        }
                    }
                }]
            }
        });
        let parsed = parse_brief_list_models(&brief);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].model_item_key, "5");
        assert_eq!(parsed[0].total_window_size.as_deref(), Some("256000"));
        assert!(!parsed.iter().any(|m| m.model_item_key == "paid-vip-only"));
        assert_eq!(parsed[1].model_item_key, "chat-only-model");
        assert_eq!(parsed[1].agent_mode, 2);

        // 3. Legacy aliases map cleanly
        assert_eq!(resolve_model_key("doubao-seed-2.0-pro"), "5");
        assert_eq!(resolve_model_key("doubao-seed-2.0-lite"), "seed-lite-7b");
        assert_eq!(resolve_model_key("doubao"), "5");
        assert_eq!(
            resolve_model_spec("doubao-2.1-pro")
                .total_window_size
                .as_deref(),
            Some("256000")
        );

        // 4. Conversation reuse cache + encode_chat_body_with_options + work-mode body
        clear_conversation_id("doubao:acc-test", "doubao-2.1-pro");
        assert!(cached_conversation_id("doubao:acc-test", "doubao-2.1-pro").is_none());
        record_conversation_id("doubao:acc-test", "doubao-2.1-pro", "conv_reuse_1");
        assert_eq!(
            cached_conversation_id("doubao:acc-test", "5").as_deref(),
            Some("conv_reuse_1")
        );
        let work_body = encode_chat_body_with_options(
            "doubao-2.1-pro",
            "测试工作模式",
            Some("conv_reuse_1"),
            Some("low"),
            false,
        );
        assert_eq!(work_body["client_meta"]["conversation_id"], "conv_reuse_1");
        assert_eq!(work_body["option"]["need_create_conversation"], false);
        assert_eq!(work_body["option"]["model_config"]["reasoning_effort"], 3);
        assert_eq!(
            work_body["option"]["aggregate_params"]["conversation_mode"],
            "2"
        );
        assert!(work_body["option"]["general_task_param"]["agent_task_param"].is_object());
        assert!(work_body["ext"]["general_task_param"].is_string());
        assert!(work_body["option"]["conversation_init_ext"]["agent_task_param"].is_string());
        assert!(work_body["option"]["recovery_option"]["is_recovery"] == false);
        assert_eq!(work_body["ext"]["sub_conv_firstmet_type"], "1");
        assert_eq!(work_body["ext"]["commerce_credit_config_enable"], "0");

        // Plain chat mode (doubao-fast) has aggregate_params.conversation_mode == ""
        let fast_body = encode_chat_body_with_options("doubao-fast", "hi", None, None, false);
        assert_eq!(fast_body["option"]["need_create_conversation"], true);
        assert_eq!(
            fast_body["option"]["aggregate_params"]["conversation_mode"],
            ""
        );

        // thinking_disabled sets need_deep_think = 0
        let no_think = encode_chat_body_with_options("doubao-2.1-pro", "hi", None, None, true);
        assert_eq!(no_think["option"]["need_deep_think"], 0);
        assert_eq!(no_think["ext"]["use_deep_think"], "0");

        clear_conversation_id("doubao:acc-test", "doubao-2.1-pro");
        assert!(cached_conversation_id("doubao:acc-test", "doubao-2.1-pro").is_none());

        // 5. Unified completion_url_for_account matches build_browser_query
        let cookie = "sessionid=abc; s_v_web_id=verify_123; msToken=tok_ms";
        let q = build_browser_query(Some("doubao:acct-42"), cookie);
        let url = completion_url_for_account(
            "https://www.doubao.com/chat/completion",
            Some("doubao:acct-42"),
            cookie,
        );
        assert_eq!(url, format!("https://www.doubao.com/chat/completion?{q}"));
    }

    #[tokio::test]
    async fn fetch_live_model_catalog_surfaces_auth_error_instead_of_seed_models() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let origin = format!("http://127.0.0.1:{}", addr.port());
        let handle = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.contains("brief_list") {
                    (200, r#"{"code":710012001,"msg":"登录已过期"}"#)
                } else {
                    (200, "<html>no models</html>")
                };
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let res = fetch_live_model_catalog_with_origin(&origin, "sessionid=expired", None).await;
        handle.abort();
        assert!(
            res.is_err(),
            "explicit auth error from brief_list with 0 /chat/ models must return Err, got {res:?}"
        );
    }

    #[test]
    fn doubao_10082_finish_active_target_migration_710020202_and_ms_token() {
        // 1. 710020202 带 "session" / "过期" 文案时仍必须归类为 BadRequest 而非 Auth
        let e71 = classify_doubao_error(
            "db-1",
            200,
            r#"{"code":710020202,"msg":"session expired or prompt too long"}"#,
        )
        .unwrap();
        assert_eq!(e71.kind, crate::error::UpstreamKind::BadRequest);

        // 2. 10082 未完成分片 (is_finish=false) 不得提前置 finished=true
        let mut st = DoubaoSseState::new();
        let partial_10082 = json!({
            "patch_op": [{
                "patch_object": 1,
                "patch_type": 1,
                "patch_value": {
                    "content_block": [{
                        "block_type": 10082,
                        "block_id": "ask_s1",
                        "is_finish": false,
                        "content": {"interaction_ask_block": {"questions": []}}
                    }]
                }
            }]
        });
        let p1 = st.parse_event("STREAM_CHUNK", &partial_10082);
        assert!(!p1.finished);

        // 3. 10040 思考块 is_finish=true 后清除 active_target，后续无 block_id CHUNK_DELTA 归正文
        let mut st2 = DoubaoSseState::new();
        let think_done = json!({
            "patch_op": [{
                "patch_object": 1,
                "patch_type": 1,
                "patch_value": {
                    "content_block": [{
                        "block_type": 10040,
                        "block_id": "t1",
                        "is_finish": false,
                        "content": {"thinking_block": {"text": "hmm"}}
                    }]
                }
            }]
        });
        let _ = st2.parse_event("STREAM_CHUNK", &think_done);
        assert_eq!(st2.active_target, Some(DoubaoBlockKind::Thinking));
        let think_fin = json!({
            "patch_op": [{
                "patch_object": 1,
                "patch_type": 1,
                "patch_value": {
                    "content_block": [{
                        "block_type": 10040,
                        "block_id": "t1",
                        "is_finish": true,
                        "content": {"thinking_block": {"text": "hmm"}}
                    }]
                }
            }]
        });
        let _ = st2.parse_event("STREAM_CHUNK", &think_fin);
        assert_eq!(st2.active_target, None);
        let delta_text = st2.parse_event("CHUNK_DELTA", &json!({"text": "hello"}));
        assert_eq!(delta_text.text.as_deref(), Some("hello"));
        assert!(delta_text.thinking.is_none());

        // 4. default:* emitted 迁移到新 message_id，避免 FULL_MSG_NOTIFY 重复输出
        let mut st3 = DoubaoSseState::new();
        let _ = st3.parse_event("CHUNK_DELTA", &json!({"block_id": "b1", "text": "hello"}));
        let full = json!({
            "message_id": "msg_99",
            "message": {
                "content_block": [{
                    "block_type": 10000,
                    "block_id": "b1",
                    "content": {"text_block": {"text": "hello world"}}
                }]
            }
        });
        let p_full = st3.parse_event("FULL_MSG_NOTIFY", &full);
        assert_eq!(p_full.text.as_deref(), Some(" world"));

        // 5. capture_set_cookies 捕获 x-ms-token
        let mut hdrs = reqwest::header::HeaderMap::new();
        hdrs.insert(
            reqwest::header::HeaderName::from_static("x-ms-token"),
            reqwest::header::HeaderValue::from_static("ms_xyz_99"),
        );
        let mut captured = Vec::new();
        capture_set_cookies(&hdrs, &mut captured);
        assert!(captured.iter().any(|c| c == "msToken=ms_xyz_99"));
    }
}
