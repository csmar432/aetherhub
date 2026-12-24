//! `aetherhub-antigravity` —— Google 反重力 (Antigravity / AGY) 平台支持。
//!
//! 提供：
//! - Google OAuth 2.0 PKCE 授权与静默 Token 自动续期（内置单飞锁）；
//! - 确定性 Session ID 派生以保护上游 KV-Cache / Prompt Caching；
//! - Thinking / Reasoning 思维链流式提取与解析；
//! - Gemini 3 / Claude 3 & 4 跨模型家族统一转换与路由；
//! - 本地配置探测与批量导入；
//! - 满足生产级网关调度与故障自动接力的账号池模型。

pub mod callback;
pub mod client;
pub mod model;
pub mod oauth;
pub mod protocol;
pub mod repo;
pub mod service;
pub mod signatures;
pub mod usage;

pub use client::{detect_active_client, switch_to_client};
pub use model::{
    AntigravityAccount, AntigravityActiveInfo, AntigravityStatus, AntigravitySwitchOutcome,
    AntigravityUsage, ClientProbe, ImportReport, LoginStart, LoginState,
};
pub use oauth::{TokenSet, OAUTH_CLIENT_ID, OAUTH_SCOPES};
pub use protocol::{
    derive_session_id, image_config_for, is_image_model, official_image_request_id, owns_model,
    scope_account_session_id, upstream_model, upstream_model_with_effort,
    uses_segmented_thinking_level, GenerateContentRequest, GenerateContentResponse, ImageConfig,
    ThinkingTagParser, ANTIGRAVITY_IMAGE_MODELS, ANTIGRAVITY_MODELS, DEFAULT_ENDPOINT,
    ROUTE_PREFIXES,
};
pub use repo::AntigravityAccounts;
pub use service::{AntigravityService, REFRESH_AHEAD};
pub use signatures::SignatureLedger;
pub use usage::{
    classify_403, family_exhausted_reset_ms, is_auth_expired, is_model_capacity_exhausted,
    is_quota_exhausted, is_waf_bare_429, model_cooldown_ms, quota_hint, ForbiddenKind,
};
