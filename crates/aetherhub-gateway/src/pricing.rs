//! 权威微美元（micro-USD，`1 USD = 1_000_000 micros`）模型计费引擎。
//!
//! 嵌入桌面端同一份 `pricing-catalog.json`（LiteLLM 官方定价快照，进程内只经 `LazyLock`
//! 解析一次），并在最上层叠放精选主力模型价目表与长上下文（>200k tokens 2x）阶梯规则，
//! 让网关服务端记账、子密钥（Sub-Key）配额扣减与对账单完全在 Rust 内闭环结算。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::LazyLock;

/// 1 美元 = 1,000,000 微美元（micros）。
pub const MICROS_PER_USD: i64 = 1_000_000;
/// 默认倍率基点：`10_000 bps = 1.00x`。
pub const DEFAULT_MULTIPLIER_BPS: u32 = 10_000;

const RAW_CATALOG_JSON: &str =
    include_str!("../../../apps/desktop/src/gateway/pricing-catalog.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingMode {
    Token,
    PerRequest,
    Image,
    Video,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LongContextTier {
    pub threshold_tokens: u64,
    #[serde(default)]
    pub input_usd_per_mtok: Option<f64>,
    #[serde(default)]
    pub output_usd_per_mtok: Option<f64>,
    #[serde(default)]
    pub cache_read_usd_per_mtok: Option<f64>,
    #[serde(default)]
    pub cache_write_usd_per_mtok: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PriceCard {
    pub id: String,
    pub mode: BillingMode,
    #[serde(default)]
    pub input_usd_per_mtok: Option<f64>,
    #[serde(default)]
    pub output_usd_per_mtok: Option<f64>,
    #[serde(default)]
    pub cache_read_usd_per_mtok: Option<f64>,
    #[serde(default)]
    pub cache_write_usd_per_mtok: Option<f64>,
    #[serde(default)]
    pub usd_per_image: Option<HashMap<String, f64>>,
    #[serde(default)]
    pub usd_per_second: Option<HashMap<String, f64>>,
    #[serde(default)]
    pub usd_per_request: Option<f64>,
    #[serde(default)]
    pub long_context_tiers: Vec<LongContextTier>,
    #[serde(default)]
    pub estimated: bool,
}

#[derive(Deserialize)]
struct RawCatalogFile {
    #[serde(default)]
    cards: HashMap<String, PriceCard>,
}

struct PricingIndex {
    curated: Vec<PriceCard>,
    by_exact: HashMap<String, PriceCard>,
    by_bare: HashMap<String, PriceCard>,
    /// 按 bare 名长度降序排，做确定性的最长前缀匹配。
    bare_prefixes: Vec<(String, PriceCard)>,
}

fn token_card(
    id: &str,
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    long_200k_2x: bool,
) -> PriceCard {
    let long_context_tiers = if long_200k_2x {
        vec![LongContextTier {
            threshold_tokens: 200_000,
            input_usd_per_mtok: Some(input * 2.0),
            output_usd_per_mtok: Some(output * 2.0),
            cache_read_usd_per_mtok: Some(cache_read * 2.0),
            cache_write_usd_per_mtok: Some(cache_write * 2.0),
        }]
    } else {
        Vec::new()
    };
    PriceCard {
        id: id.to_string(),
        mode: BillingMode::Token,
        input_usd_per_mtok: Some(input),
        output_usd_per_mtok: Some(output),
        cache_read_usd_per_mtok: Some(cache_read),
        cache_write_usd_per_mtok: Some(cache_write),
        usd_per_image: None,
        usd_per_second: None,
        usd_per_request: None,
        long_context_tiers,
        estimated: false,
    }
}

fn image_card(id: &str, rates: &[(&str, f64)]) -> PriceCard {
    let map = rates.iter().map(|(k, v)| ((*k).to_string(), *v)).collect();
    PriceCard {
        id: id.to_string(),
        mode: BillingMode::Image,
        input_usd_per_mtok: None,
        output_usd_per_mtok: None,
        cache_read_usd_per_mtok: None,
        cache_write_usd_per_mtok: None,
        usd_per_image: Some(map),
        usd_per_second: None,
        usd_per_request: None,
        long_context_tiers: Vec::new(),
        estimated: false,
    }
}

fn video_card(id: &str, rates: &[(&str, f64)]) -> PriceCard {
    let map = rates.iter().map(|(k, v)| ((*k).to_string(), *v)).collect();
    PriceCard {
        id: id.to_string(),
        mode: BillingMode::Video,
        input_usd_per_mtok: None,
        output_usd_per_mtok: None,
        cache_read_usd_per_mtok: None,
        cache_write_usd_per_mtok: None,
        usd_per_image: None,
        usd_per_second: Some(map),
        usd_per_request: None,
        long_context_tiers: Vec::new(),
        estimated: false,
    }
}

fn fallback_chat_card() -> PriceCard {
    let mut c = token_card("*", 1.25, 10.0, 0.3, 1.25, false);
    c.estimated = true;
    c
}

fn fallback_image_card() -> PriceCard {
    let mut c = image_card("*", &[("default", 0.04)]);
    c.estimated = true;
    c
}

fn fallback_video_card() -> PriceCard {
    let mut c = video_card("*", &[("default", 0.05)]);
    c.estimated = true;
    c
}

fn curated_cards() -> Vec<PriceCard> {
    let mut auto = token_card("auto", 1.25, 10.0, 0.3, 1.25, false);
    auto.estimated = true;

    vec![
        // ── Anthropic Claude（含 >200k 2x 阶梯）──
        token_card("claude-opus-5-5", 15.0, 75.0, 1.5, 18.75, true),
        token_card("claude-sonnet-5-5", 3.0, 15.0, 0.3, 3.75, true),
        token_card("claude-opus-5", 15.0, 75.0, 1.5, 18.75, true),
        token_card("claude-fable-5-1", 15.0, 75.0, 1.5, 18.75, true),
        token_card("claude-fable-5", 15.0, 75.0, 1.5, 18.75, true),
        token_card("claude-mythos-5", 10.0, 50.0, 1.0, 12.5, true),
        token_card("claude-sonnet-5", 3.0, 15.0, 0.3, 3.75, true),
        token_card("claude-sonnet-4-6", 3.0, 15.0, 0.3, 3.75, true),
        token_card("claude-haiku-4-5", 0.8, 4.0, 0.08, 1.0, false),
        token_card("claude-3-7-sonnet", 3.0, 15.0, 0.3, 3.75, true),
        token_card("claude-3.7-sonnet", 3.0, 15.0, 0.3, 3.75, true),
        token_card("claude-3-5-sonnet", 3.0, 15.0, 0.3, 3.75, true),
        token_card("claude-3.5-sonnet", 3.0, 15.0, 0.3, 3.75, true),
        token_card("claude-4.6-sonnet", 3.0, 15.0, 0.3, 3.75, true),
        token_card("claude-4.5-sonnet", 3.0, 15.0, 0.3, 3.75, true),
        token_card("claude-4-sonnet", 3.0, 15.0, 0.3, 3.75, true),
        token_card("claude-3-5-haiku", 0.8, 4.0, 0.08, 1.0, false),
        token_card("claude-3.5-haiku", 0.8, 4.0, 0.08, 1.0, false),
        token_card("claude-3-haiku", 0.25, 1.25, 0.025, 0.3125, false),
        token_card("claude-3-opus", 15.0, 75.0, 1.5, 18.75, true),
        token_card("claude-4.6-opus", 15.0, 75.0, 1.5, 18.75, true),
        token_card("claude-4.5-opus", 15.0, 75.0, 1.5, 18.75, true),
        // ── OpenAI ──
        token_card("gpt-6.2-sol", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-6.2-astra", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-6.2", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-6.1-sol", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-6.1-terra", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-6.1-luna", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-6.1", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-6-astra", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-6-sol", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-6-luna", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-6", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-5.6-sol", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-5.6-terra", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-5.6-luna", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-5.6", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-5.4-mini", 0.25, 1.5, 0.125, 0.25, false),
        token_card("gpt-5.4", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-4o-mini", 0.15, 0.6, 0.075, 0.15, false),
        token_card("gpt-4o", 2.5, 10.0, 1.25, 2.5, false),
        token_card("gpt-4.1-mini", 0.15, 0.6, 0.075, 0.15, false),
        token_card("gpt-4.1", 2.5, 10.0, 1.25, 2.5, false),
        token_card("gpt-5-codex-mini", 0.25, 1.5, 0.125, 0.25, false),
        token_card("gpt-5-codex", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-5-mini", 0.25, 1.5, 0.125, 0.25, false),
        token_card("gpt-5.5", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-5.3", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-5.2", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-5.1", 1.25, 10.0, 0.625, 1.25, false),
        token_card("gpt-5", 1.25, 10.0, 0.625, 1.25, false),
        token_card("o1-mini", 1.1, 4.4, 0.55, 1.1, false),
        token_card("o1", 15.0, 60.0, 7.5, 15.0, false),
        token_card("o3-mini", 1.1, 4.4, 0.55, 1.1, false),
        token_card("o3", 15.0, 60.0, 7.5, 15.0, false),
        token_card("gpt-oss-120b-medium", 0.3, 1.2, 0.075, 0.3, false),
        token_card("chatgpt-4o", 2.5, 10.0, 1.25, 2.5, false),
        // ── Google Gemini & Antigravity ──
        token_card("gemini-4-neon", 1.25, 10.0, 0.3125, 1.25, true),
        token_card("gemini-4-carbon-thinking", 1.25, 10.0, 0.3125, 1.25, true),
        token_card("gemini-4-carbon", 1.25, 10.0, 0.3125, 1.25, true),
        token_card("gemini-4-argon-thinking", 1.25, 5.0, 0.3125, 1.25, true),
        token_card("gemini-4-argon", 1.25, 5.0, 0.3125, 1.25, true),
        token_card("gemini-4-hydrogen", 0.5, 3.0, 0.125, 0.5, true),
        token_card("gemini-3.8-flash-high", 0.15, 0.6, 0.0375, 0.15, false),
        token_card("gemini-3.8-flash-medium", 0.15, 0.6, 0.0375, 0.15, false),
        token_card("gemini-3.8-flash-low", 0.15, 0.6, 0.0375, 0.15, false),
        token_card("gemini-3.8-flash-tiered", 0.15, 0.6, 0.0375, 0.15, false),
        token_card("gemini-3.8-flash", 0.15, 0.6, 0.0375, 0.15, false),
        token_card("gemini-3.1-flash-lite", 0.075, 0.3, 0.01875, 0.075, false),
        image_card("gemini-3.1-flash-image", &[("default", 0.03)]),
        token_card("gemini-2.5-flash", 0.1, 0.4, 0.025, 0.1, false),
        token_card("gemini-2.5-pro", 1.25, 5.0, 0.3125, 1.25, true),
        token_card("gemini-2.0-flash", 0.1, 0.4, 0.025, 0.1, false),
        token_card("gemini-3.7-flash", 0.1, 0.4, 0.025, 0.1, false),
        token_card("gemini-3", 1.25, 10.0, 0.3125, 1.25, true),
        token_card("gemini-1.5-pro", 1.25, 5.0, 0.3125, 1.25, true),
        token_card("gemini-1.5-flash", 0.075, 0.3, 0.01875, 0.075, false),
        // ── xAI Grok ──
        token_card("grok-4.7-build-fast", 1.0, 5.0, 0.25, 1.0, true),
        token_card("grok-4.7-fast", 1.0, 5.0, 0.25, 1.0, true),
        token_card("grok-4.7", 3.0, 15.0, 0.75, 3.0, true),
        token_card("grok-4.6", 3.0, 15.0, 0.75, 3.0, true),
        token_card("grok-4.5", 3.0, 15.0, 0.75, 3.0, true),
        token_card("grok-4-fast", 1.0, 5.0, 0.25, 1.0, true),
        token_card("grok-code", 3.0, 15.0, 0.75, 3.0, true),
        token_card("grok-4", 3.0, 15.0, 0.75, 3.0, true),
        token_card("grok-3-mini", 0.3, 1.5, 0.075, 0.3, false),
        token_card("grok-3", 3.0, 15.0, 0.75, 3.0, false),
        token_card("grok-2", 2.0, 10.0, 0.5, 2.0, false),
        // ── DeepSeek ──
        token_card("deepseek-v4-pro", 1.32, 3.96, 0.044, 1.32, false),
        token_card("deepseek-v4-flash", 0.44, 1.32, 0.014, 0.44, false),
        token_card("deepseek-chat", 0.14, 0.28, 0.014, 0.14, false),
        token_card("deepseek-reasoner", 0.55, 2.19, 0.14, 0.55, false),
        token_card("deepseek-v3", 0.14, 0.28, 0.014, 0.14, false),
        token_card("deepseek-r1", 0.55, 2.19, 0.14, 0.55, false),
        // ── Moonshot / Kimi ──
        token_card("kimi-k3", 1.0, 5.0, 0.15, 1.0, false),
        token_card("moonshot-v1", 1.6, 1.6, 0.4, 1.6, false),
        // ── Zhipu GLM ──
        token_card("glm-5.2", 1.0, 5.0, 0.2, 1.0, false),
        token_card("glm-5", 1.0, 3.2, 0.2, 1.0, false),
        token_card("glm-4-plus", 1.4, 1.4, 0.28, 1.4, false),
        token_card("glm-4-air", 0.14, 0.14, 0.028, 0.14, false),
        token_card("glm-4-flash", 0.01, 0.01, 0.002, 0.01, false),
        token_card("glm-4", 1.4, 1.4, 0.28, 1.4, false),
        // ── Alibaba Qwen ──
        token_card("qwen-2.5-coder-32b", 0.18, 0.18, 0.045, 0.18, false),
        token_card("qwen-2.5-72b", 0.35, 0.35, 0.088, 0.35, false),
        token_card("qwen-max", 2.8, 8.4, 0.7, 2.8, false),
        token_card("qwen-plus", 0.42, 1.26, 0.105, 0.42, false),
        token_card("qwen-turbo", 0.042, 0.084, 0.01, 0.042, false),
        // ── Image & Video Models ──
        image_card(
            "gpt-image-2",
            &[
                ("default", 0.04),
                ("1024x1024", 0.04),
                ("1536x1024", 0.08),
                ("1024x1536", 0.08),
            ],
        ),
        image_card("gpt-image-1", &[("default", 0.04), ("1024x1024", 0.04)]),
        image_card("cursor-image", &[("default", 0.04), ("1024x1024", 0.04)]),
        image_card("nano-banana-2", &[("default", 0.04), ("1024x1024", 0.04)]),
        image_card(
            "dall-e-3",
            &[
                ("default", 0.04),
                ("1024x1024", 0.04),
                ("1792x1024", 0.08),
                ("1024x1792", 0.08),
            ],
        ),
        image_card("dall-e-2", &[("default", 0.02), ("1024x1024", 0.02)]),
        image_card("grok-imagine-image", &[("default", 0.04)]),
        video_card(
            "grok-imagine-video",
            &[
                ("default", 0.05),
                ("480p", 0.05),
                ("720p", 0.07),
                ("1080p", 0.10),
            ],
        ),
        // ── Routing Fallbacks ──
        auto,
    ]
}

static CATALOG: LazyLock<PricingIndex> = LazyLock::new(|| {
    let parsed: RawCatalogFile = serde_json::from_str(RAW_CATALOG_JSON).unwrap_or(RawCatalogFile {
        cards: HashMap::new(),
    });

    // 按字典序排序再建索引，保证同名 bare 模型在任何平台上确定性地落到同一张卡。
    let mut keys: Vec<(String, PriceCard)> = parsed.cards.into_iter().collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0));

    let mut by_exact: HashMap<String, PriceCard> = HashMap::with_capacity(keys.len());
    let mut by_bare: HashMap<String, PriceCard> = HashMap::new();

    for (key, mut card) in keys {
        if card.mode == BillingMode::Token {
            if let Some(inp) = card.input_usd_per_mtok {
                if card.cache_read_usd_per_mtok.is_none() {
                    card.cache_read_usd_per_mtok = Some((inp * 0.1 * 10_000.0).round() / 10_000.0);
                }
                if card.cache_write_usd_per_mtok.is_none() {
                    card.cache_write_usd_per_mtok = Some(inp);
                }
            }
        }
        let lower_key = key.trim().to_ascii_lowercase();
        if !lower_key.is_empty() {
            by_exact
                .entry(lower_key.clone())
                .or_insert_with(|| card.clone());
        }
        let bare = match lower_key.rfind('/') {
            Some(pos) => lower_key[pos + 1..].trim(),
            None => lower_key.as_str(),
        };
        if !bare.is_empty() {
            by_bare.entry(bare.to_string()).or_insert(card);
        }
    }

    let mut bare_prefixes: Vec<(String, PriceCard)> = by_bare
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    bare_prefixes.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));

    PricingIndex {
        curated: curated_cards(),
        by_exact,
        by_bare,
        bare_prefixes,
    }
});

/// 剥除通道前缀与 `[1m]` 上下文标记。
pub fn strip_channel_prefix(model: &str) -> String {
    let trimmed = model.trim();
    let without_ctx = if trimmed.to_ascii_lowercase().ends_with("[1m]") {
        trimmed[..trimmed.len() - 4].trim_end()
    } else {
        trimmed
    };
    match without_ctx.split_once('/') {
        Some((_, rest)) => rest.trim().to_ascii_lowercase(),
        None => without_ctx.to_ascii_lowercase(),
    }
}

/// 剥除推理档位后缀（与 `pricing.ts::stripTierSuffix` 对齐）。
pub fn strip_tier_suffix(model: &str) -> &str {
    for suffix in [
        "-thinking-max-fast",
        "-thinking-max",
        "-thinking-high",
        "-thinking",
        "-max-fast",
        "-xhigh",
        "-max",
        "-high",
        "-medium",
        "-low",
        "-fast",
    ] {
        if let Some(stripped) = model.strip_suffix(suffix) {
            if !stripped.is_empty() {
                return stripped;
            }
        }
    }
    model
}

fn lookup_price(model: &str) -> Option<&'static PriceCard> {
    let raw = strip_channel_prefix(model);
    if raw.is_empty() {
        return None;
    }
    let idx = &*CATALOG;
    let tail = raw.rsplit('/').next().unwrap_or(raw.as_str());
    let without_tier = strip_tier_suffix(&raw);
    let tail_without_tier = strip_tier_suffix(tail);

    // 1. 精选表精确匹配
    for candidate in [raw.as_str(), tail] {
        if let Some(card) = idx
            .curated
            .iter()
            .find(|c| c.id.eq_ignore_ascii_case(candidate))
        {
            return Some(card);
        }
    }

    // 2. 剥除档位后缀后再精确匹配精选表
    for candidate in [without_tier, tail_without_tier] {
        if let Some(card) = idx
            .curated
            .iter()
            .find(|c| c.id.eq_ignore_ascii_case(candidate))
        {
            return Some(card);
        }
    }

    // 3. 最长前缀匹配精选表
    let mut best_curated: Option<&PriceCard> = None;
    for card in &idx.curated {
        let cid = card.id.to_ascii_lowercase();
        if cid == "*" {
            continue;
        }
        if (raw.starts_with(&cid)
            || without_tier.starts_with(&cid)
            || tail.starts_with(&cid)
            || tail_without_tier.starts_with(&cid))
            && best_curated.is_none_or(|b| cid.len() > b.id.len())
        {
            best_curated = Some(card);
        }
    }
    if best_curated.is_some() {
        return best_curated;
    }

    // 4. LiteLLM 全量官方模型库匹配（exact / bare / 点换横杠）
    if let Some(card) = idx
        .by_exact
        .get(model.trim().to_ascii_lowercase().as_str())
        .or_else(|| idx.by_exact.get(&raw))
        .or_else(|| idx.by_bare.get(&raw))
        .or_else(|| idx.by_bare.get(tail))
        .or_else(|| idx.by_bare.get(without_tier))
        .or_else(|| idx.by_bare.get(tail_without_tier))
        .or_else(|| idx.by_bare.get(&raw.replace('.', "-")))
        .or_else(|| idx.by_bare.get(&tail.replace('.', "-")))
    {
        return Some(card);
    }

    // 5. LiteLLM 最长前缀匹配
    for (bare, card) in &idx.bare_prefixes {
        if raw.starts_with(bare) || tail.starts_with(bare) {
            return Some(card);
        }
    }

    None
}

/// 解析对话 / 文本推理请求的官方基础成本（微美元，`1 USD = 1_000_000 micros`）。
///
/// `uncached_input` 必须是不含缓存读写的新输入 token 数（与 `Ledger` / Anthropic 口径一致）。
pub fn chat_cost_micros(
    model: &str,
    uncached_input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
) -> i64 {
    let fallback = fallback_chat_card();
    let card = match lookup_price(model) {
        Some(c) if matches!(c.mode, BillingMode::Token | BillingMode::PerRequest) => c,
        _ => &fallback,
    };

    if card.mode == BillingMode::PerRequest {
        let usd = card.usd_per_request.unwrap_or(0.0).max(0.0);
        return (usd * (MICROS_PER_USD as f64)).round() as i64;
    }

    let base_in = card.input_usd_per_mtok.unwrap_or(1.25).max(0.0);
    let base_out = card.output_usd_per_mtok.unwrap_or(10.0).max(0.0);
    let base_cr = card
        .cache_read_usd_per_mtok
        .unwrap_or(base_in * 0.1)
        .max(0.0);
    let base_cw = card.cache_write_usd_per_mtok.unwrap_or(base_in).max(0.0);

    let total_context = uncached_input
        .saturating_add(cache_read)
        .saturating_add(cache_write);

    let mut eff_in = base_in;
    let mut eff_out = base_out;
    let mut eff_cr = base_cr;
    let mut eff_cw = base_cw;

    if let Some(tier) = card
        .long_context_tiers
        .iter()
        .filter(|t| total_context > t.threshold_tokens)
        .max_by_key(|t| t.threshold_tokens)
    {
        let next_in = tier.input_usd_per_mtok.unwrap_or(base_in).max(0.0);
        let scale = if base_in > 0.0 {
            next_in / base_in
        } else {
            1.0
        };
        eff_in = next_in;
        eff_out = tier
            .output_usd_per_mtok
            .unwrap_or(base_out * scale)
            .max(0.0);
        eff_cr = tier
            .cache_read_usd_per_mtok
            .unwrap_or(base_cr * scale)
            .max(0.0);
        eff_cw = tier
            .cache_write_usd_per_mtok
            .unwrap_or(base_cw * scale)
            .max(0.0);
    }

    // 1 USD / 1M tokens == 1 micro-USD / 1 token。
    let micros = (uncached_input as f64) * eff_in
        + (output as f64) * eff_out
        + (cache_read as f64) * eff_cr
        + (cache_write as f64) * eff_cw;
    micros.round().max(0.0) as i64
}

/// 解析出图请求的基础成本（微美元）。
pub fn image_cost_micros(model: &str, count: u32, size: Option<&str>) -> i64 {
    if count == 0 {
        return 0;
    }
    let fallback = fallback_image_card();
    let card = match lookup_price(model) {
        Some(c) if c.mode == BillingMode::Image => c,
        _ => &fallback,
    };
    let rate_usd = card
        .usd_per_image
        .as_ref()
        .and_then(|map| lookup_dimension_rate(map, size))
        .unwrap_or(0.04)
        .max(0.0);
    ((count as f64) * rate_usd * (MICROS_PER_USD as f64)).round() as i64
}

/// 解析出视频请求的基础成本（微美元）。
pub fn video_cost_micros(model: &str, seconds: u32, size: Option<&str>) -> i64 {
    if seconds == 0 {
        return 0;
    }
    let fallback = fallback_video_card();
    let card = match lookup_price(model) {
        Some(c) if c.mode == BillingMode::Video => c,
        _ => &fallback,
    };
    let rate_usd = card
        .usd_per_second
        .as_ref()
        .and_then(|map| lookup_dimension_rate(map, size))
        .unwrap_or(0.05)
        .max(0.0);
    ((seconds as f64) * rate_usd * (MICROS_PER_USD as f64)).round() as i64
}

fn lookup_dimension_rate(map: &HashMap<String, f64>, size: Option<&str>) -> Option<f64> {
    if let Some(s) = size.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(&v) = map.get(s) {
            return Some(v);
        }
        let lower = s.to_ascii_lowercase();
        if let Some((_, &v)) = map.iter().find(|(k, _)| k.eq_ignore_ascii_case(&lower)) {
            return Some(v);
        }
    }
    map.get("default")
        .copied()
        .or_else(|| map.values().next().copied())
}

/// 叠乘通道倍率与子密钥倍率（`10_000 bps = 1.0x`），或按次定额计费。
///
/// - 若设置了 `per_request_micros = Some(flat)`：按单次定额结合子密钥倍率 `((flat * key_bps + 5_000) / 10_000)` 结算；
/// - 否则：`((base_micros * channel_bps * key_bps + 50_000_000) / 100_000_000)` 四舍五入到整数微美元。
pub fn apply_multipliers(
    base_micros: i64,
    channel_bps: u32,
    key_bps: u32,
    per_request_micros: Option<i64>,
) -> i64 {
    if let Some(flat) = per_request_micros {
        if flat <= 0 || key_bps == 0 {
            return 0;
        }
        return ((flat as i128 * key_bps as i128 + 5_000) / 10_000) as i64;
    }
    if base_micros <= 0 || channel_bps == 0 || key_bps == 0 {
        return 0;
    }
    ((base_micros as i128 * channel_bps as i128 * key_bps as i128 + 50_000_000) / 100_000_000)
        as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curated_flagships_and_channel_prefixes_match_official_rates() {
        // claude-sonnet-5: $3/M in, $15/M out, $0.3/M cache_read, $3.75/M cache_write
        let cost = chat_cost_micros("team-claude/claude-sonnet-5[1m]", 1_000, 200, 10_000, 400);
        // 1000*3 + 200*15 + 10000*0.3 + 400*3.75 = 3000 + 3000 + 3000 + 1500 = 10_500 micros ($0.0105)
        assert_eq!(cost, 10_500);

        // Tier-suffixed flagship: gpt-6.1-sol-xhigh -> $1.25/M in, $10/M out
        assert_eq!(
            chat_cost_micros("chatgpt/gpt-6.1-sol-xhigh", 2_000, 500, 0, 0),
            7_500
        );

        // claude-opus-5-5: $15/M in, $75/M out
        assert_eq!(
            chat_cost_micros("claude-opus-5-5-thinking-high", 1_000, 100, 0, 0),
            22_500
        );

        // gemini-4-carbon: $1.25/M in, $10/M out
        assert_eq!(
            chat_cost_micros("antigravity/gemini-4-carbon", 4_000, 100, 0, 0),
            6_000
        );

        // deepseek-v4-pro: $1.32/M in, $3.96/M out
        assert_eq!(
            chat_cost_micros("provider/deepseek-v4-pro", 1_000, 1_000, 0, 0),
            5_280
        );

        // grok-4.7-build-fast uses fast rate ($1/$5) before grok-4.7 flagship ($3/$15)
        assert_eq!(
            chat_cost_micros("grok/grok-4.7-build-fast", 1_000, 1_000, 0, 0),
            6_000
        );
        assert_eq!(
            chat_cost_micros("grok/grok-4.7", 1_000, 1_000, 0, 0),
            18_000
        );
    }

    #[test]
    fn long_context_above_200k_triggers_2x_tier() {
        // <= 200k: standard $3 / $15
        let normal = chat_cost_micros("claude-sonnet-4-6", 200_000, 1_000, 0, 0);
        assert_eq!(normal, 600_000 + 15_000);

        // > 200k (uncached + cache_read = 210k): 2x -> $6 / $30 / $0.6
        let long = chat_cost_micros("claude-sonnet-4-6", 10_000, 1_000, 200_000, 0);
        // 10_000*6 + 1_000*30 + 200_000*0.6 = 60_000 + 30_000 + 120_000 = 210_000
        assert_eq!(long, 210_000);
    }

    #[test]
    fn embedded_litellm_catalog_resolves_non_curated_models() {
        // voyage-4-large in pricing-catalog.json: input $0.12/M, output $0
        let v = chat_cost_micros("voyage/voyage-4-large", 100_000, 0, 0, 0);
        assert_eq!(v, 12_000);

        // Unknown model falls back to $1.25 / $10
        let unknown = chat_cost_micros("totally-unknown-2099", 1_000, 100, 0, 0);
        assert_eq!(unknown, 2_250);
    }

    #[test]
    fn image_and_video_costs_scale_by_count_seconds_and_size() {
        assert_eq!(
            image_cost_micros("chatgpt/gpt-image-2", 2, Some("1024x1024")),
            80_000
        );
        assert_eq!(
            image_cost_micros("chatgpt/gpt-image-2", 1, Some("1536x1024")),
            80_000
        );
        assert_eq!(image_cost_micros("cursor/nano-banana-2", 3, None), 120_000);
        assert_eq!(
            video_cost_micros("grok/grok-imagine-video-1.5", 6, Some("720p")),
            420_000
        );
    }

    #[test]
    fn multipliers_compound_in_basis_points_and_support_per_request_flat_fees() {
        // 1.5x channel (15_000) * 1.2x sub-key (12_000) = 1.8x
        assert_eq!(apply_multipliers(10_000, 15_000, 12_000, None), 18_000);
        // Half-up rounding: 3 * 1.5 = 4.5 -> 5
        assert_eq!(apply_multipliers(3, 15_000, 10_000, None), 5);
        // Per-request flat fee: $0.05 (50_000 micros) * 1.0x = 50_000; * 2.0x = 100_000
        assert_eq!(
            apply_multipliers(999_999, 15_000, 10_000, Some(50_000)),
            50_000
        );
        assert_eq!(
            apply_multipliers(999_999, 15_000, 20_000, Some(50_000)),
            100_000
        );
        // Zero multiplier = free (0 micros)
        assert_eq!(apply_multipliers(50_000, 0, 10_000, None), 0);
    }
}
