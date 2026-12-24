//! 跟 Anthropic 交换 OAuth、读资料和订阅额度。请求体对齐 Claude Code 的公开流程。
//!
//! 这几条走控制面那套握手（没有 ALPN），不是推理那条。换票、读资料、读额度
//! 都按 Claude Code 的 axios 客户端发头：`axios/1.15.2`，`Cache-Control: no-cache`。

use crate::protocol::{self, ClaudeQuota};
use crate::transport::{self, Profile, Response};
use aetherhub_core::{AppError, Result};
use serde_json::Value;

pub struct TokenSet {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: i64,
    pub email: Option<String>,
    pub account_uuid: Option<String>,
}

pub async fn exchange_code(code: &str, verifier: &str, state: &str) -> Result<TokenSet> {
    exchange_code_with_proxy(code, verifier, state, None).await
}

pub async fn exchange_code_with_proxy(
    code: &str,
    verifier: &str,
    state: &str,
    proxy_override: Option<&str>,
) -> Result<TokenSet> {
    // 字段顺序对齐 Claude Code 2.1.220 打到 platform.claude.com 的那份请求体。
    // 走结构体序列化，不经过会按键名排序的 Map。
    let body = ExchangeBody {
        grant_type: "authorization_code",
        code,
        redirect_uri: protocol::REDIRECT_URI,
        client_id: protocol::OAUTH_CLIENT_ID,
        code_verifier: verifier,
        state,
    };
    let value = post_token(
        &body,
        "交换 Claude 授权码",
        "授权码只能用一次。过期了就重新打开授权页。",
        proxy_override,
    )
    .await?;
    token_set(&value)
}

pub async fn refresh(refresh_token: &str) -> Result<TokenSet> {
    refresh_with_proxy(refresh_token, None).await
}

pub async fn refresh_with_proxy(
    refresh_token: &str,
    proxy_override: Option<&str>,
) -> Result<TokenSet> {
    let body = RefreshBody {
        client_id: protocol::OAUTH_CLIENT_ID,
        grant_type: "refresh_token",
        refresh_token,
        scope: &protocol::OAUTH_SCOPES.join(" "),
    };
    let value = post_token(
        &body,
        "刷新 Claude 登录",
        "这把登录已失效，重新授权一次。",
        proxy_override,
    )
    .await?;
    token_set(&value)
}

#[derive(serde::Serialize)]
struct ExchangeBody<'a> {
    grant_type: &'a str,
    code: &'a str,
    redirect_uri: &'a str,
    client_id: &'a str,
    code_verifier: &'a str,
    state: &'a str,
}

#[derive(serde::Serialize)]
struct RefreshBody<'a> {
    client_id: &'a str,
    grant_type: &'a str,
    refresh_token: &'a str,
    scope: &'a str,
}

pub async fn profile(access_token: &str) -> Result<Value> {
    profile_with_proxy(access_token, None).await
}

pub async fn profile_with_proxy(access_token: &str, proxy_override: Option<&str>) -> Result<Value> {
    let resp = api_get(protocol::PROFILE_URL, access_token, proxy_override)
        .await
        .map_err(|e| AppError::upstream(format!("读取 Claude 资料失败：{e}")))?;
    read_json(resp, "读取 Claude 资料").await
}

/// 换票之后 Claude Code 会再查一次 `claude_cli/roles`。内容不参与登录，调用方失败就记下。
pub async fn roles(access_token: &str) -> Result<Value> {
    roles_with_proxy(access_token, None).await
}

pub async fn roles_with_proxy(access_token: &str, proxy_override: Option<&str>) -> Result<Value> {
    let resp = api_get(protocol::ROLES_URL, access_token, proxy_override)
        .await
        .map_err(|e| AppError::upstream(format!("读取 Claude 角色失败：{e}")))?;
    read_json(resp, "读取 Claude 角色").await
}

pub async fn usage(access_token: &str) -> Result<ClaudeQuota> {
    usage_with_proxy(access_token, None).await
}

pub async fn usage_with_proxy(
    access_token: &str,
    proxy_override: Option<&str>,
) -> Result<ClaudeQuota> {
    let resp = api_get(protocol::USAGE_URL, access_token, proxy_override)
        .await
        .map_err(|e| AppError::upstream(format!("读取 Claude 额度失败：{e}")))?;
    let value = read_json(resp, "读取 Claude 额度").await?;
    Ok(protocol::parse_quota(&value))
}

async fn api_get(url: &str, access_token: &str, proxy_override: Option<&str>) -> Result<Response> {
    let headers = vec![
        ("accept".into(), "application/json, text/plain, */*".into()),
        ("content-type".into(), "application/json".into()),
        ("authorization".into(), format!("Bearer {access_token}")),
        ("cache-control".into(), "no-cache".into()),
        ("user-agent".into(), "axios/1.15.2".into()),
        (
            "accept-encoding".into(),
            "gzip, compress, deflate, br".into(),
        ),
    ];
    transport::request_with_proxy(Profile::Control, "GET", url, &headers, None, proxy_override)
        .await
        .map_err(|e| AppError::upstream(e.to_string()))
}

async fn post_token(
    body: &impl serde::Serialize,
    what: &str,
    rejected_hint: &str,
    proxy_override: Option<&str>,
) -> Result<Value> {
    // 换票走 Claude Code 的 axios 客户端，不是推理那套 claude-cli 头。
    let bytes = serde_json::to_vec(body)
        .map_err(|e| AppError::upstream(format!("{what}失败：请求体编码失败：{e}")))?;
    let headers = vec![
        ("accept".into(), "application/json, text/plain, */*".into()),
        ("content-type".into(), "application/json".into()),
        ("user-agent".into(), "axios/1.15.2".into()),
        ("accept-encoding".into(), "gzip, deflate, br".into()),
    ];
    let resp = transport::request_with_proxy(
        Profile::Control,
        "POST",
        protocol::TOKEN_URL,
        &headers,
        Some(&bytes),
        proxy_override,
    )
    .await
    .map_err(|e| AppError::upstream(format!("{what}失败：{e}")))?;
    let status = resp.status();
    let value = read_json(resp, what).await;
    // 换票端点回 401 为明确认证拒绝；回 400 时仅当响应体含致命 OAuth 错误码（invalid_grant 等）
    // 才判凭证作废，其它 400（如 WAF / 暂态错误）归为上游暂态失败，防止把健康账号标成 NeedsLogin。
    classify_token_response(status, value, rejected_hint)
}

fn is_fatal_oauth_400(body_or_msg: &str) -> bool {
    let lower = body_or_msg.to_ascii_lowercase();
    [
        "invalid_grant",
        "invalid_client",
        "unauthorized_client",
        "invalid_refresh_token",
        "revoked",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn classify_token_response(
    status: u16,
    value: Result<Value>,
    rejected_hint: &str,
) -> Result<Value> {
    match value {
        Err(err) if status == 401 || (status == 400 && is_fatal_oauth_400(&err.message)) => Err(
            AppError::new(aetherhub_core::ErrorCode::Unauthorized, err.message)
                .with_hint(rejected_hint),
        ),
        other => other,
    }
}

async fn read_json(resp: Response, what: &str) -> Result<Value> {
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let detail = text.chars().take(280).collect::<String>();
        return Err(AppError::upstream(format!(
            "{what}失败：HTTP {status} {detail}"
        )));
    }
    serde_json::from_str(&text)
        .map_err(|e| AppError::upstream(format!("{what}的响应不是 JSON（{e}）")))
}

fn token_set(value: &Value) -> Result<TokenSet> {
    let access = value
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::upstream("Claude 没有返回 access_token。"))?;
    let refresh = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_in = value
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let email = value
        .pointer("/account/email_address")
        .or_else(|| value.pointer("/account/email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let account_uuid = value
        .pointer("/account/uuid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(TokenSet {
        access_token: access.to_string(),
        refresh_token: refresh,
        expires_in,
        email,
        account_uuid,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherhub_core::ErrorCode;

    #[test]
    fn oauth_400_only_marks_unauthorized_on_fatal_oauth_errors() {
        // 致命 OAuth 400 -> Unauthorized
        for fatal_body in [
            r#"{"error":"invalid_grant","error_description":"Refresh token is invalid"}"#,
            r#"{"error":"invalid_client"}"#,
            r#"{"error":"unauthorized_client"}"#,
            r#"{"error":"invalid_refresh_token"}"#,
            r#"{"error":"token_revoked","message":"Token has been revoked"}"#,
        ] {
            let err = classify_token_response(
                400,
                Err(AppError::upstream(format!(
                    "刷新 Claude 登录失败：HTTP 400 {fatal_body}"
                ))),
                "重新授权",
            )
            .unwrap_err();
            assert_eq!(
                err.code,
                ErrorCode::Unauthorized,
                "fatal 400 body `{fatal_body}` must classify as Unauthorized"
            );
        }

        // 非致命 400（WAF / 暂态网关拦截 / 请求格式临时异常）-> 保持 Upstream，绝不误标 NeedsLogin！
        for transient_body in [
            "<html><body>400 Bad Request - Cloudflare WAF</body></html>",
            r#"{"error":"temporarily_unavailable"}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"malformed"}}"#,
        ] {
            let err = classify_token_response(
                400,
                Err(AppError::upstream(format!(
                    "刷新 Claude 登录失败：HTTP 400 {transient_body}"
                ))),
                "重新授权",
            )
            .unwrap_err();
            assert_eq!(
                err.code,
                ErrorCode::Upstream,
                "non-fatal 400 body `{transient_body}` must remain Upstream"
            );
        }

        // 401 -> Unauthorized
        let err_401 = classify_token_response(
            401,
            Err(AppError::upstream(
                "刷新 Claude 登录失败：HTTP 401 unauthorized",
            )),
            "重新授权",
        )
        .unwrap_err();
        assert_eq!(err_401.code, ErrorCode::Unauthorized);
    }
}
