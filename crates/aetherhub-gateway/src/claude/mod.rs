//! Claude 订阅号直连 `api.anthropic.com/v1/messages`。
//!
//! 客户端讲 Messages 时走供应商那条原样转发：缓存断点、thinking 签名留在请求体里。
//! 别的方言先收成中间表示再写成 Messages。
//!
//! OAuth / setup-token 出站按 [`aetherhub_claude::fingerprint`] 补齐 Claude Code CLI
//! 的指纹（计费头、身份句、beta、工具名、`metadata.user_id`）。真实 Claude Code
//! 已经带齐的只换认证和账号身份。Console API Key 不走这套，按钥匙直连。

use crate::error::{UpstreamError, UpstreamKind};
use crate::inbound::Dialect;
use crate::lane::{BoxFuture, Credential};
use crate::normalized::ChatRequest;
use crate::provider::wire::{self, ClaudeOauthTune, Target};
use crate::upstream::{DeltaSink, Upstream};
use aetherhub_claude::fingerprint;
use aetherhub_claude::ClaudeAuthMode;
use aetherhub_store::key_providers::ApiFormat;
use aetherhub_store::key_providers::AuthField;
use std::sync::Arc;

pub trait ClaudeRouting: Send + Sync {
    fn route(&self, label: &str) -> Option<(ClaudeAuthMode, String)>;
}

pub struct ClaudeUpstream {
    routing: Arc<dyn ClaudeRouting>,
}

impl ClaudeUpstream {
    pub fn new(routing: Arc<dyn ClaudeRouting>) -> Self {
        Self { routing }
    }
}

impl Upstream for ClaudeUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<crate::normalized::Completion, UpstreamError>> {
        Box::pin(async move {
            let (target, req) = outbound(self.routing.as_ref(), credential, request)?;
            wire::execute(&target, &req, on_delta).await
        })
    }

    fn count_tokens<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
    ) -> BoxFuture<'a, Result<u64, UpstreamError>> {
        Box::pin(async move {
            let (target, req) = outbound(self.routing.as_ref(), credential, request)?;
            wire::count_input_tokens(&target, &req).await
        })
    }
}

/// 拼出这一次打 `api.anthropic.com` 的目标和请求。推理和 `count_tokens` 共用，
/// 指纹、beta、身份头只在这里决定一次。
fn outbound(
    routing: &dyn ClaudeRouting,
    credential: &Credential,
    request: &ChatRequest,
) -> Result<(Target, ChatRequest), UpstreamError> {
    let (mode, account_ref) = routing.route(&credential.label).ok_or_else(|| {
        UpstreamError::new(
            UpstreamKind::Auth,
            401,
            "找不到这个 Claude 账号。重新授权一次。",
        )
    })?;
    let oauth = mode.uses_bearer();
    let native = oauth
        && request.raw_inbound.as_ref().is_some_and(|raw| {
            raw.dialect == Dialect::AnthropicMessages
                && fingerprint::looks_like_claude_code(&raw.headers, raw.body.as_ref())
        });
    let requested_betas = request
        .raw_inbound
        .as_ref()
        .and_then(|raw| {
            raw.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
                .map(|(_, v)| {
                    v.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                })
        })
        .unwrap_or_default();
    let wants_1m = aetherhub_claude::protocol::wants_one_million(&request.model)
        || requested_betas
            .iter()
            .any(|b| b.eq_ignore_ascii_case(fingerprint::BETA_CONTEXT_1M));
    let mut req = request.clone();
    if let Some(raw) = req.raw_inbound.as_mut() {
        if raw.dialect == Dialect::AnthropicMessages {
            let mut body = (*raw.body).clone();
            wire::sanitize_anthropic_thinking_blocks(&mut body);
            raw.body = Arc::new(body);
        }
    }
    let extra_headers = if oauth {
        if !native {
            if let Some(raw) = req.raw_inbound.as_mut() {
                raw.headers
                    .retain(|(k, _)| !fingerprint::is_identity_header(k));
            }
            fingerprint::identity_headers()
        } else {
            let mut h = vec![("anthropic-beta".into(), aetherhub_claude::OAUTH_BETA.into())];
            if wants_1m {
                h.push(("anthropic-beta".into(), fingerprint::BETA_CONTEXT_1M.into()));
            }
            h
        }
    } else if wants_1m {
        // Console API Key 也得靠这个 beta 才开 1M 上下文。模型名上的 `[1m]` 出站前已经剥掉了，
        // 不补的话用户选了 1M、实际只有 200K，长会话提前爆上下文。
        vec![("anthropic-beta".into(), fingerprint::BETA_CONTEXT_1M.into())]
    } else {
        Vec::new()
    };
    let pinned_device_id = crate::outbound::pinned_machine_id_for_scope(&format!(
        "claude:{}",
        credential.label.trim()
    ))
    .or_else(|| crate::outbound::pinned_machine_id_for_scope(&format!("claude:{account_ref}")));
    let target = Target {
        name: credential.label.clone(),
        provider_id: None,
        secrets: None,
        scope_key: Some(format!("claude:{}", credential.label.to_ascii_lowercase())),
        base_url: aetherhub_claude::protocol::MESSAGES_ORIGIN.into(),
        api_key: credential.access_token.clone(),
        format: ApiFormat::Anthropic,
        auth: if oauth {
            AuthField::AuthToken
        } else {
            AuthField::ApiKey
        },
        upstream_model: aetherhub_claude::upstream_model(&request.model),
        extra_headers,
        claude_oauth: oauth.then_some(ClaudeOauthTune {
            account_ref,
            native,
            requested_betas,
            wants_1m,
            pinned_device_id,
        }),
    };
    Ok((target, req))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeviceIdentity;
    use crate::normalized::{placeholder_thinking_signature, RawInbound};
    use serde_json::json;

    struct DummyRouting;
    impl ClaudeRouting for DummyRouting {
        fn route(&self, label: &str) -> Option<(ClaudeAuthMode, String)> {
            label
                .eq_ignore_ascii_case("user@example.com")
                .then(|| (ClaudeAuthMode::ApiKey, "acct-1".into()))
        }
    }

    #[test]
    fn outbound_sanitizes_placeholder_thinking_signatures_in_passthrough_body() {
        let cred = Credential {
            label: "user@example.com".into(),
            access_token: "sk-ant-api03-test".into(),
            identity: DeviceIdentity::derived("user@example.com"),
        };
        let req = ChatRequest {
            model: "claude/claude-sonnet-4-6".into(),
            raw_inbound: Some(RawInbound {
                dialect: Dialect::AnthropicMessages,
                body: Arc::new(json!({
                    "model": "claude-sonnet-4-6",
                    "messages": [
                        { "role": "user", "content": "hi" },
                        {
                            "role": "assistant",
                            "content": [
                                {
                                    "type": "thinking",
                                    "thinking": "from chatgpt turn",
                                    "signature": placeholder_thinking_signature("from chatgpt turn")
                                },
                                { "type": "text", "text": "hello" }
                            ]
                        }
                    ]
                })),
                stream: true,
                headers: Vec::new(),
            }),
            ..ChatRequest::default()
        };
        let (_target, cleaned) = outbound(&DummyRouting, &cred, &req).unwrap();
        let body = &cleaned.raw_inbound.unwrap().body;
        let blocks = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "hello");
    }
}
