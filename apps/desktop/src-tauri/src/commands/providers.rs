//! 供应商出口形态切换（WorkBuddy / CodeBuddy / Trae）与内置号池原生登录命令
//! （科大讯飞 Loomy 手机短信 & 微信扫码、商汤小浣熊微信扫码）。
//!
//! 严格安全边界：凭证密文 / Session / Access Token 仅停留在 Rust 进程与 SQLite 加密库内，
//! 永不通过 IPC 返回给前端，也不写入日志。

use crate::commands::accounts::resolve_login_proxy;
use crate::state::AppState;
use aetherhub_core::{AppError, Result};
use aetherhub_gateway::channel::PROVIDER;
use aetherhub_gateway::provider::common::{
    short_identity_suffix, upsert_local_pool_provider_with_identity,
};
use aetherhub_gateway::provider::loomy::{self, LoomyCredentials};
use aetherhub_gateway::provider::raccoon::{self, RaccoonCredentials};
use aetherhub_gateway::provider::trae::{TraeClientSurface, TraeCredentials};
use aetherhub_gateway::provider::workbuddy::{WorkBuddyClientSurface, WorkBuddyCredentials};
use aetherhub_store::activity;
use aetherhub_store::key_providers::{self, ApiFormat, KeyProvider, KeyProviderInput};
use serde::Serialize;
use std::collections::HashMap;
use tauri::State;

fn forget_provider_lanes(gateway: &aetherhub_gateway::GatewayService, p: &KeyProvider) {
    gateway.platform_forget(PROVIDER, &p.name);
    if let Some(pool_id) = p.api_format.builtin_pool_id() {
        gateway.platform_forget(pool_id, &p.name);
    }
}

fn parse_trae_surface_explicit(raw: &str) -> Option<TraeClientSurface> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "trae-ide" | "trae_ide" | "ide" | "trae" => Some(TraeClientSurface::Ide),
        "trae-solo" | "trae_solo" | "solo" | "solo-cn" | "solo-sg" => Some(TraeClientSurface::Solo),
        _ => None,
    }
}

/// 切换 WorkBuddy / CodeBuddy 或 Trae 号池账号的出站客户端形态（`clientSurface`）。
///
/// 仅更新凭证 JSON 内的出口形态字段（对 Trae 同步归一化 `edition` 与 `client_surface`），
/// 保留原有 `base_url` / `name` / `enabled` / `models` 不变，避免破坏同区 Token 有效性。
#[tauri::command(async)]
pub fn provider_set_client_surface(
    state: State<'_, AppState>,
    id: String,
    client_surface: String,
) -> Result<KeyProvider> {
    let provider = key_providers::get(&state.db, &id)?;
    let secret = key_providers::load_key(state.secrets.as_ref(), &provider.id)?;
    let raw = secret.expose();

    let (normalized_surface, updated_secret) = match provider.api_format {
        ApiFormat::Workbuddy => {
            let surface = WorkBuddyClientSurface::parse_explicit(&client_surface).ok_or_else(
                || {
                    AppError::invalid(format!(
                        "不支持的 WorkBuddy 出口形态：「{}」（可选：codebuddy-cli / workbuddy / codebuddy-ide）",
                        client_surface.trim()
                    ))
                },
            )?;
            let mut creds = WorkBuddyCredentials::parse(raw);
            let normalized = surface.as_str().to_string();
            creds.client_surface = Some(normalized.clone());
            (normalized, creds.to_stored_json())
        }
        ApiFormat::Trae => {
            let surface = parse_trae_surface_explicit(&client_surface).ok_or_else(|| {
                AppError::invalid(format!(
                    "不支持的 Trae 出口形态：「{}」（可选：trae-ide / trae-solo）",
                    client_surface.trim()
                ))
            })?;
            let mut creds = TraeCredentials::parse_with_base_url(raw, &provider.base_url)?;
            if creds
                .oauth_client_id
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                creds.oauth_client_id = Some(creds.client_id().to_string());
            }
            if creds
                .platform_code
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                creds.platform_code = Some(creds.effective_platform_code().to_string());
            }
            let normalized = surface.as_str().to_string();
            creds.client_surface = Some(normalized.clone());
            match surface {
                TraeClientSurface::Ide => {
                    if creds.edition.to_ascii_lowercase().contains("solo") {
                        creds.edition = if creds.is_cn() {
                            "cn".to_string()
                        } else {
                            "sg".to_string()
                        };
                    }
                }
                TraeClientSurface::Solo => {
                    if !creds.edition.to_ascii_lowercase().contains("solo") {
                        creds.edition = if creds.is_cn() {
                            "solo".to_string()
                        } else {
                            "solo-sg".to_string()
                        };
                    }
                }
            }
            (normalized, creds.to_stored_json())
        }
        _ => {
            return Err(AppError::invalid(
                "仅 WorkBuddy / CodeBuddy 与 Trae 号池账号支持切换出口形态。",
            ));
        }
    };

    let saved = key_providers::save(
        &state.db,
        state.secrets.as_ref(),
        KeyProviderInput {
            id: Some(provider.id.clone()),
            name: provider.name.clone(),
            website: provider.website.clone(),
            base_url: provider.base_url.clone(),
            api_format: provider.api_format,
            auth_field: provider.auth_field,
            api_key: Some(updated_secret),
            models: provider.models.clone(),
            enabled: Some(provider.enabled),
        },
    )?;

    forget_provider_lanes(&state.gateway, &provider);
    forget_provider_lanes(&state.gateway, &saved);
    activity::info(
        &state.db,
        "provider",
        Some(saved.name.as_str()),
        format!("已切换「{}」出口形态为 {}", saved.name, normalized_surface),
    );
    Ok(saved)
}

/// 只读返回所有 WorkBuddy / Trae 供应商的当前有效出口形态映射 `{ [providerId]: clientSurface }`。
///
/// 零密钥暴露：供前端卡片与抽屉展示每个账号当前生效的出站形态。
#[tauri::command(async)]
pub fn provider_client_surfaces(state: State<'_, AppState>) -> Result<HashMap<String, String>> {
    let providers = key_providers::list(&state.db)?;
    let mut out = HashMap::new();
    for provider in providers {
        match provider.api_format {
            ApiFormat::Workbuddy => {
                let surface = key_providers::load_key(state.secrets.as_ref(), &provider.id)
                    .ok()
                    .map(|sec| {
                        WorkBuddyCredentials::parse(sec.expose())
                            .effective_surface()
                            .as_str()
                    })
                    .unwrap_or_else(|| WorkBuddyClientSurface::CodeBuddyCli.as_str());
                out.insert(provider.id, surface.to_string());
            }
            ApiFormat::Trae => {
                let surface = key_providers::load_key(state.secrets.as_ref(), &provider.id)
                    .ok()
                    .and_then(|sec| {
                        TraeCredentials::parse_with_base_url(sec.expose(), &provider.base_url).ok()
                    })
                    .map(|creds| {
                        if creds.is_solo() {
                            TraeClientSurface::Solo.as_str()
                        } else {
                            TraeClientSurface::Ide.as_str()
                        }
                    })
                    .unwrap_or_else(|| TraeClientSurface::Ide.as_str());
                out.insert(provider.id, surface.to_string());
            }
            _ => {}
        }
    }
    Ok(out)
}

/// 一键启用 OpenCode Zen 免费公共池（无需个人 API Key），并清理旧车道缓存以便即刻生效。
#[tauri::command(async)]
pub fn provider_opencode_zen_enable_free(state: State<'_, AppState>) -> Result<KeyProvider> {
    let saved = aetherhub_gateway::provider::opencode_zen::enable_public_free_pool(
        &state.db,
        state.secrets.as_ref(),
    )?;
    state.gateway.platform_forget(PROVIDER, &saved.name);
    state
        .gateway
        .platform_forget(aetherhub_gateway::channel::OPENCODE_ZEN, &saved.name);
    activity::info(
        &state.db,
        "provider",
        Some(saved.name.as_str()),
        "已一键启用 OpenCode Zen 免费公共池",
    );
    Ok(saved)
}

// ---------- 内置号池原生登录公共响应结构 ----------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolLoginSaved {
    pub provider_id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoomySmsSendResp {
    pub msgid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_node_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoomyWechatQrStartResp {
    pub uuid: String,
    pub state: String,
    pub qr_url: String,
    pub auth_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_node_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RaccoonQrStartResp {
    pub code: String,
    pub qr_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_node_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoomyWechatQrPollResp {
    /// `"waiting"` | `"scanned"` | `"confirmed"` | `"need_phone"` | `"cancelled"` | `"expired"` | `"error"`
    pub status: String,
    pub errcode: Option<i64>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<PoolLoginSaved>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RaccoonQrPollResp {
    /// `"pending"` | `"logging"` | `"success"` | `"canceled"` | `"expired"`
    pub status: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<PoolLoginSaved>,
}

fn save_loomy_credentials(
    state: &AppState,
    creds: &LoomyCredentials,
    account_name: Option<&str>,
    fallback_suffix: Option<&str>,
    resolved_node_id: Option<&str>,
    auto_pin: bool,
    activity_msg: &str,
) -> Result<PoolLoginSaved> {
    let stored = creds.to_stored_secret();
    let identity = loomy::extract_account_identity(&stored);
    let custom_name = account_name.map(str::trim).filter(|s| !s.is_empty());
    let base_name = custom_name.unwrap_or(loomy::LOCAL_PROVIDER_NAME);
    let suffix = if custom_name.is_some() {
        None
    } else {
        fallback_suffix
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                creds
                    .phone
                    .as_deref()
                    .or(identity.as_deref())
                    .and_then(short_identity_suffix)
            })
    };

    let saved = upsert_local_pool_provider_with_identity(
        &state.db,
        state.secrets.as_ref(),
        base_name,
        suffix.as_deref(),
        loomy::WEBSITE,
        loomy::DEFAULT_BASE_URL,
        ApiFormat::Loomy,
        stored,
        loomy::SEED_MODELS,
        identity.as_deref(),
        loomy::extract_account_identity,
    )?;

    if resolved_node_id.is_some() || auto_pin {
        let _ = state.gateway.apply_account_isolation(
            "loomy",
            &saved.id,
            &saved.name,
            resolved_node_id,
            auto_pin,
        );
    }
    forget_provider_lanes(&state.gateway, &saved);
    activity::info(
        &state.db,
        "provider",
        Some(saved.name.as_str()),
        activity_msg,
    );
    Ok(PoolLoginSaved {
        provider_id: saved.id,
        name: saved.name,
    })
}

fn save_raccoon_credentials(
    state: &AppState,
    creds: &RaccoonCredentials,
    account_name: Option<&str>,
    resolved_node_id: Option<&str>,
    auto_pin: bool,
    activity_msg: &str,
) -> Result<PoolLoginSaved> {
    let stored = creds.to_stored_json();
    let identity = raccoon::extract_account_identity(&stored);
    let custom_name = account_name.map(str::trim).filter(|s| !s.is_empty());
    let base_name = custom_name.unwrap_or(raccoon::LOCAL_PROVIDER_NAME);
    let suffix = if custom_name.is_some() {
        None
    } else {
        identity.as_deref().and_then(short_identity_suffix)
    };

    let saved = upsert_local_pool_provider_with_identity(
        &state.db,
        state.secrets.as_ref(),
        base_name,
        suffix.as_deref(),
        raccoon::ORIGIN,
        raccoon::DEFAULT_BASE_URL,
        ApiFormat::Raccoon,
        stored,
        raccoon::SEED_MODELS,
        identity.as_deref(),
        raccoon::extract_account_identity,
    )?;

    if resolved_node_id.is_some() || auto_pin {
        let _ = state.gateway.apply_account_isolation(
            "raccoon",
            &saved.id,
            &saved.name,
            resolved_node_id,
            auto_pin,
        );
    }
    forget_provider_lanes(&state.gateway, &saved);
    activity::info(
        &state.db,
        "provider",
        Some(saved.name.as_str()),
        activity_msg,
    );
    Ok(PoolLoginSaved {
        provider_id: saved.id,
        name: saved.name,
    })
}

// ---------- Loomy 原生短信与微信扫码登录 ----------

#[tauri::command]
pub async fn loomy_sms_send(
    state: State<'_, AppState>,
    phone: String,
    proxy_node_id: Option<String>,
) -> Result<LoomySmsSendResp> {
    let (resolved_node_id, proxy_url) =
        resolve_login_proxy(&state, proxy_node_id, "发送 Loomy 短信验证码")?;
    let msgid = loomy::sms_send_code(&phone, proxy_url.as_deref(), None).await?;
    Ok(LoomySmsSendResp {
        msgid,
        proxy_node_id: resolved_node_id,
    })
}

#[tauri::command]
pub async fn loomy_sms_verify(
    state: State<'_, AppState>,
    phone: String,
    code: String,
    msgid: String,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<PoolLoginSaved> {
    let (resolved_node_id, proxy_url) =
        resolve_login_proxy(&state, proxy_node_id, "通过短信登录 Loomy 账号")?;
    let creds = loomy::sms_login_verify(&phone, &code, &msgid, proxy_url.as_deref(), None).await?;
    save_loomy_credentials(
        &state,
        &creds,
        account_name.as_deref(),
        None,
        resolved_node_id.as_deref(),
        auto_pin_machine_id.unwrap_or(true),
        "已通过手机验证码登录导入 Loomy 账号",
    )
}

#[tauri::command]
pub async fn loomy_wechat_qr_start(
    state: State<'_, AppState>,
    proxy_node_id: Option<String>,
) -> Result<LoomyWechatQrStartResp> {
    let (resolved_node_id, proxy_url) =
        resolve_login_proxy(&state, proxy_node_id, "发起 Loomy 微信扫码登录")?;
    let started = loomy::start_wechat_qr(proxy_url.as_deref()).await?;
    Ok(LoomyWechatQrStartResp {
        uuid: started.uuid,
        state: started.state,
        qr_url: started.qr_url,
        auth_url: started.auth_url,
        proxy_node_id: resolved_node_id,
    })
}

#[tauri::command]
pub async fn loomy_wechat_qr_poll(
    state: State<'_, AppState>,
    uuid: String,
    last_errcode: Option<i64>,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<LoomyWechatQrPollResp> {
    let (resolved_node_id, proxy_url) =
        resolve_login_proxy(&state, proxy_node_id, "轮询 Loomy 微信扫码状态")?;
    let poll = loomy::poll_wechat_qr(&uuid, last_errcode, proxy_url.as_deref()).await?;
    let saved = if let Some(ref creds) = poll.credentials {
        Some(save_loomy_credentials(
            &state,
            creds,
            account_name.as_deref(),
            poll.nickname.as_deref(),
            resolved_node_id.as_deref(),
            auto_pin_machine_id.unwrap_or(true),
            "已通过微信扫码登录导入 Loomy 账号",
        )?)
    } else {
        None
    };
    let provider_id = saved.as_ref().map(|s| s.provider_id.clone());
    let name = saved.as_ref().map(|s| s.name.clone());
    Ok(LoomyWechatQrPollResp {
        status: poll.status,
        errcode: poll.errcode,
        message: poll.message,
        rcode: poll.rcode,
        nickname: poll.nickname,
        provider_id,
        name,
        saved,
    })
}

#[tauri::command]
pub async fn loomy_wechat_bind_send(
    state: State<'_, AppState>,
    rcode: String,
    phone: String,
    proxy_node_id: Option<String>,
) -> Result<LoomySmsSendResp> {
    let (resolved_node_id, proxy_url) =
        resolve_login_proxy(&state, proxy_node_id, "发送 Loomy 微信绑定短信验证码")?;
    let msgid = loomy::wechat_bind_send_msg(&rcode, &phone, proxy_url.as_deref(), None).await?;
    Ok(LoomySmsSendResp {
        msgid,
        proxy_node_id: resolved_node_id,
    })
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn loomy_wechat_bind_verify(
    state: State<'_, AppState>,
    rcode: String,
    phone: String,
    code: String,
    msgid: String,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<PoolLoginSaved> {
    let (resolved_node_id, proxy_url) = resolve_login_proxy(
        &state,
        proxy_node_id,
        "通过微信扫码并绑定手机登录 Loomy 账号",
    )?;
    let creds =
        loomy::wechat_bind_check_code(&rcode, &phone, &code, &msgid, proxy_url.as_deref(), None)
            .await?;
    save_loomy_credentials(
        &state,
        &creds,
        account_name.as_deref(),
        None,
        resolved_node_id.as_deref(),
        auto_pin_machine_id.unwrap_or(true),
        "已通过微信扫码并绑定手机导入 Loomy 账号",
    )
}

// ---------- 商汤小浣熊原生微信扫码登录 ----------

#[tauri::command]
pub async fn raccoon_qr_start(
    state: State<'_, AppState>,
    proxy_node_id: Option<String>,
) -> Result<RaccoonQrStartResp> {
    let (resolved_node_id, _proxy_url) =
        resolve_login_proxy(&state, proxy_node_id, "发起商汤小浣熊微信扫码登录")?;
    let started = raccoon::start_wechat_qr();
    Ok(RaccoonQrStartResp {
        code: started.code,
        qr_url: started.qr_url,
        proxy_node_id: resolved_node_id,
    })
}

#[tauri::command]
pub async fn raccoon_qr_poll(
    state: State<'_, AppState>,
    code: String,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<RaccoonQrPollResp> {
    let (resolved_node_id, proxy_url) =
        resolve_login_proxy(&state, proxy_node_id, "轮询商汤小浣熊微信扫码状态")?;
    let poll = raccoon::poll_wechat_qr(&code, proxy_url.as_deref(), None).await?;
    let saved = if let Some(ref creds) = poll.credentials {
        Some(save_raccoon_credentials(
            &state,
            creds,
            account_name.as_deref(),
            resolved_node_id.as_deref(),
            auto_pin_machine_id.unwrap_or(true),
            "已通过微信扫码登录导入商汤小浣熊账号",
        )?)
    } else {
        None
    };
    let provider_id = saved.as_ref().map(|s| s.provider_id.clone());
    let name = saved.as_ref().map(|s| s.name.clone());
    Ok(RaccoonQrPollResp {
        status: poll.status,
        message: poll.message,
        expired_at: poll.expired_at,
        provider_id,
        name,
        saved,
    })
}
