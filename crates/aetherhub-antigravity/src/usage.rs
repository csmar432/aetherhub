//! Google 反重力额度状态与用量线索。

use crate::model::{AntigravityUsage, QuotaGroup};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// 配额枯竭阈值（0.5%）：上游在剩余接近 0~1% 时就会开始返回 `QUOTA_EXHAUSTED`。
const EXHAUSTED_FRACTION: f64 = 0.005;

pub fn quota_hint(usage: Option<&AntigravityUsage>) -> (Option<f64>, bool) {
    let Some(u) = usage else {
        return (None, false);
    };
    if u.last_status.as_deref() == Some("forbidden") {
        return (Some(100.0), true);
    }

    if !u.quota_groups.is_empty() {
        let non_argon: Vec<&QuotaGroup> = u
            .quota_groups
            .iter()
            .filter(|g| !g.display_name.to_ascii_lowercase().contains("argon"))
            .collect();
        let groups: Vec<&QuotaGroup> = if non_argon.is_empty() {
            u.quota_groups.iter().collect()
        } else {
            non_argon
        };

        let mut all_tracked_fractions = Vec::new();
        let mut tracked_group_count = 0usize;
        let mut exhausted_group_count = 0usize;

        for group in groups {
            let group_windows: Vec<f64> = group
                .buckets
                .iter()
                .filter(|b| is_tracked_window(&b.window))
                .map(|b| b.remaining_fraction)
                .collect();
            if group_windows.is_empty() {
                continue;
            }
            tracked_group_count += 1;
            if group_windows.iter().any(|&f| f <= EXHAUSTED_FRACTION) {
                exhausted_group_count += 1;
            }
            all_tracked_fractions.extend(group_windows);
        }

        if !all_tracked_fractions.is_empty() {
            let min = all_tracked_fractions.into_iter().fold(1.0_f64, f64::min);
            let used = ((1.0 - min).clamp(0.0, 1.0) * 100.0).clamp(0.0, 100.0);
            let all_exhausted =
                tracked_group_count > 0 && exhausted_group_count == tracked_group_count;
            return (Some(used), all_exhausted);
        }
    }

    let exhausted = u.remaining_requests.map(|r| r <= 0).unwrap_or(false)
        || u.percent_used.map(|p| p >= 100.0).unwrap_or(false);

    (u.percent_used, exhausted)
}

pub fn is_five_hour(window: &str) -> bool {
    let lower = window.to_ascii_lowercase();
    lower.contains("5h") || lower.contains("5-h") || lower == "5"
}

pub fn is_weekly(window: &str) -> bool {
    let lower = window.to_ascii_lowercase();
    lower.contains("week") || lower.contains("7d") || lower.contains("7-d")
}

pub fn is_tracked_window(window: &str) -> bool {
    is_five_hour(window) || is_weekly(window)
}

/// 按目标模型所属配额家族（`Argon` 准入桶 / `Claude & GPT` 3P 桶 / `Gemini` 通用桶）
/// 检查 `5h` 与 `weekly` 双窗口是否已耗尽且仍在未来重置期内；若已耗尽返回恢复毫秒时间戳。
///
/// 这样单家族耗尽（例如 Claude 周额度归零但 Gemini 充足，或 Pro 号 Argon 归零但 Flash 充足）
/// 只会让该模型秒级绕行到下一个号，不会误杀该账号健康的其他模型家族。
pub fn family_exhausted_reset_ms(
    usage: Option<&AntigravityUsage>,
    model: &str,
    now_ms: i64,
) -> Option<i64> {
    let u = usage?;
    let lower = model.to_ascii_lowercase();
    let wants_argon = lower.contains("argon");
    let wants_3p = lower.starts_with("claude") || lower.starts_with("gpt");

    let mut latest_reset: Option<i64> = None;
    let record = |slot: &mut Option<i64>, iso: Option<&str>| {
        if let Some(ts) = iso.and_then(parse_rfc3339_ms).filter(|&ts| ts > now_ms) {
            *slot = Some(slot.map_or(ts, |prev| prev.max(ts)));
        }
    };

    for group in &u.quota_groups {
        let gname = group.display_name.to_ascii_lowercase();
        let is_argon_group = gname.contains("argon");
        let is_gemini_group = gname.contains("gemini") && !is_argon_group;
        let is_3p_group = !is_argon_group && !is_gemini_group;

        // Argon 高低档均受 Argon 准入桶硬门控（argon == 0 时连 argon-high / argon-xhigh 也会 429）；
        // 同时 argon-high / argon-xhigh 还会扣减通用 Gemini 池。
        let matches = if wants_argon {
            is_argon_group
                || ((lower.contains("-high") || lower.contains("-xhigh")) && is_gemini_group)
        } else if wants_3p {
            is_3p_group
        } else {
            is_gemini_group
        };
        if !matches {
            continue;
        }
        for bucket in &group.buckets {
            if is_tracked_window(&bucket.window) && bucket.remaining_fraction <= EXHAUSTED_FRACTION
            {
                record(
                    &mut latest_reset,
                    bucket.reset_time.as_deref().or(u.resets_at.as_deref()),
                );
            }
        }
    }

    if wants_argon && latest_reset.is_none() {
        for mb in &u.model_buckets {
            let mid = mb.model_id.to_ascii_lowercase();
            if mid.contains("argon")
                && !mid.ends_with("-disabled")
                && mb.remaining_fraction <= EXHAUSTED_FRACTION
            {
                record(
                    &mut latest_reset,
                    mb.reset_time.as_deref().or(u.resets_at.as_deref()),
                );
            }
        }
    }

    latest_reset
}

/// 解析 429 报错，判断是否为配额耗尽。账号卡片用它看快照。
/// 调度不要用它把整个号移出接力：429 按模型冷却，见 [`model_cooldown_ms`]。
pub fn is_quota_exhausted(status: u16, error_body: &str) -> bool {
    if is_waf_bare_429(status, error_body) {
        return false;
    }
    if status == 429 {
        return true;
    }
    error_body.contains("RESOURCE_EXHAUSTED")
        || error_body.contains("quota exceeded")
        || error_body.contains("Quota exceeded")
}

/// 识别 Cloud Code WAF 系统提示词特征拦截导致的「假性裸 429」（CPA #7768 / #7904）。
///
/// 特征：HTTP 429，无 `ErrorInfo`（无 `QUOTA_EXHAUSTED` / `RATE_LIMIT_EXCEEDED`）、
/// 无 `RetryInfo`（无 `retryDelay`）、无 `quotaResetTimeStamp` / `quotaResetDelay`，
/// 仅有一句宽泛的 `"Resource has been exhausted"`（如 `"Resource has been exhausted (e.g. check quota)."`）。
/// 绝不能把这种请求轮询重放到池内其他账号，否则会把风控标记传染给全池引发连坐 `403 TOS_VIOLATION`。
pub fn is_waf_bare_429(status: u16, error_body: &str) -> bool {
    if status != 429 {
        return false;
    }
    let has_quota_detail = error_body.contains("retryDelay")
        || error_body.contains("quotaResetTimeStamp")
        || error_body.contains("quotaResetDelay")
        || error_body.contains("QUOTA_EXHAUSTED")
        || error_body.contains("RATE_LIMIT_EXCEEDED")
        || error_body.contains("Individual quota reached")
        || error_body.contains("Quota exceeded")
        || error_body.contains("quota exceeded");
    !has_quota_detail && error_body.contains("Resource has been exhausted")
}

/// 识别 Google 全局算力池满载（`503/529/429` + `MODEL_CAPACITY_EXHAUSTED`）。
/// 这是 Google TPU 集群侧拥塞，与具体账号无关，不应扣减账号健康度。
pub fn is_model_capacity_exhausted(status: u16, error_body: &str) -> bool {
    (status == 503 || status == 529 || status == 429 || status == 0)
        && (error_body.contains("MODEL_CAPACITY_EXHAUSTED")
            || error_body.contains("No capacity available for model"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForbiddenKind {
    /// `reason: "TOS_VIOLATION"` —— 账号推理权限被永久封禁，需立刻停用单号并触发全池熔断防连坐。
    TosViolation { appeal_url: Option<String> },
    /// `reason: "VALIDATION_REQUIRED"` —— Google 安全风控要求网页/手机验证（可恢复），仅隔离当前号。
    ValidationRequired { validation_url: Option<String> },
    /// 当前套餐档位无权访问该模型（如 Free/Pro 请求 Ultra 独占模型），应按 `ModelUnsupported` 换号。
    ModelEntitlement,
    /// GCP 项目未启用 Cloud AI Companion API 或项目级权限不足，按 `Forbidden` 换号。
    ProjectForbidden,
}

pub fn classify_403(error_body: &str) -> ForbiddenKind {
    if error_body.contains("TOS_VIOLATION") || error_body.contains("violation of Terms of Service")
    {
        return ForbiddenKind::TosViolation {
            appeal_url: extract_json_field(error_body, &["appeal_url", "appealUrl"]),
        };
    }
    if error_body.contains("VALIDATION_REQUIRED")
        || error_body.contains("Verify your account")
        || error_body.contains("validation_url")
    {
        return ForbiddenKind::ValidationRequired {
            validation_url: extract_json_field(error_body, &["validation_url", "validationUrl"]),
        };
    }
    let lower = error_body.to_ascii_lowercase();
    if lower.contains("cloud ai companion api has not been used")
        || lower.contains("service_disabled")
        || lower.contains("project_denied")
    {
        return ForbiddenKind::ProjectForbidden;
    }
    if lower.contains("model")
        || lower.contains("tier")
        || lower.contains("not available")
        || lower.contains("not supported for this account")
        || lower.contains("does not have access")
        || lower.contains("entitlement")
    {
        return ForbiddenKind::ModelEntitlement;
    }
    ForbiddenKind::ProjectForbidden
}

/// 识别提示词/安全策略拒绝型错误（无 `retryDelay`，含内容安全/拦截标记）。
/// 此类请求若按 429 换号重放，会把毒化 Prompt 依次打遍健康号池导致连坐封号（CPA #6766）。
pub fn is_prompt_rejection(error_body: &str) -> bool {
    if parse_retry_delay_ms(error_body).is_some() || parse_reset_timestamp_ms(error_body).is_some()
    {
        return false;
    }
    let upper = error_body.to_ascii_uppercase();
    upper.contains("PROHIBITED_CONTENT")
        || upper.contains("PROMPT_BLOCKED")
        || upper.contains("CONTENT_FILTER")
        || upper.contains("SAFETY")
        || upper.contains("BLOCKLIST")
        || upper.contains("SPII")
}

/// 这个错误应该让「这个号 + 这个模型」冷却多久。
///
/// 401/403 不在这里，那是整个号的授权问题。429 和配额耗尽只挡住当前模型，
/// 同一个号的其他模型还可以接；安全/策略拦截与 WAF 裸 429 不冷却号也不换号。
pub fn model_cooldown_ms(status: u16, error_body: &str) -> Option<u64> {
    if status == 401
        || status == 403
        || is_prompt_rejection(error_body)
        || is_waf_bare_429(status, error_body)
        || is_model_capacity_exhausted(status, error_body)
    {
        return None;
    }
    let quota_words = error_body.contains("RESOURCE_EXHAUSTED")
        || error_body.to_ascii_lowercase().contains("quota");
    if status != 429 && !quota_words {
        return None;
    }
    if let Some(reset_at) = parse_reset_timestamp_ms(error_body) {
        let now_ms = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        if reset_at > now_ms {
            let delta = (reset_at - now_ms) as u64;
            // 周配额最长锁 8 天，避免异常时间戳永久锁死。
            return Some(delta.clamp(1_000, 8 * 24 * 3_600_000));
        }
    }
    let wait = parse_retry_delay_ms(error_body).unwrap_or(60_000);
    Some(wait.min(8 * 24 * 3_600_000))
}

/// 从 `quotaResetTimeStamp`（RFC3339）里提取精确恢复时刻（Unix 毫秒）。
pub fn parse_reset_timestamp_ms(body: &str) -> Option<i64> {
    let iso = extract_json_field(body, &["quotaResetTimeStamp", "resetTime"])?;
    parse_rfc3339_ms(&iso)
}

fn parse_rfc3339_ms(iso: &str) -> Option<i64> {
    let dt = OffsetDateTime::parse(iso.trim(), &Rfc3339).ok()?;
    Some((dt.unix_timestamp_nanos() / 1_000_000) as i64)
}

fn extract_json_field(body: &str, keys: &[&str]) -> Option<String> {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(found) = find_key_recursive(&val, keys) {
            return Some(found);
        }
    }
    for key in keys {
        let needle = format!("\"{key}\"");
        if let Some(idx) = body.find(&needle) {
            let rest = &body[idx + needle.len()..];
            let colon = rest.find(':')?;
            let after = rest[colon + 1..].trim_start();
            if let Some(stripped) = after.strip_prefix('"') {
                let end = stripped.find('"')?;
                let val = stripped[..end].trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn find_key_recursive(val: &Value, keys: &[&str]) -> Option<String> {
    match val {
        Value::Object(map) => {
            for k in keys {
                if let Some(s) = map.get(*k).and_then(Value::as_str).map(str::trim) {
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
            for child in map.values() {
                if let Some(found) = find_key_recursive(child, keys) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|child| find_key_recursive(child, keys)),
        _ => None,
    }
}

/// 从 `retryDelay` / `quotaResetDelay`（`"12s"` / `"42h10m"`）或 `"seconds": 12` 里读等待时间。
pub fn parse_retry_delay_ms(body: &str) -> Option<u64> {
    for key in ["quotaResetDelay", "retryDelay"] {
        if let Some(tail) = body.split(key).nth(1) {
            if let Some(ms) = duration_after(tail) {
                return Some(ms);
            }
        }
    }
    if let Some(idx) = body.find("\"seconds\"") {
        let rest = &body[idx + "\"seconds\"".len()..];
        let digits: String = rest
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let seconds = digits.parse::<u64>().ok()?;
        return seconds.checked_mul(1000);
    }
    None
}

fn duration_after(tail: &str) -> Option<u64> {
    let start = tail.find(|c: char| c.is_ascii_digit())?;
    let mut rest = &tail[start..];
    let mut total_ms = 0.0_f64;
    let mut matched = false;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let number: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        if !number.bytes().any(|b| b.is_ascii_digit()) {
            break;
        }
        let Ok(val) = number.parse::<f64>() else {
            if matched {
                break;
            }
            return None;
        };
        if val < 0.0 {
            return None;
        }
        rest = &rest[number.len()..];
        let trimmed = rest.trim_start();
        let (factor, unit_len) = if trimmed
            .as_bytes()
            .get(..2)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"ms"))
        {
            (1.0, 2)
        } else if trimmed.starts_with(['d', 'D']) {
            (86_400_000.0, 1)
        } else if trimmed.starts_with(['h', 'H']) {
            (3_600_000.0, 1)
        } else if trimmed.starts_with(['m', 'M']) {
            (60_000.0, 1)
        } else if trimmed.starts_with(['s', 'S']) {
            (1_000.0, 1)
        } else if !matched {
            (1_000.0, 0)
        } else {
            break;
        };
        total_ms += val * factor;
        matched = true;
        if unit_len == 0 {
            break;
        }
        rest = &trimmed[unit_len..];
    }
    matched.then_some(total_ms as u64)
}

/// 解析 401/403 报错，判断是否为凭证失效。
pub fn is_auth_expired(status: u16, error_body: &str) -> bool {
    if status == 401 {
        return true;
    }
    status == 403
        && (error_body.contains("ACCESS_TOKEN_EXPIRED")
            || error_body.contains("invalid_grant")
            || error_body.contains("UNAUTHENTICATED"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_is_per_model_and_auth_is_not() {
        assert_eq!(
            model_cooldown_ms(429, r#"{"retryDelay":"12s"}"#),
            Some(12_000)
        );
        assert_eq!(
            model_cooldown_ms(429, r#"{"error":{"details":[{"retryDelay":"2m"}]}}"#),
            Some(120_000)
        );
        assert!(model_cooldown_ms(401, "invalid_grant").is_none());
        assert!(model_cooldown_ms(403, "ACCESS_TOKEN_EXPIRED").is_none());
        assert_eq!(model_cooldown_ms(429, "RESOURCE_EXHAUSTED"), Some(60_000));
        assert!(model_cooldown_ms(429, r#"{"reason":"PROHIBITED_CONTENT"}"#).is_none());
        assert!(
            is_waf_bare_429(
                429,
                r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#
            ),
            "无 ErrorInfo / RetryInfo 的裸 429 应识别为 WAF 拦截，禁止换号扩散"
        );
        assert!(model_cooldown_ms(
            429,
            r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#
        )
        .is_none());
        assert!(!is_waf_bare_429(
            429,
            r#"{"error":{"code":429,"message":"Resource has been exhausted","details":[{"reason":"QUOTA_EXHAUSTED"}]}}"#
        ));
    }

    #[test]
    fn quota_hint_tracks_weekly_windows_and_per_family_isolation() {
        use crate::model::{QuotaGroup, QuotaWindow};

        // 1. Free 账号单组 Gemini：5h 还有 100%，但 weekly 为 0% -> 整号已耗尽！
        let free_weekly_zero = AntigravityUsage {
            tier: Some("FREE".into()),
            quota_groups: vec![QuotaGroup {
                display_name: "Gemini".into(),
                buckets: vec![
                    QuotaWindow {
                        window: "5h".into(),
                        remaining_fraction: 1.0,
                        percent_remaining: 100,
                        reset_time: None,
                    },
                    QuotaWindow {
                        window: "weekly".into(),
                        remaining_fraction: 0.0,
                        percent_remaining: 0,
                        reset_time: Some("2099-01-01T00:00:00Z".into()),
                    },
                ],
            }],
            ..Default::default()
        };
        let (used, exhausted) = quota_hint(Some(&free_weekly_zero));
        assert_eq!(used, Some(100.0));
        assert!(exhausted, "单组账号周配额归零时必须标记整号耗尽");

        // 2. Pro 账号双组：Claude 周额度归零，但 Gemini 剩余 80% -> 整号未死，但 Claude 家族预检拦截！
        let pro_partial = AntigravityUsage {
            tier: Some("PRO".into()),
            quota_groups: vec![
                QuotaGroup {
                    display_name: "Gemini".into(),
                    buckets: vec![QuotaWindow {
                        window: "5h".into(),
                        remaining_fraction: 0.8,
                        percent_remaining: 80,
                        reset_time: None,
                    }],
                },
                QuotaGroup {
                    display_name: "Claude".into(),
                    buckets: vec![QuotaWindow {
                        window: "weekly".into(),
                        remaining_fraction: 0.0,
                        percent_remaining: 0,
                        reset_time: Some("2099-01-01T00:00:00Z".into()),
                    }],
                },
            ],
            ..Default::default()
        };
        let (used2, exhausted2) = quota_hint(Some(&pro_partial));
        assert_eq!(used2, Some(100.0));
        assert!(
            !exhausted2,
            "仅 Claude 耗尽而 Gemini 健康时，不应把整个 Pro 号从池中摘除"
        );
        assert!(family_exhausted_reset_ms(
            Some(&pro_partial),
            "claude-sonnet-4-6",
            1_700_000_000_000
        )
        .is_some());
        assert!(family_exhausted_reset_ms(
            Some(&pro_partial),
            "gemini-3.8-flash-high",
            1_700_000_000_000
        )
        .is_none());
    }

    #[test]
    fn classifies_403_variants_and_capacity_exhaustion() {
        assert_eq!(
            classify_403(
                r#"{"error":{"details":[{"reason":"TOS_VIOLATION","metadata":{"appeal_url":"https://support.google.com/legal"}}],"message":"violation of Terms of Service"}}"#
            ),
            ForbiddenKind::TosViolation {
                appeal_url: Some("https://support.google.com/legal".into())
            }
        );
        assert_eq!(
            classify_403(
                r#"{"error":{"details":[{"reason":"VALIDATION_REQUIRED","metadata":{"validation_url":"https://accounts.google.com/signin/continue"}}],"message":"Verify your account"}}"#
            ),
            ForbiddenKind::ValidationRequired {
                validation_url: Some("https://accounts.google.com/signin/continue".into())
            }
        );
        assert_eq!(
            classify_403(
                r#"{"error":{"message":"Model claude-opus-5-5-high is not available for your tier"}}"#
            ),
            ForbiddenKind::ModelEntitlement
        );
        assert_eq!(
            classify_403(r#"{"error":{"message":"Cloud AI Companion API has not been used"}}"#),
            ForbiddenKind::ProjectForbidden
        );
        assert!(is_model_capacity_exhausted(
            503,
            r#"{"error":{"details":[{"reason":"MODEL_CAPACITY_EXHAUSTED"}]}}"#
        ));
    }
}
