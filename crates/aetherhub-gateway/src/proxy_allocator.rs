//! 全 18 渠道账号价值画像与「1:1 独享优先 + 低配额尾部共享溢出」智能代理分配引擎。
//!
//! 核心算法（两阶段确定性分配）：
//! - **账号画像**：精准聚合全部 18 渠道的真实订阅档位、剩余额度/积分、启用/参战/冷却状态
//!   （显式排除已归档 Cursor 账号），并区分海外纯净需求（Claude / ChatGPT / Antigravity / Cursor /
//!   Grok / Kiro / Amazon Quick / Global Qoder / Z.AI ZCode / 国际版 Trae/WorkBuddy/KimiCode）
//!   与国内号池（豆包 / Loomy / QuWork / 小浣熊 / CodeArts / CatPaw / 国内版 Trae/WorkBuddy/KimiCode /
//!   CN Qoder / Bigmodel ZCode）。
//! - **阶段一（严格 1:1 独享）**：按 `(active, value_tier, score, strict_purity_weight, platform, account_id)`
//!   降序分配。高价值账号与标准账号优先独享高质量、地理兼容、出口 IP 互不相同的节点（`Exclusive`），
//!   且独享节点绝不与低配额溢出账号混用；国内号池优先消耗 CN/HK/C 级节点，避免抢占稀缺美日住宅 S 节点。
//! - **阶段二（低配额尾部共享溢出）**：仅当 `accounts > nodes` 且 `allow_low_quota_overflow == true` 时，
//!   将尾部低配额/免费/耗尽账号按最小负载分配至预留的溢出节点池（`SharedOverflow`），严格遵守
//!   `max_accounts_per_overflow_node` 上限与地理兼容性红线。

use crate::channel;
use crate::daily_tasks;
use crate::provider;
use crate::proxy_quality::is_restricted_geo_country;
use crate::service::GatewayService;
use aetherhub_accounts::model::Status as CursorStatus;
use aetherhub_antigravity::model::AntigravityStatus;
use aetherhub_chatgpt::model::ChatGptStatus;
use aetherhub_claude::model::ClaudeStatus;
use aetherhub_gemini_web::GeminiWebStatus;
use aetherhub_kiro::model::KiroStatus;
use aetherhub_qoder::model::{QoderBackend, QoderStatus};
use aetherhub_store::proxy_nodes::{
    self, AccountProxyBinding, AutoAssignMode, AutoAssignOutcome, BindingAllocationMode,
    IpPurityClass, NodeQualityGrade, ProxyNode, SmartAssignOptions,
};
use aetherhub_zcode::model::{ZcodePlan, ZcodeProvider, ZcodeStatus};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// 账号价值层级（用于决定独享优先级与溢出共享资格）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountValueTier {
    Inactive = 0,
    LowQuotaOverflow = 1,
    Standard = 2,
    HighValue = 3,
}

/// 单个账号的智能线路分配画像。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountPriorityProfile {
    pub platform: String,
    pub account_id: String,
    pub label: String,
    pub active: bool,
    pub enrolled: bool,
    pub cooled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier_label: Option<String>,
    /// 剩余额度百分比（0–100），未知时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_quota_pct: Option<u8>,
    pub value_tier: AccountValueTier,
    /// 综合优先级分数（0–1000）。
    pub score: u32,
    /// 是否需要海外纯净出口（禁止分配至 CN/HK/MO/RU 等受限地区节点）。
    pub requires_overseas_clean: bool,
    /// IP 纯净度严苛权重：`Claude=3, ChatGPT/Antigravity=2, Cursor/Grok/Kiro/海外=1, CN=0`。
    pub strict_purity_weight: u8,
    pub reason: String,
}

/// 纯函数分配计划输出。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartAssignPlan {
    pub bindings: Vec<AccountProxyBinding>,
    pub assigned: usize,
    pub total_accounts: usize,
    pub enabled_nodes: usize,
    pub exclusive_assigned: usize,
    pub shared_overflow_assigned: usize,
    pub unassigned_due_to_cap: usize,
    pub warnings: Vec<String>,
}

// ---------------------------------------------------------------------------
// 全 18 渠道账号画像采集
// ---------------------------------------------------------------------------

fn pct_remaining_from_used(used_pct: Option<f64>) -> Option<u8> {
    used_pct.and_then(|u| {
        if !u.is_finite() {
            return None;
        }
        Some((100.0 - u.clamp(0.0, 100.0)).round() as u8)
    })
}

fn is_paid_plan_name(plan: Option<&str>) -> bool {
    let Some(raw) = plan.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    if lower.contains("free") || lower.contains("starter") || lower.contains("trial") {
        return false;
    }
    [
        "ultra",
        "max",
        "pro",
        "plus",
        "team",
        "enterprise",
        "business",
        "supergrok",
        "heavy",
        "power",
        "coding",
        "premium",
        "paid",
        "edu",
        "api",
        "console",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn is_ultra_or_max_plan(plan: Option<&str>) -> bool {
    let Some(raw) = plan.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    ["ultra", "max", "heavy", "enterprise", "team", "pro_plus"]
        .iter()
        .any(|kw| lower.contains(kw))
}

fn is_free_plan_name(plan: Option<&str>) -> bool {
    let Some(raw) = plan.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let lower = raw.to_ascii_lowercase();
    lower.contains("free")
        || lower.contains("starter")
        || lower.contains("trial")
        || lower.contains("体验")
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ParsedLedgerCredits {
    remaining: f64,
    total: Option<f64>,
}

/// 判断数字后紧随的片段是否属于时间窗口单位（如 `5h` / `24h` / `7d` / `30min` / `5小时` / `7天` / `1周`）。
fn match_time_window_unit(rest: &str) -> Option<usize> {
    for zh in ["小时", "分钟", "秒钟", "天", "周", "日", "秒"] {
        if rest.starts_with(zh) {
            return Some(zh.len());
        }
    }
    const ASCII_UNITS: &[&str] = &[
        "hours", "hour", "hrs", "hr", "h", "days", "day", "d", "minutes", "minute", "mins", "min",
        "weeks", "week", "wk", "seconds", "second", "secs", "sec",
    ];
    let lower = rest.to_ascii_lowercase();
    for unit in ASCII_UNITS {
        if lower.starts_with(unit) {
            let after = rest.as_bytes().get(unit.len()).copied();
            if after.is_none_or(|b| !b.is_ascii_alphabetic()) {
                return Some(unit.len());
            }
        }
    }
    None
}

enum NumberToken {
    Value(f64, usize),
    Skip(usize),
}

fn parse_number_token_at(s: &str) -> Option<NumberToken> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_digit() {
        return None;
    }
    let mut i = 0usize;
    let mut has_dot = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() || b == b',' {
            i += 1;
        } else if b == b'.' && !has_dot {
            has_dot = true;
            i += 1;
        } else {
            break;
        }
    }
    let cleaned: String = s[..i].chars().filter(|&c| c != ',').collect();
    let Ok(val) = cleaned.parse::<f64>() else {
        return Some(NumberToken::Skip(i));
    };
    if !val.is_finite() {
        return Some(NumberToken::Skip(i));
    }
    let after = &s[i..];
    let ws = after.len() - after.trim_start().len();
    let rest = &after[ws..];
    // 跳过百分比（如 `80%`）与时间窗口前缀（如 `5h` / `24h` / `7d` / `5小时`）
    if rest.starts_with('%') {
        return Some(NumberToken::Skip(i + ws + 1));
    }
    if let Some(ulen) = match_time_window_unit(rest) {
        return Some(NumberToken::Skip(i + ws + ulen));
    }
    let (mult, unit_bytes) = if rest.starts_with('万') {
        (10_000.0, ws + '万'.len_utf8())
    } else if (rest.starts_with('w') || rest.starts_with('W'))
        && rest
            .as_bytes()
            .get(1)
            .is_none_or(|b| !b.is_ascii_alphabetic())
    {
        (10_000.0, ws + 1)
    } else if (rest.starts_with('k') || rest.starts_with('K'))
        && rest
            .as_bytes()
            .get(1)
            .is_none_or(|b| !b.is_ascii_alphabetic())
    {
        (1_000.0, ws + 1)
    } else {
        (1.0, 0)
    };
    Some(NumberToken::Value((val * mult).max(0.0), i + unit_bytes))
}

fn parse_first_number_and_ratio(s: &str) -> Option<(f64, Option<f64>)> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            match parse_number_token_at(&s[i..]) {
                Some(NumberToken::Value(val, consumed)) => {
                    let after = s[i + consumed..].trim_start();
                    let total = after.strip_prefix('/').and_then(|rhs| {
                        let rhs = rhs.trim_start();
                        match parse_number_token_at(rhs) {
                            Some(NumberToken::Value(lim, _)) if lim > 0.0 => Some(lim),
                            _ => None,
                        }
                    });
                    return Some((val, total));
                }
                Some(NumberToken::Skip(consumed)) => {
                    i += consumed.max(1);
                    continue;
                }
                None => {}
            }
        }
        i += 1;
    }
    None
}

fn parse_ledger_credits(summary: &str) -> Option<ParsedLedgerCredits> {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.contains("无限") || trimmed.contains("不限量") || lower.contains("unlimited") {
        return Some(ParsedLedgerCredits {
            remaining: f64::INFINITY,
            total: None,
        });
    }

    for anchor in ["剩余", "可用", "余额", "remaining", "available"] {
        if let Some(pos) = lower.find(anchor) {
            let tail = &trimmed[pos + anchor.len()..];
            if let Some((rem, total)) = parse_first_number_and_ratio(tail) {
                return Some(ParsedLedgerCredits {
                    remaining: rem,
                    total,
                });
            }
        }
    }

    if trimmed.contains("已耗尽") || trimmed.contains("已用尽") || lower.contains("exhausted")
    {
        return Some(ParsedLedgerCredits {
            remaining: 0.0,
            total: None,
        });
    }

    // 仅含「已用 / used」时：仅当明确给出 `used/lim` 比例才推导剩余 `(lim - used).max(0)`，
    // 绝不把时间窗口（如 `5h`）或纯已用值/百分比误判为剩余积分。
    for used_anchor in ["已用", "consumed", "used"] {
        if let Some(pos) = lower.find(used_anchor) {
            let tail = &trimmed[pos + used_anchor.len()..];
            if let Some((used, Some(lim))) = parse_first_number_and_ratio(tail) {
                return Some(ParsedLedgerCredits {
                    remaining: (lim - used).max(0.0),
                    total: Some(lim),
                });
            }
            return None;
        }
    }

    let (rem, total) = parse_first_number_and_ratio(trimmed)?;
    Some(ParsedLedgerCredits {
        remaining: rem,
        total,
    })
}

/// 从每日账本 `balance_text` 摘要中解析剩余积分/额度数值，供智能代理分配器判定优先级与溢出降级。
///
/// 支持示例：
/// - `"剩余 1,280 积分（套餐 1,000 / 活动 280）"` -> `Some(1280.0)`
/// - `"0 积分"` / `"已耗尽"` -> `Some(0.0)`
/// - `"无限"` / `"无限额度"` -> `Some(f64::INFINITY)`
/// - `"1.5万"` -> `Some(15000.0)`
/// - `"120 / 500"` -> `Some(120.0)`
/// - `"5h 剩余 45/50"` -> `Some(45.0)`
/// - `"5h 已用 5/50"` -> `Some(45.0)`（绝不将 `5h` 误解析为 `5`）
pub fn parse_remaining_credits(summary: &str) -> Option<f64> {
    parse_ledger_credits(summary).map(|c| c.remaining)
}

/// 将账本解析到的实时剩余积分应用到账号价值层级与优先级分数：
/// - `0.0`（耗尽/零额度）：降至 `LowQuotaOverflow` 低分，优先把 1:1 独享节点让给有余额账号；
/// - `INFINITY`（无限额度）：提升至 `HighValue` 高分；
/// - `> 0.0`（有余量）：若账本带有 `rem/lim` 比例则按真实占比计算剩余百分比（如 `45/50` -> `90%`），
///   否则按绝对积分对数比例加分并保底 `Standard` 独享资格。
fn apply_ledger_credits(
    active: bool,
    tier: AccountValueTier,
    score: u32,
    reason: String,
    credits: Option<f64>,
    balance_text: Option<&str>,
) -> (AccountValueTier, u32, Option<u8>, String) {
    let Some(val) = credits else {
        return (tier, score, None, reason);
    };
    if !active {
        return (tier, score, None, reason);
    }
    if val <= 0.0 {
        return (
            AccountValueTier::LowQuotaOverflow,
            score.min(130),
            Some(0),
            format!(
                "账本余量已耗尽（{}），归入低配额溢出池",
                balance_text.unwrap_or("0 积分")
            ),
        );
    }
    if val.is_infinite() {
        return (
            AccountValueTier::HighValue,
            score.max(760).saturating_add(100).min(1000),
            Some(100),
            format!("{reason} · 账本无限额度"),
        );
    }
    let ratio_total = balance_text.and_then(|t| parse_ledger_credits(t).and_then(|c| c.total));
    let (pct, bonus, boosted_tier) =
        if let Some(lim) = ratio_total.filter(|&l| l > 0.0 && l.is_finite()) {
            let ratio = (val / lim).clamp(0.0, 1.0);
            let pct = (ratio * 100.0).round().clamp(1.0, 100.0) as u8;
            let bonus = ((ratio * 180.0).round() as u32).clamp(20, 200);
            let boosted_tier = if pct <= 15 {
                AccountValueTier::LowQuotaOverflow
            } else if tier == AccountValueTier::LowQuotaOverflow {
                AccountValueTier::Standard
            } else {
                tier
            };
            (pct, bonus, boosted_tier)
        } else {
            let bonus = ((val.log10().max(0.0) * 60.0).round() as u32).clamp(20, 240);
            let boosted_tier = if tier == AccountValueTier::LowQuotaOverflow {
                AccountValueTier::Standard
            } else if val >= 1000.0 && tier == AccountValueTier::Standard {
                AccountValueTier::HighValue
            } else {
                tier
            };
            let pct = ((val / 1000.0).min(1.0) * 100.0).round().clamp(1.0, 100.0) as u8;
            (pct, bonus, boosted_tier)
        };
    let base_score = if boosted_tier == AccountValueTier::HighValue {
        score.max(620)
    } else if boosted_tier == AccountValueTier::LowQuotaOverflow {
        score.min(180)
    } else {
        score.max(460)
    };
    let new_score = base_score.saturating_add(bonus).min(1000);
    let note = balance_text
        .map(|b| format!("{reason} · 账本余额 {b}"))
        .unwrap_or_else(|| format!("{reason} · 账本剩余 {val:.0} 积分"));
    (boosted_tier, new_score, Some(pct), note)
}

#[allow(clippy::too_many_arguments)]
fn classify_account_value(
    active: bool,
    enrolled: bool,
    cooled: bool,
    plan: Option<&str>,
    remaining_pct: Option<u8>,
    force_paid: bool,
    force_free: bool,
    strict_purity_weight: u8,
) -> (AccountValueTier, u32, String) {
    if !active {
        return (
            AccountValueTier::Inactive,
            20,
            "账号未启用或凭证失效".to_string(),
        );
    }

    let paid = force_paid || is_paid_plan_name(plan);
    let ultra = is_ultra_or_max_plan(plan);
    let free = !paid && (force_free || is_free_plan_name(plan));
    let depleted = remaining_pct.is_some_and(|r| r <= 15);
    let low_quota = remaining_pct.is_some_and(|r| r <= 25);

    let (tier, mut score, reason) = if depleted {
        (
            AccountValueTier::LowQuotaOverflow,
            140 + u32::from(remaining_pct.unwrap_or(0)),
            format!(
                "剩余额度极低（{}%），归入低配额溢出池",
                remaining_pct.unwrap_or(0)
            ),
        )
    } else if paid && !low_quota {
        let base = if ultra { 820 } else { 720 };
        let q_bonus = u32::from(remaining_pct.unwrap_or(80));
        (
            AccountValueTier::HighValue,
            base + q_bonus,
            format!(
                "高价值付费档位（{}）· 剩余 {}%",
                plan.unwrap_or("Paid"),
                remaining_pct
                    .map(|r| r.to_string())
                    .unwrap_or_else(|| "未知".into())
            ),
        )
    } else if paid && low_quota {
        (
            AccountValueTier::Standard,
            460 + u32::from(remaining_pct.unwrap_or(20)),
            format!("付费档位但余量偏低（{}%）", remaining_pct.unwrap_or(20)),
        )
    } else if free {
        (
            AccountValueTier::LowQuotaOverflow,
            180 + u32::from(remaining_pct.unwrap_or(40)),
            format!(
                "免费/体验档位（{}），允许尾部共享溢出",
                plan.unwrap_or("Free")
            ),
        )
    } else {
        (
            AccountValueTier::Standard,
            420 + u32::from(remaining_pct.unwrap_or(60)),
            "标准活跃账号".to_string(),
        )
    };

    if enrolled {
        score = score.saturating_add(40);
    }
    if cooled {
        score = score.saturating_sub(60);
    }
    score = score.saturating_add(u32::from(strict_purity_weight) * 20);
    (tier, score.min(1000), reason)
}

fn is_url_overseas_endpoint(base_url: &str, name: &str) -> bool {
    let u = base_url.trim().to_ascii_lowercase();
    let n = name.trim().to_ascii_lowercase();
    let cn_hints = [
        ".cn",
        "tencent.com",
        "tencent-cloud.com",
        "deepseek.com",
        "bigmodel.cn",
        "dashscope",
        "volces.com",
        "siliconflow.cn",
        "moonshot.cn",
        "minimax.chat",
        "modelscope",
        "doubao.com",
        "xfyun",
        "huaweicloud",
        "meituan",
        "sensetime",
        "xiaohuanxiong",
        "quwork.cn",
        "127.0.0.1",
        "localhost",
    ];
    if cn_hints.iter().any(|kw| u.contains(kw)) {
        return false;
    }
    if u.contains("trae.ai")
        || u.contains("byteoversea")
        || u.contains("marscode.com")
        || u.contains("codebuddy.ai")
        || u.contains("workbuddy.ai")
        || u.contains("kimi.ai")
        || u.contains("moonshot.ai")
        || u.contains("openai.com")
        || u.contains("anthropic.com")
        || u.contains("googleapis.com")
        || u.contains("openrouter.ai")
        || u.contains("groq.com")
        || u.contains("amazonaws.com")
        || u.contains("github")
    {
        return true;
    }
    n.contains("intl") || n.contains("global") || n.contains("海外") || n.contains("国际")
}

fn canonical_allocator_platform(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() || lower == "all" {
        return "all".to_string();
    }
    match lower.as_str() {
        "codex" | "chatgpt" => return channel::CHATGPT.to_string(),
        "grokbot" | "grok" | "gb" | "sand" | "cursor" => return channel::CURSOR.to_string(),
        "gemini-web" | "gemini_web" | "gweb" => return channel::GEMINI_WEB.to_string(),
        _ => {}
    }
    if let Some(spec) = provider::builtin_pool_spec(&lower) {
        return spec.id.to_string();
    }
    if let Some(cid) = channel::parse_id(&lower) {
        return match cid {
            channel::GROKBOT => channel::CURSOR.to_string(),
            other => other.to_string(),
        };
    }
    lower
}

/// 采集指定平台（或 `"all"` 全 18 渠道）所有账号的价值与风控画像。
///
/// 显式排除已归档的 Cursor 账号（`archived_at.is_some()`）。
pub fn collect_account_priority_profiles(
    gateway: &GatewayService,
    platform: &str,
) -> Vec<AccountPriorityProfile> {
    let target = canonical_allocator_platform(platform);
    let include_all = target == "all";
    let matches_plat =
        |p: &str| -> bool { include_all || canonical_allocator_platform(p) == target };

    // 复用 pool_overview 获取 enrolled / cooled 实时状态，避免穿透私有字段
    let mut enrolled_map: HashMap<(String, String), (bool, bool)> = HashMap::new();
    for pool in gateway.pool_overview() {
        let plat = pool.platform.to_ascii_lowercase();
        for a in pool.accounts {
            enrolled_map.insert((plat.clone(), a.id), (a.enrolled, a.cooled));
        }
    }
    let state_of = |plat: &str, id: &str| -> (bool, bool) {
        enrolled_map
            .get(&(plat.to_string(), id.to_string()))
            .copied()
            .unwrap_or((false, false))
    };

    // 读取持久化每日账本中的最新额度余额（按 `(platform, account_id)` 索引，优先最新执行记录）
    let mut ledger_balances: HashMap<(String, String), (String, String, f64)> = HashMap::new();
    for entry in daily_tasks::load_daily_ledger(&gateway.db).into_values() {
        let Some(ref bal_text) = entry.balance_text else {
            continue;
        };
        let Some(credits) = parse_remaining_credits(bal_text) else {
            continue;
        };
        let key = (entry.platform.to_ascii_lowercase(), entry.account_id);
        let replace = match ledger_balances.get(&key) {
            None => true,
            Some((prev_at, _, _)) => entry.last_at > *prev_at,
        };
        if replace {
            ledger_balances.insert(key, (entry.last_at, bal_text.clone(), credits));
        }
    }
    let ledger_of = |plat: &str, id: &str| -> (Option<f64>, Option<&str>) {
        match ledger_balances.get(&(plat.to_ascii_lowercase(), id.to_string())) {
            Some((_, text, val)) => (Some(*val), Some(text.as_str())),
            None => (None, None),
        }
    };

    let mut profiles = Vec::new();

    // 1. Claude (strict_purity_weight = 3, overseas clean)
    if matches_plat(channel::CLAUDE) {
        if let Ok(list) = gateway.claude.list() {
            for a in list {
                let id = a.id.to_string();
                let (enrolled, cooled) = state_of(channel::CLAUDE, &id);
                let active = a.enabled
                    && a.status == ClaudeStatus::Active
                    && (a.has_token || a.has_refresh || a.has_api_key);
                let used_pct = a.usage.as_ref().and_then(|u| u.credit_usage_percent);
                let remaining = pct_remaining_from_used(used_pct);
                let tier_label = a
                    .plan_type
                    .clone()
                    .or_else(|| a.usage.as_ref().and_then(|u| u.subscription_tier.clone()))
                    .or_else(|| a.has_api_key.then(|| "API Key".to_string()));
                let (value_tier, score, reason) = classify_account_value(
                    active,
                    enrolled,
                    cooled,
                    tier_label.as_deref(),
                    remaining,
                    a.has_api_key,
                    false,
                    3,
                );
                profiles.push(AccountPriorityProfile {
                    platform: channel::CLAUDE.to_string(),
                    account_id: id,
                    label: a.label,
                    active,
                    enrolled,
                    cooled,
                    tier_label,
                    remaining_quota_pct: remaining,
                    value_tier,
                    score,
                    requires_overseas_clean: true,
                    strict_purity_weight: 3,
                    reason,
                });
            }
        }
    }

    // 2. ChatGPT / Codex (strict_purity_weight = 2, overseas clean)
    if matches_plat(channel::CHATGPT) {
        if let Ok(list) = gateway.chatgpt.list() {
            for a in list {
                let id = a.id.to_string();
                let label = a.label();
                let (enrolled, cooled) = state_of(channel::CHATGPT, &id);
                let active = a.enabled && a.status == ChatGptStatus::Active && a.has_refresh;
                let max_used = a.usage.as_ref().and_then(|u| {
                    let p = u.primary.and_then(|w| w.used_percent);
                    let s = u.secondary.and_then(|w| w.used_percent);
                    match (p, s) {
                        (Some(x), Some(y)) => Some(x.max(y)),
                        (Some(x), None) | (None, Some(x)) => Some(x),
                        (None, None) => {
                            if u.limit_reached == Some(true) || u.allowed == Some(false) {
                                Some(100.0)
                            } else {
                                None
                            }
                        }
                    }
                });
                let remaining = pct_remaining_from_used(max_used);
                let tier_label = a
                    .plan_type
                    .clone()
                    .or_else(|| a.usage.as_ref().and_then(|u| u.plan_type.clone()));
                let (value_tier, score, reason) = classify_account_value(
                    active,
                    enrolled,
                    cooled,
                    tier_label.as_deref(),
                    remaining,
                    false,
                    false,
                    2,
                );
                profiles.push(AccountPriorityProfile {
                    platform: channel::CHATGPT.to_string(),
                    account_id: id,
                    label,
                    active,
                    enrolled,
                    cooled,
                    tier_label,
                    remaining_quota_pct: remaining,
                    value_tier,
                    score,
                    requires_overseas_clean: true,
                    strict_purity_weight: 2,
                    reason,
                });
            }
        }
    }

    // 3. Antigravity (strict_purity_weight = 2, overseas clean)
    if matches_plat(channel::ANTIGRAVITY) {
        if let Ok(list) = gateway.antigravity.list() {
            for a in list {
                let id = a.id.to_string();
                let (enrolled, cooled) = state_of(channel::ANTIGRAVITY, &id);
                let forbidden = a
                    .usage
                    .as_ref()
                    .and_then(|u| u.last_status.as_deref())
                    .is_some_and(|s| s.eq_ignore_ascii_case("forbidden"));
                let active = a.enabled
                    && a.status == AntigravityStatus::Active
                    && a.has_refresh
                    && !forbidden;
                let remaining = a.usage.as_ref().and_then(|u| {
                    u.percent_remaining
                        .filter(|v| v.is_finite())
                        .map(|v| v.clamp(0.0, 100.0).round() as u8)
                        .or_else(|| pct_remaining_from_used(u.percent_used))
                });
                let tier_label = a
                    .tier
                    .clone()
                    .or_else(|| a.usage.as_ref().and_then(|u| u.tier.clone()));
                let (value_tier, score, reason) = classify_account_value(
                    active,
                    enrolled,
                    cooled,
                    tier_label.as_deref(),
                    remaining,
                    false,
                    false,
                    2,
                );
                profiles.push(AccountPriorityProfile {
                    platform: channel::ANTIGRAVITY.to_string(),
                    account_id: id,
                    label: a.label,
                    active,
                    enrolled,
                    cooled,
                    tier_label,
                    remaining_quota_pct: remaining,
                    value_tier,
                    score,
                    requires_overseas_clean: true,
                    strict_purity_weight: 2,
                    reason,
                });
            }
        }
    }

    // 4. Cursor (strict_purity_weight = 1, overseas clean, 显式排除已归档账号!)
    if matches_plat(channel::CURSOR) {
        if let Ok(list) = gateway.accounts.repo.list() {
            for a in list {
                if a.archived_at.is_some() {
                    continue;
                }
                let id = a.id.to_string();
                let (enrolled, cooled) = state_of(channel::CURSOR, &id);
                let active = a.status == CursorStatus::Active && a.has_usable_session();
                let used_pct = a.usage.as_ref().and_then(|u| {
                    u.total_percent_used
                        .or(u.auto_percent_used)
                        .or(u.api_percent_used)
                });
                let has_grant_balance = a
                    .usage
                    .as_ref()
                    .and_then(|u| u.credit_grant_remaining_cents)
                    .is_some_and(|c| c > 0.0);
                let remaining = pct_remaining_from_used(used_pct);
                let tier_label = a
                    .membership
                    .clone()
                    .or_else(|| a.usage.as_ref().and_then(|u| u.plan.clone()));
                let (value_tier, score, reason) = classify_account_value(
                    active,
                    enrolled,
                    cooled,
                    tier_label.as_deref(),
                    remaining,
                    has_grant_balance,
                    false,
                    1,
                );
                profiles.push(AccountPriorityProfile {
                    platform: channel::CURSOR.to_string(),
                    account_id: id,
                    label: a.email,
                    active,
                    enrolled,
                    cooled,
                    tier_label,
                    remaining_quota_pct: remaining,
                    value_tier,
                    score,
                    requires_overseas_clean: true,
                    strict_purity_weight: 1,
                    reason,
                });
            }
        }
    }

    // 5. Kiro (strict_purity_weight = 1, overseas clean)
    if matches_plat(channel::KIRO) {
        if let Ok(list) = gateway.kiro.list() {
            for a in list {
                let id = a.id.to_string();
                let label = a.label();
                let (enrolled, cooled) = state_of(channel::KIRO, &id);
                let active = a.enabled && a.status == KiroStatus::Active && a.has_refresh;
                let remaining = a
                    .usage
                    .as_ref()
                    .and_then(|u| pct_remaining_from_used(Some(u.percent)));
                let tier_label = a
                    .usage
                    .as_ref()
                    .and_then(|u| u.subscription_title.clone())
                    .or_else(|| a.plan_type.clone());
                let ample_credits = a
                    .usage
                    .as_ref()
                    .is_some_and(|u| (u.limit - u.used) >= 50.0 && u.percent < 85.0);
                let (value_tier, score, reason) = classify_account_value(
                    active,
                    enrolled,
                    cooled,
                    tier_label.as_deref(),
                    remaining,
                    ample_credits,
                    false,
                    1,
                );
                profiles.push(AccountPriorityProfile {
                    platform: channel::KIRO.to_string(),
                    account_id: id,
                    label,
                    active,
                    enrolled,
                    cooled,
                    tier_label,
                    remaining_quota_pct: remaining,
                    value_tier,
                    score,
                    requires_overseas_clean: true,
                    strict_purity_weight: 1,
                    reason,
                });
            }
        }
    }

    // 6. Gemini Web (strict_purity_weight = 1, overseas clean)
    if matches_plat(channel::GEMINI_WEB) {
        if let Ok(list) = gateway.gemini_web.list() {
            for a in list {
                let id = a.id.to_string();
                let (enrolled, cooled) = state_of(channel::GEMINI_WEB, &id);
                let active = a.enabled && a.status == GeminiWebStatus::Active && a.has_refresh;
                let tier_label = a.tier.clone();
                let (value_tier, score, reason) = classify_account_value(
                    active,
                    enrolled,
                    cooled,
                    tier_label.as_deref(),
                    None,
                    false,
                    false,
                    1,
                );
                profiles.push(AccountPriorityProfile {
                    platform: channel::GEMINI_WEB.to_string(),
                    account_id: id,
                    label: a.label,
                    active,
                    enrolled,
                    cooled,
                    tier_label,
                    remaining_quota_pct: None,
                    value_tier,
                    score,
                    requires_overseas_clean: true,
                    strict_purity_weight: 1,
                    reason,
                });
            }
        }
    }

    // 7. Qoder (Global = overseas clean weight 1; CN = domestic weight 0)
    if matches_plat(channel::QODER) {
        if let Ok(list) = gateway.qoder.list() {
            for a in list {
                let id = a.id.to_string();
                let label = a.label();
                let (enrolled, cooled) = state_of(channel::QODER, &id);
                let active = a.enabled && a.status == QoderStatus::Active && a.has_token;
                let overseas = a.backend == QoderBackend::Global;
                let weight = if overseas { 1 } else { 0 };
                let exceeded = a.usage.as_ref().is_some_and(|u| u.exceeded);
                let unlimited = a.usage.as_ref().is_some_and(|u| u.unlimited);
                let remaining = if exceeded {
                    Some(0)
                } else if unlimited {
                    Some(100)
                } else {
                    pct_remaining_from_used(a.usage.as_ref().and_then(|u| u.percent))
                };
                let tier_label = a
                    .usage
                    .as_ref()
                    .map(|u| u.plan.clone())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| Some(a.plan_type.clone()));
                let (value_tier, score, reason) = classify_account_value(
                    active,
                    enrolled,
                    cooled,
                    tier_label.as_deref(),
                    remaining,
                    unlimited,
                    false,
                    weight,
                );
                profiles.push(AccountPriorityProfile {
                    platform: channel::QODER.to_string(),
                    account_id: id,
                    label,
                    active,
                    enrolled,
                    cooled,
                    tier_label,
                    remaining_quota_pct: remaining,
                    value_tier,
                    score,
                    requires_overseas_clean: overseas,
                    strict_purity_weight: weight,
                    reason,
                });
            }
        }
    }

    // 8. ZCode (Zai = overseas clean weight 1; Bigmodel = CN weight 0)
    if matches_plat(channel::ZCODE) {
        if let Ok(list) = gateway.zcode.list() {
            for a in list {
                let id = a.id.to_string();
                let label = a.label();
                let (enrolled, cooled) = state_of(channel::ZCODE, &id);
                let active =
                    a.enabled && a.status == ZcodeStatus::Active && (a.has_api_key || a.has_jwt);
                let overseas = a.provider == ZcodeProvider::Zai;
                let weight = if overseas { 1 } else { 0 };
                let is_coding = a.plan == ZcodePlan::CodingPlan;
                let tier_label = a
                    .family
                    .clone()
                    .or_else(|| Some(a.plan.as_str().to_string()));
                let (value_tier, score, reason) = classify_account_value(
                    active,
                    enrolled,
                    cooled,
                    tier_label.as_deref(),
                    None,
                    is_coding,
                    !is_coding,
                    weight,
                );
                let (ledger_credits, ledger_text) = ledger_of(channel::ZCODE, &id);
                let (value_tier, score, remaining_quota_pct, reason) = apply_ledger_credits(
                    active,
                    value_tier,
                    score,
                    reason,
                    ledger_credits,
                    ledger_text,
                );
                profiles.push(AccountPriorityProfile {
                    platform: channel::ZCODE.to_string(),
                    account_id: id,
                    label,
                    active,
                    enrolled,
                    cooled,
                    tier_label,
                    remaining_quota_pct,
                    value_tier,
                    score,
                    requires_overseas_clean: overseas,
                    strict_purity_weight: weight,
                    reason,
                });
            }
        }
    }

    // 9..19. 内置 11 个号池（Amazon Quick / Trae / WorkBuddy / KimiCode / Copilot / Doubao / Loomy / QuWork / Raccoon / CodeArts / CatPaw）+ 通用 Provider
    if let Ok(all_providers) = aetherhub_store::key_providers::list(&gateway.db) {
        for p in all_providers {
            let plat = p.api_format.builtin_pool_id().unwrap_or(channel::PROVIDER);
            if !matches_plat(plat) {
                continue;
            }
            let (enrolled, cooled) = state_of(plat, &p.id);
            let active = p.enabled;
            let (requires_overseas_clean, strict_purity_weight) = match plat {
                channel::AMAZON_QUICK | channel::COPILOT => (true, 1u8),
                channel::DOUBAO
                | channel::LOOMY
                | channel::QUWORK
                | channel::RACCOON
                | channel::CODEARTS
                | channel::CATPAW => (false, 0u8),
                channel::TRAE | channel::WORKBUDDY | channel::KIMICODE | channel::PROVIDER => {
                    let overseas = is_url_overseas_endpoint(&p.base_url, &p.name);
                    (overseas, if overseas { 1 } else { 0 })
                }
                _ => (false, 0u8),
            };
            let tier_label = Some(p.api_format.as_str().to_string());
            let (value_tier, score, reason) = classify_account_value(
                active,
                enrolled,
                cooled,
                tier_label.as_deref(),
                None,
                plat == channel::AMAZON_QUICK || plat == channel::COPILOT,
                false,
                strict_purity_weight,
            );
            let (ledger_credits, ledger_text) = ledger_of(plat, &p.id);
            let (value_tier, score, remaining_quota_pct, reason) = apply_ledger_credits(
                active,
                value_tier,
                score,
                reason,
                ledger_credits,
                ledger_text,
            );
            profiles.push(AccountPriorityProfile {
                platform: plat.to_string(),
                account_id: p.id,
                label: p.name,
                active,
                enrolled,
                cooled,
                tier_label,
                remaining_quota_pct,
                value_tier,
                score,
                requires_overseas_clean,
                strict_purity_weight,
                reason,
            });
        }
    }

    sort_profiles_descending(&mut profiles);
    profiles
}

// ---------------------------------------------------------------------------
// 两阶段确定性智能分配算法
// ---------------------------------------------------------------------------

fn sort_profiles_descending(profiles: &mut [AccountPriorityProfile]) {
    profiles.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| b.value_tier.cmp(&a.value_tier))
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| b.strict_purity_weight.cmp(&a.strict_purity_weight))
            .then_with(|| a.platform.cmp(&b.platform))
            .then_with(|| a.account_id.cmp(&b.account_id))
    });
}

#[derive(Debug, Clone)]
struct NodeMeta<'a> {
    node: &'a ProxyNode,
    grade_rank: u8,
    score: u8,
    latency_ms: u64,
    purity_rank: u8,
    exit_ip: Option<String>,
    country: Option<String>,
    is_restricted_geo: bool,
    cn_ok: Option<bool>,
}

impl<'a> NodeMeta<'a> {
    fn from_node(node: &'a ProxyNode) -> Self {
        let q = node.quality.as_ref();
        let country = q
            .and_then(|x| x.country.clone())
            .or_else(|| node.region.clone())
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty());
        let geo_high = q.is_some_and(|x| x.geo_risk.eq_ignore_ascii_case("high"));
        let is_restricted_geo = geo_high || is_restricted_geo_country(country.as_deref());
        let exit_ip = q
            .and_then(|x| x.exit_ip.clone())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            node,
            grade_rank: q.map(|x| x.grade.rank()).unwrap_or(3),
            score: q.map(|x| x.score).unwrap_or(55),
            latency_ms: q.and_then(|x| x.latency_ms).unwrap_or(500),
            purity_rank: q
                .map(|x| x.purity.rank())
                .unwrap_or(IpPurityClass::Unknown.rank()),
            exit_ip,
            country,
            is_restricted_geo,
            cn_ok: q.and_then(|x| x.services.cn),
        }
    }

    fn is_compatible_for(&self, account: &AccountPriorityProfile) -> bool {
        !(account.requires_overseas_clean && self.is_restricted_geo)
    }

    fn is_cn_preferred(&self) -> bool {
        self.is_restricted_geo
            || matches!(self.country.as_deref(), Some("CN" | "HK" | "MO"))
            || self.grade_rank <= NodeQualityGrade::C.rank()
    }
}

fn pick_best_phase1_node(
    account: &AccountPriorityProfile,
    pool: &[NodeMeta<'_>],
    used_exit_ips: &HashSet<String>,
) -> Option<usize> {
    let mut best_idx: Option<usize> = None;
    for (idx, cand) in pool.iter().enumerate() {
        if !cand.is_compatible_for(account) {
            continue;
        }
        let is_better = match best_idx {
            None => true,
            Some(prev_i) => {
                let prev = &pool[prev_i];
                compare_phase1_candidate(account, cand, prev, used_exit_ips)
                    == std::cmp::Ordering::Less
            }
        };
        if is_better {
            best_idx = Some(idx);
        }
    }
    best_idx
}

/// 返回 `Ordering::Less` 表示 `a` 比 `b` 更优。
fn compare_phase1_candidate(
    account: &AccountPriorityProfile,
    a: &NodeMeta<'_>,
    b: &NodeMeta<'_>,
    used_exit_ips: &HashSet<String>,
) -> std::cmp::Ordering {
    let a_distinct_ip = a
        .exit_ip
        .as_ref()
        .is_none_or(|ip| !used_exit_ips.contains(ip));
    let b_distinct_ip = b
        .exit_ip
        .as_ref()
        .is_none_or(|ip| !used_exit_ips.contains(ip));

    if !account.requires_overseas_clean {
        // 国内号池：优先吃 CN/HK/C 级节点，避免抢占稀缺的海外 S/A 住宅节点
        let a_cn_pref = a.is_cn_preferred();
        let b_cn_pref = b.is_cn_preferred();
        let a_cn_ok = match a.cn_ok {
            Some(true) => 2u8,
            None => 1u8,
            Some(false) => 0u8,
        };
        let b_cn_ok = match b.cn_ok {
            Some(true) => 2u8,
            None => 1u8,
            Some(false) => 0u8,
        };
        return b_cn_pref
            .cmp(&a_cn_pref)
            .then_with(|| b_distinct_ip.cmp(&a_distinct_ip))
            .then_with(|| b_cn_ok.cmp(&a_cn_ok))
            // 若被迫使用海外节点，优先消耗较低等级节点，留 S/A 给 Claude/ChatGPT
            .then_with(|| a.grade_rank.cmp(&b.grade_rank))
            .then_with(|| a.latency_ms.cmp(&b.latency_ms))
            .then_with(|| a.node.id.cmp(&b.node.id));
    }

    // 海外纯净账号：优先不同出口 IP -> 更高评级 -> 更纯净 IP -> 更高分 -> 更低延迟
    b_distinct_ip
        .cmp(&a_distinct_ip)
        .then_with(|| b.grade_rank.cmp(&a.grade_rank))
        .then_with(|| {
            if account.strict_purity_weight >= 2 {
                b.purity_rank.cmp(&a.purity_rank)
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .then_with(|| b.score.cmp(&a.score))
        .then_with(|| a.latency_ms.cmp(&b.latency_ms))
        .then_with(|| a.node.id.cmp(&b.node.id))
}

fn pick_best_phase2_overflow_node(
    account: &AccountPriorityProfile,
    overflow_pool: &[NodeMeta<'_>],
    overflow_loads: &HashMap<String, usize>,
    used_exit_ips: &HashSet<String>,
    max_per_node: usize,
) -> Option<usize> {
    let mut best_idx: Option<usize> = None;
    for (idx, cand) in overflow_pool.iter().enumerate() {
        if !cand.is_compatible_for(account) {
            continue;
        }
        let load = overflow_loads.get(&cand.node.id).copied().unwrap_or(0);
        if load >= max_per_node {
            continue;
        }
        let is_better = match best_idx {
            None => true,
            Some(prev_i) => {
                let prev = &overflow_pool[prev_i];
                let prev_load = overflow_loads.get(&prev.node.id).copied().unwrap_or(0);
                let cand_distinct = cand
                    .exit_ip
                    .as_ref()
                    .is_none_or(|ip| !used_exit_ips.contains(ip));
                let prev_distinct = prev
                    .exit_ip
                    .as_ref()
                    .is_none_or(|ip| !used_exit_ips.contains(ip));
                if !account.requires_overseas_clean {
                    prev.is_cn_preferred()
                        .cmp(&cand.is_cn_preferred())
                        .then_with(|| prev_distinct.cmp(&cand_distinct))
                        .then_with(|| load.cmp(&prev_load))
                        .then_with(|| cand.latency_ms.cmp(&prev.latency_ms))
                        .then_with(|| cand.node.id.cmp(&prev.node.id))
                        == std::cmp::Ordering::Less
                } else {
                    prev_distinct
                        .cmp(&cand_distinct)
                        .then_with(|| load.cmp(&prev_load))
                        .then_with(|| prev.grade_rank.cmp(&cand.grade_rank))
                        .then_with(|| prev.score.cmp(&cand.score))
                        .then_with(|| cand.latency_ms.cmp(&prev.latency_ms))
                        .then_with(|| cand.node.id.cmp(&prev.node.id))
                        == std::cmp::Ordering::Less
                }
            }
        };
        if is_better {
            best_idx = Some(idx);
        }
    }
    best_idx
}

/// 纯确定性两阶段智能分配函数（不依赖数据库或网络，便于完整单元测试）。
pub fn compute_smart_assignments(
    profiles: &[AccountPriorityProfile],
    nodes: &[ProxyNode],
    existing_bindings: &[AccountProxyBinding],
    options: &SmartAssignOptions,
) -> SmartAssignPlan {
    let target_plat = canonical_allocator_platform(&options.platform);
    let is_all = target_plat == "all";
    let in_scope_platform =
        |plat: &str| -> bool { is_all || canonical_allocator_platform(plat) == target_plat };

    let mut eligible_nodes: Vec<NodeMeta<'_>> = nodes
        .iter()
        .filter(|n| n.enabled)
        .filter(|n| {
            !options.skip_grade_f_nodes
                || n.quality.as_ref().map(|q| q.grade) != Some(NodeQualityGrade::F)
        })
        .map(NodeMeta::from_node)
        .collect();

    eligible_nodes.sort_by(|a, b| {
        b.grade_rank
            .cmp(&a.grade_rank)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| a.latency_ms.cmp(&b.latency_ms))
            .then_with(|| a.node.id.cmp(&b.node.id))
    });

    let eligible_ids: HashSet<&str> = eligible_nodes.iter().map(|n| n.node.id.as_str()).collect();

    let scope_profiles: Vec<AccountPriorityProfile> = profiles
        .iter()
        .filter(|p| in_scope_platform(&p.platform))
        .cloned()
        .collect();
    let total_accounts = scope_profiles.len();

    let mut warnings = Vec::new();
    if eligible_nodes.is_empty() {
        warnings.push("没有可用的健康启用代理节点，无法执行分配。".to_string());
        return SmartAssignPlan {
            bindings: existing_bindings.to_vec(),
            assigned: 0,
            total_accounts,
            enabled_nodes: 0,
            exclusive_assigned: 0,
            shared_overflow_assigned: 0,
            unassigned_due_to_cap: total_accounts,
            warnings,
        };
    }

    // 1. 保留作用域外的绑定，以及作用域内需要保留的绑定（UnboundOnly 保留有效绑定；SmartExclusive/RebalanceAll 按 preserve_manual 保留 Manual）
    let mut final_bindings: Vec<AccountProxyBinding> = Vec::new();
    let mut preserved_accounts: HashSet<(String, String)> = HashSet::new();
    let mut exclusive_occupied_node_ids: HashSet<String> = HashSet::new();
    let mut preserved_overflow_loads: HashMap<String, usize> = HashMap::new();
    let mut used_exit_ips: HashSet<String> = HashSet::new();
    let mut exclusive_exit_ips: HashSet<String> = HashSet::new();

    let node_ip_map: HashMap<&str, &str> = eligible_nodes
        .iter()
        .filter_map(|m| m.exit_ip.as_deref().map(|ip| (m.node.id.as_str(), ip)))
        .collect();

    for b in existing_bindings {
        let plat = canonical_allocator_platform(&b.platform);
        let acct = b.account_id.trim().to_string();
        if !in_scope_platform(&plat) {
            final_bindings.push(b.clone());
            if b.allocation_mode == BindingAllocationMode::SharedOverflow {
                *preserved_overflow_loads
                    .entry(b.node_id.clone())
                    .or_insert(0) += 1;
            } else {
                exclusive_occupied_node_ids.insert(b.node_id.clone());
                if let Some(ip) = node_ip_map.get(b.node_id.as_str()) {
                    exclusive_exit_ips.insert((*ip).to_string());
                }
            }
            if let Some(ip) = node_ip_map.get(b.node_id.as_str()) {
                used_exit_ips.insert((*ip).to_string());
            }
            continue;
        }
        let node_valid = eligible_ids.contains(b.node_id.as_str());
        let keep = match options.mode {
            AutoAssignMode::UnboundOnly => node_valid,
            AutoAssignMode::RebalanceAll | AutoAssignMode::SmartExclusive => {
                options.preserve_manual
                    && b.allocation_mode == BindingAllocationMode::Manual
                    && node_valid
            }
        };
        if keep {
            final_bindings.push(b.clone());
            preserved_accounts.insert((plat, acct));
            if b.allocation_mode == BindingAllocationMode::SharedOverflow {
                *preserved_overflow_loads
                    .entry(b.node_id.clone())
                    .or_insert(0) += 1;
            } else {
                exclusive_occupied_node_ids.insert(b.node_id.clone());
                if let Some(ip) = node_ip_map.get(b.node_id.as_str()) {
                    exclusive_exit_ips.insert((*ip).to_string());
                }
            }
            if let Some(ip) = node_ip_map.get(b.node_id.as_str()) {
                used_exit_ips.insert((*ip).to_string());
            }
        }
    }

    // 2. 收集待分配账号并按优先级排序
    let mut pending_accounts: Vec<AccountPriorityProfile> = scope_profiles
        .into_iter()
        .filter(|p| {
            !preserved_accounts.contains(&(
                canonical_allocator_platform(&p.platform),
                p.account_id.clone(),
            ))
        })
        .collect();
    sort_profiles_descending(&mut pending_accounts);

    // 3. 计算空闲可用节点池（Phase 1 严格使用零占用的纯空闲节点）
    let mut free_nodes: Vec<NodeMeta<'_>> = eligible_nodes
        .iter()
        .filter(|n| {
            !exclusive_occupied_node_ids.contains(&n.node.id)
                && !preserved_overflow_loads.contains_key(&n.node.id)
        })
        .cloned()
        .collect();

    let free_count = free_nodes.len();
    let pending_count = pending_accounts.len();
    let cap = options.max_accounts_per_overflow_node.max(1);
    let existing_overflow_spare: usize = eligible_nodes
        .iter()
        .filter(|n| !exclusive_occupied_node_ids.contains(&n.node.id))
        .filter_map(|n| preserved_overflow_loads.get(&n.node.id))
        .map(|&load| cap.saturating_sub(load))
        .sum();

    let high_value_count = pending_accounts
        .iter()
        .filter(|a| a.active && a.value_tier == AccountValueTier::HighValue)
        .count();

    if high_value_count > free_count {
        warnings.push(format!(
            "高价值账号数量（{high_value_count}）超过空闲代理节点数（{free_count}），建议补充 Clash Verge 多端口节点以保障高价值号 1:1 独享。"
        ));
    }

    // 计算 Phase 1 独享预算：
    // 1. 当高价值 + 标准付费账号数不超过空闲节点数时，两类付费号均享有 1:1 独享保护，
    //    仅将多余的空闲节点留给尾部低配额/免费账号做共享溢出；
    // 2. 若付费账号总数超过节点数，则退化为优先保护高价值号 1:1 独享，其余按分数尾部共享。
    let protected_count = pending_accounts
        .iter()
        .filter(|a| {
            a.active
                && matches!(
                    a.value_tier,
                    AccountValueTier::HighValue | AccountValueTier::Standard
                )
        })
        .count();

    let exclusive_budget = if pending_count <= free_count {
        pending_count
    } else if !options.allow_low_quota_overflow || cap <= 1 {
        free_count
    } else {
        let deficit = (pending_count - free_count).saturating_sub(existing_overflow_spare);
        let needed_overflow = if deficit == 0 {
            0
        } else {
            deficit.div_ceil(cap - 1)
        };
        let max_overflow = if protected_count <= free_count {
            free_count.saturating_sub(protected_count)
        } else {
            free_count.saturating_sub(high_value_count)
        };
        let overflow_reserve = needed_overflow.min(max_overflow);
        free_count.saturating_sub(overflow_reserve)
    };

    let split_at = exclusive_budget.min(pending_accounts.len());
    let (phase1_accounts, phase2_accounts) = pending_accounts.split_at(split_at);

    let mut exclusive_assigned = 0usize;
    let mut shared_overflow_assigned = 0usize;
    let mut unassigned_due_to_cap = 0usize;
    let mut geo_blocked_count = 0usize;

    // 4. Phase 1: 严格 1:1 独享分配
    for acct in phase1_accounts {
        if let Some(idx) = pick_best_phase1_node(acct, &free_nodes, &used_exit_ips) {
            let chosen = free_nodes.remove(idx);
            if let Some(ref ip) = chosen.exit_ip {
                used_exit_ips.insert(ip.clone());
                exclusive_exit_ips.insert(ip.clone());
            }
            final_bindings.push(AccountProxyBinding {
                platform: canonical_allocator_platform(&acct.platform),
                account_id: acct.account_id.clone(),
                node_id: chosen.node.id.clone(),
                allocation_mode: BindingAllocationMode::Exclusive,
                priority_score: Some(acct.score),
            });
            exclusive_assigned += 1;
        } else {
            unassigned_due_to_cap += 1;
            if acct.requires_overseas_clean && !free_nodes.is_empty() {
                geo_blocked_count += 1;
            }
        }
    }

    // 5. Phase 2: 低配额尾部共享溢出（使用 Phase 1 剩余空闲节点 + 既有未满的 SharedOverflow 节点，绝不碰 Exclusive/Manual 节点）
    let mut overflow_pool = free_nodes;
    let mut overflow_loads: HashMap<String, usize> = overflow_pool
        .iter()
        .map(|n| (n.node.id.clone(), 0usize))
        .collect();
    for node in &eligible_nodes {
        if exclusive_occupied_node_ids.contains(&node.node.id) {
            continue;
        }
        if let Some(&existing_load) = preserved_overflow_loads.get(&node.node.id) {
            if !overflow_loads.contains_key(&node.node.id) {
                overflow_loads.insert(node.node.id.clone(), existing_load);
                overflow_pool.push(node.clone());
            }
        }
    }

    for acct in phase2_accounts {
        if !options.allow_low_quota_overflow {
            unassigned_due_to_cap += 1;
            continue;
        }
        // 高价值账号绝不混入共享溢出池（若高价值账号多于总节点数，剩余高价值号显式报未分配警告）
        if acct.active && acct.value_tier == AccountValueTier::HighValue {
            unassigned_due_to_cap += 1;
            continue;
        }
        if let Some(idx) = pick_best_phase2_overflow_node(
            acct,
            &overflow_pool,
            &overflow_loads,
            &exclusive_exit_ips,
            cap,
        ) {
            let chosen = &overflow_pool[idx];
            *overflow_loads.entry(chosen.node.id.clone()).or_insert(0) += 1;
            final_bindings.push(AccountProxyBinding {
                platform: canonical_allocator_platform(&acct.platform),
                account_id: acct.account_id.clone(),
                node_id: chosen.node.id.clone(),
                allocation_mode: BindingAllocationMode::SharedOverflow,
                priority_score: Some(acct.score),
            });
            shared_overflow_assigned += 1;
        } else {
            unassigned_due_to_cap += 1;
            if acct.requires_overseas_clean
                && overflow_pool
                    .iter()
                    .any(|n| overflow_loads.get(&n.node.id).copied().unwrap_or(0) < cap)
            {
                geo_blocked_count += 1;
            }
        }
    }

    if geo_blocked_count > 0 {
        warnings.push(format!(
            "有 {geo_blocked_count} 个海外通道账号因仅剩 HK/CN/受限地区节点而跳过分配，请补充 US/JP/SG/TW/EU 节点。"
        ));
    }
    if unassigned_due_to_cap > 0 {
        warnings.push(format!(
            "共有 {unassigned_due_to_cap} 个账号达到单节点共享上限（每节点最多 {cap} 个）或无兼容节点而暂未分配。"
        ));
    }

    SmartAssignPlan {
        bindings: final_bindings,
        assigned: exclusive_assigned + shared_overflow_assigned,
        total_accounts,
        enabled_nodes: eligible_nodes.len(),
        exclusive_assigned,
        shared_overflow_assigned,
        unassigned_due_to_cap,
        warnings,
    }
}

/// 在真实网关上下文中执行智能分配并原子持久化至 SQLite + 同步出站代理池。
pub fn execute_smart_assign(
    gateway: &GatewayService,
    options: SmartAssignOptions,
) -> std::result::Result<AutoAssignOutcome, String> {
    let platform = if options.platform.trim().is_empty() {
        "all".to_string()
    } else {
        options.platform.trim().to_ascii_lowercase()
    };
    let mut normalized_opts = options;
    normalized_opts.platform = platform.clone();

    let profiles = collect_account_priority_profiles(gateway, &platform);
    let nodes = proxy_nodes::list_nodes(&gateway.db);
    let eligible_count = nodes
        .iter()
        .filter(|n| n.enabled)
        .filter(|n| {
            !normalized_opts.skip_grade_f_nodes
                || n.quality.as_ref().map(|q| q.grade) != Some(NodeQualityGrade::F)
        })
        .count();
    if eligible_count == 0 {
        return Err(
            "没有可用的启用代理节点（或所有启用节点均为 F 级），请先导入/启用可用节点后再智能分配。"
                .to_string(),
        );
    }

    let existing_bindings = proxy_nodes::list_bindings(&gateway.db);
    let plan = compute_smart_assignments(&profiles, &nodes, &existing_bindings, &normalized_opts);

    proxy_nodes::replace_bindings(&gateway.db, &plan.bindings).map_err(|e| e.to_string())?;
    gateway.sync_account_proxies();

    Ok(AutoAssignOutcome {
        platform,
        assigned: plan.assigned,
        total_accounts: plan.total_accounts,
        enabled_nodes: plan.enabled_nodes,
        bindings: plan.bindings,
        exclusive_assigned: plan.exclusive_assigned,
        shared_overflow_assigned: plan.shared_overflow_assigned,
        unassigned_due_to_cap: plan.unassigned_due_to_cap,
        warnings: plan.warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherhub_store::proxy_nodes::{ProxyNodeQuality, ServiceReachability};

    fn make_node(
        id: &str,
        country: &str,
        grade: NodeQualityGrade,
        score: u8,
        latency: u64,
        exit_ip: &str,
        purity: IpPurityClass,
    ) -> ProxyNode {
        let restricted = is_restricted_geo_country(Some(country));
        ProxyNode {
            id: id.into(),
            name: format!("{country}-{id}"),
            url: format!("socks5h://127.0.0.1:18{}", 100 + id.len()),
            region: Some(country.into()),
            enabled: true,
            note: None,
            created_at: "2026-12-23T00:00:00Z".into(),
            source: None,
            clash_proxy_name: None,
            clash_listener_port: None,
            quality: Some(ProxyNodeQuality {
                grade,
                score,
                latency_ms: Some(latency),
                exit_ip: Some(exit_ip.into()),
                country: Some(country.into()),
                colo: None,
                asn: None,
                org: None,
                purity,
                services: ServiceReachability {
                    openai: Some(!restricted),
                    claude: Some(!restricted),
                    google: Some(true),
                    cursor: Some(true),
                    cn: Some(restricted),
                },
                geo_risk: if restricted { "high" } else { "low" }.into(),
                checked_at: "2026-12-23T00:00:00Z".into(),
                summary: String::new(),
            }),
        }
    }

    fn make_profile(
        platform: &str,
        id: &str,
        tier: AccountValueTier,
        score: u32,
        overseas: bool,
        weight: u8,
    ) -> AccountPriorityProfile {
        AccountPriorityProfile {
            platform: platform.into(),
            account_id: id.into(),
            label: id.into(),
            active: tier != AccountValueTier::Inactive,
            enrolled: true,
            cooled: false,
            tier_label: None,
            remaining_quota_pct: Some(if tier == AccountValueTier::LowQuotaOverflow {
                10
            } else {
                90
            }),
            value_tier: tier,
            score,
            requires_overseas_clean: overseas,
            strict_purity_weight: weight,
            reason: String::new(),
        }
    }

    #[test]
    fn scenario_a_accounts_le_nodes_yields_100_percent_exclusive() {
        let nodes = vec![
            make_node(
                "n1",
                "US",
                NodeQualityGrade::S,
                95,
                110,
                "1.1.1.1",
                IpPurityClass::Residential,
            ),
            make_node(
                "n2",
                "JP",
                NodeQualityGrade::A,
                82,
                80,
                "2.2.2.2",
                IpPurityClass::Isp,
            ),
            make_node(
                "n3",
                "SG",
                NodeQualityGrade::B,
                68,
                90,
                "3.3.3.3",
                IpPurityClass::Datacenter,
            ),
        ];
        let profiles = vec![
            make_profile("claude", "c1", AccountValueTier::HighValue, 900, true, 3),
            make_profile("chatgpt", "g1", AccountValueTier::Standard, 500, true, 2),
            make_profile(
                "cursor",
                "u1",
                AccountValueTier::LowQuotaOverflow,
                180,
                true,
                1,
            ),
        ];
        let plan =
            compute_smart_assignments(&profiles, &nodes, &[], &SmartAssignOptions::default());
        assert_eq!(plan.exclusive_assigned, 3);
        assert_eq!(plan.shared_overflow_assigned, 0);
        assert_eq!(plan.unassigned_due_to_cap, 0);
        assert_eq!(plan.bindings.len(), 3);
        assert!(plan
            .bindings
            .iter()
            .all(|b| b.allocation_mode == BindingAllocationMode::Exclusive));
        // Claude 拿到 S 级节点 n1
        let c1 = plan.bindings.iter().find(|b| b.account_id == "c1").unwrap();
        assert_eq!(c1.node_id, "n1");
    }

    #[test]
    fn scenario_b_accounts_gt_nodes_keeps_high_value_strictly_exclusive_and_overflows_low_quota_only(
    ) {
        let nodes = vec![
            make_node(
                "n_s",
                "US",
                NodeQualityGrade::S,
                96,
                100,
                "10.0.0.1",
                IpPurityClass::Residential,
            ),
            make_node(
                "n_a",
                "JP",
                NodeQualityGrade::A,
                85,
                90,
                "10.0.0.2",
                IpPurityClass::Isp,
            ),
            make_node(
                "n_b",
                "SG",
                NodeQualityGrade::B,
                66,
                120,
                "10.0.0.3",
                IpPurityClass::Datacenter,
            ),
        ];
        let profiles = vec![
            make_profile("claude", "hv1", AccountValueTier::HighValue, 920, true, 3),
            make_profile("chatgpt", "hv2", AccountValueTier::HighValue, 860, true, 2),
            make_profile(
                "antigravity",
                "lq1",
                AccountValueTier::LowQuotaOverflow,
                190,
                true,
                2,
            ),
            make_profile(
                "cursor",
                "lq2",
                AccountValueTier::LowQuotaOverflow,
                170,
                true,
                1,
            ),
            make_profile(
                "kiro",
                "lq3",
                AccountValueTier::LowQuotaOverflow,
                150,
                true,
                1,
            ),
        ];
        let opts = SmartAssignOptions {
            max_accounts_per_overflow_node: 3,
            ..Default::default()
        };
        let plan = compute_smart_assignments(&profiles, &nodes, &[], &opts);
        assert_eq!(plan.exclusive_assigned, 2);
        assert_eq!(plan.shared_overflow_assigned, 3);
        assert_eq!(plan.unassigned_due_to_cap, 0);

        let hv1 = plan
            .bindings
            .iter()
            .find(|b| b.account_id == "hv1")
            .unwrap();
        let hv2 = plan
            .bindings
            .iter()
            .find(|b| b.account_id == "hv2")
            .unwrap();
        assert_eq!(hv1.node_id, "n_s");
        assert_eq!(hv1.allocation_mode, BindingAllocationMode::Exclusive);
        assert_eq!(hv2.node_id, "n_a");
        assert_eq!(hv2.allocation_mode, BindingAllocationMode::Exclusive);

        // 严格校验：没有任何低配额账号与 hv1/hv2 共用节点
        for lq_id in ["lq1", "lq2", "lq3"] {
            let b = plan
                .bindings
                .iter()
                .find(|b| b.account_id == lq_id)
                .unwrap();
            assert_eq!(b.allocation_mode, BindingAllocationMode::SharedOverflow);
            assert_eq!(b.node_id, "n_b");
        }
    }

    #[test]
    fn scenario_c_geo_separation_claude_never_gets_hk_cn_while_cn_pools_prefer_hk() {
        let nodes = vec![
            make_node(
                "us_s",
                "US",
                NodeQualityGrade::S,
                95,
                130,
                "20.0.0.1",
                IpPurityClass::Residential,
            ),
            make_node(
                "hk_c",
                "HK",
                NodeQualityGrade::C,
                55,
                30,
                "20.0.0.2",
                IpPurityClass::Residential,
            ),
        ];
        let profiles = vec![
            make_profile("doubao", "db1", AccountValueTier::HighValue, 800, false, 0),
            make_profile("claude", "cl1", AccountValueTier::Standard, 520, true, 3),
            make_profile(
                "chatgpt",
                "cg2",
                AccountValueTier::LowQuotaOverflow,
                180,
                true,
                2,
            ),
        ];
        let plan =
            compute_smart_assignments(&profiles, &nodes, &[], &SmartAssignOptions::default());
        // 虽然 Doubao 分数更高排前面，但国内号池优先拿 hk_c，把 us_s 留给 Claude
        let db1 = plan
            .bindings
            .iter()
            .find(|b| b.account_id == "db1")
            .unwrap();
        assert_eq!(db1.node_id, "hk_c");
        let cl1 = plan
            .bindings
            .iter()
            .find(|b| b.account_id == "cl1")
            .unwrap();
        assert_eq!(cl1.node_id, "us_s");
        // cg2 没有剩余海外兼容节点（us_s 已被 cl1 独享锁定，hk_c 受限），绝不分配至 hk_c
        assert!(plan.bindings.iter().all(|b| b.account_id != "cg2"));
        assert_eq!(plan.unassigned_due_to_cap, 1);
    }

    #[test]
    fn scenario_d_separates_duplicate_exit_ips_in_phase1() {
        let nodes = vec![
            make_node(
                "n1",
                "US",
                NodeQualityGrade::S,
                96,
                100,
                "99.99.99.1",
                IpPurityClass::Residential,
            ),
            make_node(
                "n2",
                "US",
                NodeQualityGrade::S,
                95,
                105,
                "99.99.99.1",
                IpPurityClass::Residential,
            ),
            make_node(
                "n3",
                "JP",
                NodeQualityGrade::A,
                85,
                95,
                "88.88.88.2",
                IpPurityClass::Isp,
            ),
        ];
        let profiles = vec![
            make_profile("claude", "c1", AccountValueTier::HighValue, 910, true, 3),
            make_profile("claude", "c2", AccountValueTier::HighValue, 900, true, 3),
        ];
        let plan =
            compute_smart_assignments(&profiles, &nodes, &[], &SmartAssignOptions::default());
        let b1 = plan.bindings.iter().find(|b| b.account_id == "c1").unwrap();
        let b2 = plan.bindings.iter().find(|b| b.account_id == "c2").unwrap();
        assert_eq!(b1.node_id, "n1");
        // n2 与 n1 出口 IP 重复，因此 Phase 1 应把 c2 分配到不同出口 IP 的 n3
        assert_eq!(b2.node_id, "n3");
    }

    #[test]
    fn scenario_e_honors_preserve_manual_bindings() {
        let nodes = vec![
            make_node(
                "n1",
                "US",
                NodeQualityGrade::S,
                95,
                100,
                "30.0.0.1",
                IpPurityClass::Residential,
            ),
            make_node(
                "n2",
                "JP",
                NodeQualityGrade::A,
                84,
                90,
                "30.0.0.2",
                IpPurityClass::Isp,
            ),
        ];
        let existing = vec![AccountProxyBinding {
            platform: "claude".into(),
            account_id: "manual_acc".into(),
            node_id: "n1".into(),
            allocation_mode: BindingAllocationMode::Manual,
            priority_score: None,
        }];
        let profiles = vec![
            make_profile(
                "claude",
                "manual_acc",
                AccountValueTier::LowQuotaOverflow,
                150,
                true,
                3,
            ),
            make_profile(
                "claude",
                "auto_acc",
                AccountValueTier::HighValue,
                920,
                true,
                3,
            ),
        ];
        let plan = compute_smart_assignments(
            &profiles,
            &nodes,
            &existing,
            &SmartAssignOptions {
                preserve_manual: true,
                ..Default::default()
            },
        );
        let manual = plan
            .bindings
            .iter()
            .find(|b| b.account_id == "manual_acc")
            .unwrap();
        assert_eq!(manual.node_id, "n1");
        assert_eq!(manual.allocation_mode, BindingAllocationMode::Manual);
        let auto = plan
            .bindings
            .iter()
            .find(|b| b.account_id == "auto_acc")
            .unwrap();
        assert_eq!(auto.node_id, "n2");
        assert_eq!(auto.allocation_mode, BindingAllocationMode::Exclusive);
    }

    #[test]
    fn scenario_f_enforces_overflow_cap_and_emits_warnings() {
        let nodes = vec![
            make_node(
                "n1",
                "US",
                NodeQualityGrade::S,
                95,
                100,
                "40.0.0.1",
                IpPurityClass::Residential,
            ),
            make_node(
                "n2",
                "JP",
                NodeQualityGrade::B,
                70,
                90,
                "40.0.0.2",
                IpPurityClass::Datacenter,
            ),
        ];
        let profiles = vec![
            make_profile("claude", "hv1", AccountValueTier::HighValue, 920, true, 3),
            make_profile(
                "cursor",
                "lq1",
                AccountValueTier::LowQuotaOverflow,
                190,
                true,
                1,
            ),
            make_profile(
                "cursor",
                "lq2",
                AccountValueTier::LowQuotaOverflow,
                180,
                true,
                1,
            ),
            make_profile(
                "cursor",
                "lq3",
                AccountValueTier::LowQuotaOverflow,
                170,
                true,
                1,
            ),
            make_profile(
                "cursor",
                "lq4",
                AccountValueTier::LowQuotaOverflow,
                160,
                true,
                1,
            ),
        ];
        let opts = SmartAssignOptions {
            max_accounts_per_overflow_node: 2,
            ..Default::default()
        };
        let plan = compute_smart_assignments(&profiles, &nodes, &[], &opts);
        // hv1 独享 n1，n2 最多装 2 个低配额号，剩余 2 个因上限未分配并产出告警
        assert_eq!(plan.exclusive_assigned, 1);
        assert_eq!(plan.shared_overflow_assigned, 2);
        assert_eq!(plan.unassigned_due_to_cap, 2);
        assert!(!plan.warnings.is_empty());
        assert_eq!(
            plan.bindings.iter().filter(|b| b.node_id == "n2").count(),
            2
        );
        assert_eq!(
            plan.bindings.iter().filter(|b| b.node_id == "n1").count(),
            1
        );
    }

    #[test]
    fn parses_daily_ledger_credits_and_routes_zero_quota_pool_account_to_overflow() {
        assert_eq!(
            parse_remaining_credits("剩余 1,280 积分（套餐 1,000 / 活动 280）"),
            Some(1280.0)
        );
        assert_eq!(parse_remaining_credits("0 积分"), Some(0.0));
        assert_eq!(parse_remaining_credits("已耗尽"), Some(0.0));
        assert_eq!(parse_remaining_credits("无限额度"), Some(f64::INFINITY));
        assert_eq!(parse_remaining_credits("1.5万"), Some(15000.0));
        assert_eq!(parse_remaining_credits("120 / 500"), Some(120.0));
        assert_eq!(parse_remaining_credits("5h 已用 80%"), None);

        // 模拟 3 个内置号池账号：1 个有余额 1200 积分 + 2 个 0 积分已耗尽账号，竞争 2 个代理节点（1 个 A 级 + 1 个 B 级）
        let base_tier = AccountValueTier::Standard;
        let base_score = 480;
        let (funded_tier, funded_score, funded_pct, funded_reason) = apply_ledger_credits(
            true,
            base_tier,
            base_score,
            "标准活跃账号".into(),
            parse_remaining_credits("剩余 1,200 积分"),
            Some("剩余 1,200 积分"),
        );
        assert!(funded_tier >= AccountValueTier::Standard);
        assert!(funded_score > base_score);
        assert_eq!(funded_pct, Some(100));

        let (zero_tier, zero_score, zero_pct, zero_reason) = apply_ledger_credits(
            true,
            base_tier,
            base_score,
            "标准活跃账号".into(),
            parse_remaining_credits("0 积分（已耗尽）"),
            Some("0 积分（已耗尽）"),
        );
        assert_eq!(zero_tier, AccountValueTier::LowQuotaOverflow);
        assert!(zero_score < base_score);
        assert_eq!(zero_pct, Some(0));

        let nodes = vec![
            make_node(
                "n_a",
                "US",
                NodeQualityGrade::A,
                88,
                90,
                "50.0.0.1",
                IpPurityClass::Isp,
            ),
            make_node(
                "n_b",
                "JP",
                NodeQualityGrade::B,
                65,
                110,
                "50.0.0.2",
                IpPurityClass::Datacenter,
            ),
        ];
        let profiles = vec![
            AccountPriorityProfile {
                platform: "workbuddy".into(),
                account_id: "wb_funded".into(),
                label: "WorkBuddy-1200".into(),
                active: true,
                enrolled: true,
                cooled: false,
                tier_label: Some("workbuddy".into()),
                remaining_quota_pct: funded_pct,
                value_tier: funded_tier,
                score: funded_score,
                requires_overseas_clean: true,
                strict_purity_weight: 1,
                reason: funded_reason,
            },
            AccountPriorityProfile {
                platform: "workbuddy".into(),
                account_id: "wb_zero_1".into(),
                label: "WorkBuddy-0-A".into(),
                active: true,
                enrolled: true,
                cooled: false,
                tier_label: Some("workbuddy".into()),
                remaining_quota_pct: zero_pct,
                value_tier: zero_tier,
                score: zero_score,
                requires_overseas_clean: true,
                strict_purity_weight: 1,
                reason: zero_reason.clone(),
            },
            AccountPriorityProfile {
                platform: "workbuddy".into(),
                account_id: "wb_zero_2".into(),
                label: "WorkBuddy-0-B".into(),
                active: true,
                enrolled: true,
                cooled: false,
                tier_label: Some("workbuddy".into()),
                remaining_quota_pct: zero_pct,
                value_tier: zero_tier,
                score: zero_score,
                requires_overseas_clean: true,
                strict_purity_weight: 1,
                reason: zero_reason,
            },
        ];

        let plan =
            compute_smart_assignments(&profiles, &nodes, &[], &SmartAssignOptions::default());
        assert_eq!(plan.exclusive_assigned, 1);
        assert_eq!(plan.shared_overflow_assigned, 2);

        let funded_b = plan
            .bindings
            .iter()
            .find(|b| b.account_id == "wb_funded")
            .unwrap();
        assert_eq!(funded_b.allocation_mode, BindingAllocationMode::Exclusive);
        assert_eq!(funded_b.node_id, "n_a");

        for z in ["wb_zero_1", "wb_zero_2"] {
            let zb = plan.bindings.iter().find(|b| b.account_id == z).unwrap();
            assert_eq!(zb.allocation_mode, BindingAllocationMode::SharedOverflow);
            assert_eq!(zb.node_id, "n_b");
        }
    }

    #[test]
    fn ignores_time_window_prefixes_and_computes_ratio_percentage_for_rem_over_lim() {
        // 时间窗口前缀（5h / 24h / 7d / 周）绝不误解析为剩余额度
        assert_eq!(parse_remaining_credits("5h 已用 5/50"), Some(45.0));
        assert_eq!(parse_remaining_credits("5h 已用 5"), None);
        assert_eq!(parse_remaining_credits("24h 已用 80%"), None);
        assert_eq!(parse_remaining_credits("7d 无明细"), None);
        assert_eq!(parse_remaining_credits("7d 剩余 88/100"), Some(88.0));
        assert_eq!(parse_remaining_credits("周 剩余 45/50"), Some(45.0));

        // rem/lim 比例：45/50 必须算出 90% 而非 45/1000 = 5%
        let summary = "5h 剩余 45/50（已用 5）｜周额度 剩余 88/100（已用 12）";
        let rem = parse_remaining_credits(summary);
        assert_eq!(rem, Some(45.0));
        let (tier, score, pct, _) = apply_ledger_credits(
            true,
            AccountValueTier::Standard,
            480,
            "标准活跃账号".into(),
            rem,
            Some(summary),
        );
        assert_eq!(tier, AccountValueTier::Standard);
        assert!(score > 480);
        assert_eq!(pct, Some(90));

        // 5h 已用 5/50 -> 推导剩余 45/50 = 90%
        let used_summary = "5h 已用 5/50";
        let (_, _, used_pct, _) = apply_ledger_credits(
            true,
            AccountValueTier::Standard,
            480,
            "标准活跃账号".into(),
            parse_remaining_credits(used_summary),
            Some(used_summary),
        );
        assert_eq!(used_pct, Some(90));

        // 耗尽比例：5h 已用 50/50 -> 0 剩余 -> LowQuotaOverflow 0%
        let depleted = "5h 已用 50/50";
        let (dep_tier, _, dep_pct, _) = apply_ledger_credits(
            true,
            AccountValueTier::Standard,
            480,
            "标准活跃账号".into(),
            parse_remaining_credits(depleted),
            Some(depleted),
        );
        assert_eq!(dep_tier, AccountValueTier::LowQuotaOverflow);
        assert_eq!(dep_pct, Some(0));
    }

    #[test]
    fn phase2_avoids_phase1_exit_ips_reuses_existing_overflow_loads_and_unifies_aliases() {
        // 1. 平台别名统一：grokbot -> cursor, gweb/gemini_web -> gemini-web, codex -> chatgpt
        assert_eq!(canonical_allocator_platform("grokbot"), channel::CURSOR);
        assert_eq!(canonical_allocator_platform("gweb"), channel::GEMINI_WEB);
        assert_eq!(
            canonical_allocator_platform("gemini_web"),
            channel::GEMINI_WEB
        );
        assert_eq!(canonical_allocator_platform("codex"), channel::CHATGPT);

        // 2. Phase 2 优先避开 Phase 1 独享已占用的出口 IP
        let nodes = vec![
            make_node(
                "n_p1",
                "US",
                NodeQualityGrade::S,
                95,
                100,
                "77.77.77.1",
                IpPurityClass::Residential,
            ),
            make_node(
                "n_dup_ip",
                "US",
                NodeQualityGrade::A,
                90,
                80,
                "77.77.77.1",
                IpPurityClass::Residential,
            ),
            make_node(
                "n_fresh_ip",
                "JP",
                NodeQualityGrade::B,
                70,
                120,
                "88.88.88.2",
                IpPurityClass::Datacenter,
            ),
        ];
        let profiles = vec![
            make_profile("claude", "hv1", AccountValueTier::HighValue, 920, true, 3),
            make_profile(
                "cursor",
                "lq1",
                AccountValueTier::LowQuotaOverflow,
                190,
                true,
                1,
            ),
            make_profile(
                "cursor",
                "lq2",
                AccountValueTier::LowQuotaOverflow,
                180,
                true,
                1,
            ),
            make_profile(
                "cursor",
                "lq3",
                AccountValueTier::LowQuotaOverflow,
                170,
                true,
                1,
            ),
            make_profile(
                "cursor",
                "lq4",
                AccountValueTier::LowQuotaOverflow,
                160,
                true,
                1,
            ),
            make_profile(
                "cursor",
                "lq5",
                AccountValueTier::LowQuotaOverflow,
                150,
                true,
                1,
            ),
        ];
        let opts = SmartAssignOptions {
            max_accounts_per_overflow_node: 3,
            ..Default::default()
        };
        let plan = compute_smart_assignments(&profiles, &nodes, &[], &opts);
        let hv1 = plan
            .bindings
            .iter()
            .find(|b| b.account_id == "hv1")
            .unwrap();
        assert_eq!(hv1.node_id, "n_p1");
        // Phase 2 的前 3 个低配额号（lq1..lq3）必须优先落到不同出口 IP 的 n_fresh_ip，
        // 即使 n_dup_ip 评级更高，也不能先污染 Phase 1 独享出口 IP 77.77.77.1。
        for id in ["lq1", "lq2", "lq3"] {
            let b = plan.bindings.iter().find(|b| b.account_id == id).unwrap();
            assert_eq!(
                b.node_id, "n_fresh_ip",
                "{id} should prefer distinct exit IP n_fresh_ip over n_dup_ip: {:?}",
                plan.bindings
            );
        }

        // 3. UnboundOnly 时，既有 SharedOverflow 节点的剩余配额可被继续利用，且不会碰 Exclusive 节点
        let existing = vec![
            AccountProxyBinding {
                platform: "claude".into(),
                account_id: "hv1".into(),
                node_id: "n_p1".into(),
                allocation_mode: BindingAllocationMode::Exclusive,
                priority_score: Some(920),
            },
            AccountProxyBinding {
                platform: "cursor".into(),
                account_id: "lq1".into(),
                node_id: "n_fresh_ip".into(),
                allocation_mode: BindingAllocationMode::SharedOverflow,
                priority_score: Some(180),
            },
        ];
        let nodes2 = vec![nodes[0].clone(), nodes[2].clone()];
        let profiles2 = vec![
            make_profile("claude", "hv1", AccountValueTier::HighValue, 920, true, 3),
            make_profile(
                "cursor",
                "lq1",
                AccountValueTier::LowQuotaOverflow,
                180,
                true,
                1,
            ),
            make_profile(
                "grokbot",
                "lq_new",
                AccountValueTier::LowQuotaOverflow,
                150,
                true,
                1,
            ),
        ];
        let opts2 = SmartAssignOptions {
            mode: AutoAssignMode::UnboundOnly,
            platform: "grokbot".into(),
            max_accounts_per_overflow_node: 2,
            ..Default::default()
        };
        let plan2 = compute_smart_assignments(&profiles2, &nodes2, &existing, &opts2);
        let new_b = plan2
            .bindings
            .iter()
            .find(|b| b.account_id == "lq_new")
            .expect("lq_new should fit into existing SharedOverflow node spare capacity");
        assert_eq!(new_b.node_id, "n_fresh_ip");
        assert_eq!(new_b.allocation_mode, BindingAllocationMode::SharedOverflow);
        assert_eq!(new_b.platform, channel::CURSOR);
    }
}
