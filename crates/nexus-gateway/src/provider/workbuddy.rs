//! 腾讯 WorkBuddy / CodeBuddy 原生协议适配。
//!
//! 协议出处：`niyouqianma/workbuddy2api-hub`（`wb_identity.py`、`wb_accounts.py`），
//! 基于 WorkBuddy 独立桌面客户端 5.9.4（国际版 `www.workbuddy.ai`）与 5.11.3（国内版
//! `copilot.tencent.com` / `www.workbuddy.cn`）抓包与解包核对：
//!
//! - 鉴权头：`Authorization: Bearer <accessToken>` + 可选 `X-User-Id`（若用户输入
//!   `<token>::<uid>` 或 JWT 内含 `uid`/`sub`，自动提取）；
//! - 身份头：`X-IDE-Type: WorkBuddy`、`X-IDE-Name: WorkBuddy`、`X-IDE-Version`、
//!   `X-Product: SaaS`、`X-Agent-Intent: craft`、`X-Agent-Purpose: conversation`、
//!   `X-Agent-Type: main` 与对应版本的 `User-Agent`；
//! - 会话头族：`X-Conversation-ID`（带连字符 UUID）、`X-Conversation-Request-ID`、
//!   `X-Conversation-Message-ID`、`X-Root-Request-ID`（32 位无连字符 hex），
//!   缺失会触发上游 400 / code `11-128`（`conversation id missing`）。

use crate::error::{UpstreamError, UpstreamKind};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// 11140 账号受限单号冷却时长：24 小时（绝不连坐整池）。
pub const RESTRICTED_ACCOUNT_COOLDOWN_SECS: i64 = 86_400;
/// 11158 免费号模型门控单号×模型冷却时长：24 小时（不罚整个账号）。
pub const ENTITLEMENT_MODEL_COOLDOWN_SECS: i64 = 86_400;

/// 兼容旧配置包的已知废弃 / 免费受限模型别名映射。
pub fn rewrite_legacy_model(model: &str) -> &str {
    let trimmed = model.trim();
    if trimmed.eq_ignore_ascii_case("hy3") || trimmed.eq_ignore_ascii_case("hy4-preview-f") {
        "hy4flash-free"
    } else {
        trimmed
    }
}

/// 从 WorkBuddy JWT payload 解析 `exp`（Unix 秒）。
/// 优先信任 JWT 自身 `exp`，避免外部导出文件错误的 `expiresAt=0` 引发误刷新吊销。
pub fn jwt_exp_unix(raw_key: &str) -> Option<i64> {
    let (token, _) = parse_token_and_uid(raw_key);
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    v.get("exp").and_then(|x| x.as_i64())
}

/// 只读判断 WorkBuddy 访问令牌是否已过期（不触发刷新，防止上游吊销会话）。
/// 非 JWT 格式或不含 `exp` 时保守返回 `false`（交给上游判定）。
pub fn is_token_expired(raw_key: &str, skew_secs: i64) -> bool {
    let Some(exp) = jwt_exp_unix(raw_key) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    now + skew_secs >= exp
}

/// 识别 WorkBuddy 专属业务错误码（11140 / 11158 / 11102）：
/// - `11140`：账号风控受限 → 仅该号冷却 24 小时，绝不停整池，立即接力下一个号；
/// - `11158`：免费号无权调用该 PRO 模型 → 仅 `(该号, 该模型)` 冷却 24 小时，不罚整个号；
/// - `11102`：模型已下架/不存在 → 标记 `ModelUnsupported`。
pub fn classify_workbuddy_error(name: &str, status: u16, body: &str) -> Option<UpstreamError> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let has_code = |code: &str| {
        body.contains(&format!("\"code\":{code}"))
            || body.contains(&format!("\"code\": {code}"))
            || body.contains(&format!("\"code\":\"{code}\""))
            || body.contains(&format!("\"code\": \"{code}\""))
            || body.contains(&format!("code={code}"))
            || body.contains(&format!(" {code} "))
    };
    if has_code("11140") {
        return Some(
            UpstreamError::new(
                UpstreamKind::Quota,
                status.max(429),
                format!("WorkBuddy 账号「{name}」触发 11140 受限，已单号冷却 24h 并自动接力其他号"),
            )
            .with_reset_at_ms(now_ms + RESTRICTED_ACCOUNT_COOLDOWN_SECS * 1000),
        );
    }
    if has_code("11158") {
        return Some(
            UpstreamError::new(
                UpstreamKind::ModelUnsupported,
                status.max(403),
                format!("WorkBuddy 账号「{name}」触发 11158（免费号无权使用该模型），已对该模型门控并自动切号"),
            )
            .with_reset_at_ms(now_ms + ENTITLEMENT_MODEL_COOLDOWN_SECS * 1000),
        );
    }
    if has_code("11102") {
        return Some(UpstreamError::new(
            UpstreamKind::ModelUnsupported,
            status.max(400),
            format!("WorkBuddy 账号「{name}」返回 11102：上游模型已下架或不存在"),
        ));
    }
    None
}

pub const CN_REALM_MARKERS: &[&str] = &["copilot.tencent.com", "codebuddy.cn", "workbuddy.cn"];

const DESKTOP_VERSION_INTL: &str = "5.9.4";
const DESKTOP_UA_INTL: &str = "WorkBuddy/5.9.4 workbuddy-ai/5.9.4 CLI/2.165.0";
const DESKTOP_VERSION_CN: &str = "5.11.3";
const DESKTOP_UA_CN: &str = "WorkBuddy/5.11.3 WorkBuddy/5.11.3 CLI/2.176.0";

/// 根据 base_url 判断是否走国内版 WorkBuddy 身份头。
pub fn is_cn_realm(base_url: &str) -> bool {
    let lower = base_url.to_ascii_lowercase();
    CN_REALM_MARKERS.iter().any(|m| lower.contains(m))
}

/// 拆解 `<access_token>` 或 `<access_token>::<user_id>`；未显式提供 uid 时尝试从 JWT payload 提取。
pub fn parse_token_and_uid(raw_key: &str) -> (String, Option<String>) {
    let trimmed = raw_key.trim();
    if let Some((tok, uid)) = trimmed.split_once("::") {
        let token = tok.trim().to_string();
        let uid = uid.trim();
        let uid_opt = if uid.is_empty() {
            extract_jwt_uid(&token)
        } else {
            Some(uid.to_string())
        };
        return (token, uid_opt);
    }
    let token = trimmed.to_string();
    let uid = extract_jwt_uid(&token);
    (token, uid)
}

fn extract_jwt_uid(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    for key in ["uid", "user_id", "userId", "sub"] {
        if let Some(s) = v
            .get(key)
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

/// 组装发往 WorkBuddy 上游的完整身份与会话请求头。
pub fn build_headers(base_url: &str, raw_key: &str) -> Vec<(String, String)> {
    let (token, uid) = parse_token_and_uid(raw_key);
    let cn = is_cn_realm(base_url);
    let conv_id = Uuid::new_v4().to_string();
    let req_id = Uuid::new_v4().simple().to_string();
    let msg_id = Uuid::new_v4().simple().to_string();

    let mut headers = vec![
        ("Authorization".into(), format!("Bearer {token}")),
        ("X-IDE-Type".into(), "WorkBuddy".into()),
        ("X-IDE-Name".into(), "WorkBuddy".into()),
        (
            "X-IDE-Version".into(),
            if cn {
                DESKTOP_VERSION_CN
            } else {
                DESKTOP_VERSION_INTL
            }
            .into(),
        ),
        ("X-Product".into(), "SaaS".into()),
        ("X-Agent-Intent".into(), "craft".into()),
        ("X-Agent-Purpose".into(), "conversation".into()),
        ("X-Agent-Type".into(), "main".into()),
        (
            "User-Agent".into(),
            if cn { DESKTOP_UA_CN } else { DESKTOP_UA_INTL }.into(),
        ),
        ("X-Conversation-ID".into(), conv_id),
        ("X-Conversation-Request-ID".into(), req_id.clone()),
        ("X-Conversation-Message-ID".into(), msg_id),
        ("X-Root-Request-ID".into(), req_id),
    ];
    if let Some(u) = uid {
        headers.push(("X-User-Id".into(), u));
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realm_detection_distinguishes_cn_and_intl() {
        assert!(is_cn_realm("https://copilot.tencent.com"));
        assert!(is_cn_realm("https://www.workbuddy.cn/v2"));
        assert!(is_cn_realm("https://www.codebuddy.cn"));
        assert!(!is_cn_realm("https://www.workbuddy.ai"));
    }

    #[test]
    fn builds_required_session_and_identity_headers() {
        let headers = build_headers("https://www.workbuddy.ai", "wb_tok_123::user_99");
        let get = |k: &str| {
            headers
                .iter()
                .find(|(hk, _)| hk.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("Authorization"), Some("Bearer wb_tok_123"));
        assert_eq!(get("X-User-Id"), Some("user_99"));
        assert_eq!(get("X-IDE-Type"), Some("WorkBuddy"));
        assert_eq!(get("User-Agent"), Some(DESKTOP_UA_INTL));
        assert!(get("X-Conversation-ID").is_some());
        assert_eq!(
            get("X-Conversation-Request-ID").map(str::len),
            Some(32),
            "request id 必须是 32 位无连字符 hex"
        );
    }

    #[test]
    fn jwt_exp_and_legacy_alias_and_error_codes_work() {
        // 过期 JWT (exp = 1000)
        let expired_payload = URL_SAFE_NO_PAD.encode(r#"{"uid":"u1","exp":1000}"#);
        let expired_jwt = format!("hdr.{expired_payload}.sig");
        assert_eq!(jwt_exp_unix(&expired_jwt), Some(1000));
        assert!(is_token_expired(&expired_jwt, 0));

        // 远期有效 JWT (exp = 4102444800 -> year 2100)
        let valid_payload = URL_SAFE_NO_PAD.encode(r#"{"uid":"u1","exp":4102444800}"#);
        let valid_jwt = format!("hdr.{valid_payload}.sig");
        assert!(!is_token_expired(&valid_jwt, 120));

        // 旧模型别名兼容
        assert_eq!(rewrite_legacy_model("hy3"), "hy4flash-free");
        assert_eq!(rewrite_legacy_model("hy4-preview-f"), "hy4flash-free");
        assert_eq!(rewrite_legacy_model("claude-sonnet-4-6"), "claude-sonnet-4-6");

        // 11140 -> Quota + 24h reset_at_ms
        let e11140 = classify_workbuddy_error("wb-1", 403, r#"{"code":11140,"msg":"restricted"}"#).unwrap();
        assert_eq!(e11140.kind, UpstreamKind::Quota);
        assert!(e11140.reset_at_ms.is_some());

        // 11158 -> ModelUnsupported + 24h reset_at_ms
        let e11158 = classify_workbuddy_error("wb-1", 400, r#"{"code":11158,"msg":"free user"}"#).unwrap();
        assert_eq!(e11158.kind, UpstreamKind::ModelUnsupported);
        assert!(e11158.reset_at_ms.is_some());

        // 11102 -> ModelUnsupported
        let e11102 = classify_workbuddy_error("wb-1", 400, r#"{"code":11102,"msg":"model gone"}"#).unwrap();
        assert_eq!(e11102.kind, UpstreamKind::ModelUnsupported);
    }
}
