//! 用 API Key 接入的供应商——网关的 `provider/` 通道背后那几家。
//!
//! 列表没有明文。显示钥匙、拉模型列表、实时同步目录、探活，全部复用 `aetherhub-gateway::provider`
//! 的统一实现，确保桌面端与无头服务端零漂移。增删改之后顺手让网关忘掉这家的冷却记录：
//! 钥匙刚换过，别让它还因为旧钥匙的 401 歇着。

use crate::state::AppState;
use aetherhub_core::Result;
use aetherhub_gateway::channel::PROVIDER;
use aetherhub_store::activity;
use aetherhub_store::key_providers::{self, ApiFormat, AuthField, KeyProvider, KeyProviderInput};
use serde::{Deserialize, Serialize};
use tauri::State;

fn forget_provider_lanes(gateway: &aetherhub_gateway::GatewayService, p: &KeyProvider) {
    gateway.platform_forget(PROVIDER, &p.name);
    if let Some(pool_id) = p.api_format.builtin_pool_id() {
        gateway.platform_forget(pool_id, &p.name);
    }
}

#[tauri::command(async)]
pub fn key_providers_list(state: State<'_, AppState>) -> Result<Vec<KeyProvider>> {
    key_providers::list(&state.db)
}

#[tauri::command(async)]
pub fn key_providers_save(
    state: State<'_, AppState>,
    input: KeyProviderInput,
) -> Result<KeyProvider> {
    let before = input
        .id
        .as_deref()
        .and_then(|id| key_providers::get(&state.db, id).ok());
    let saved = key_providers::save(&state.db, state.secrets.as_ref(), input)?;
    if let Some(old) = &before {
        forget_provider_lanes(&state.gateway, old);
    }
    forget_provider_lanes(&state.gateway, &saved);
    activity::info(
        &state.db,
        "provider",
        None,
        format!(
            "已保存供应商「{}」（{} 个模型）",
            saved.name,
            saved.models.len()
        ),
    );
    Ok(saved)
}

#[tauri::command(async)]
pub fn key_providers_set_enabled(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
) -> Result<KeyProvider> {
    let saved = key_providers::set_enabled(&state.db, &id, enabled)?;
    forget_provider_lanes(&state.gateway, &saved);
    activity::info(
        &state.db,
        "provider",
        None,
        format!(
            "{}供应商「{}」",
            if enabled { "启用了" } else { "停用了" },
            saved.name
        ),
    );
    Ok(saved)
}

#[tauri::command(async)]
pub fn key_providers_delete(state: State<'_, AppState>, id: String) -> Result<()> {
    let provider = key_providers::get(&state.db, &id).ok();
    let name = provider.as_ref().map(|p| p.name.clone());
    key_providers::delete(&state.db, state.secrets.as_ref(), &id)?;
    // 从每条供应商通道及对应内置号池通道里拿掉这一家，接力状态一起忘。
    state
        .gateway
        .forget_account(PROVIDER, &id, name.as_deref().unwrap_or(""));
    if let Some(ref p) = provider {
        if let Some(pool_id) = p.api_format.builtin_pool_id() {
            state.gateway.forget_account(pool_id, &id, &p.name);
        }
    }
    activity::info(
        &state.db,
        "provider",
        None,
        match name {
            Some(name) => format!("已删除供应商「{name}」"),
            None => "已删除供应商".into(),
        },
    );
    Ok(())
}

/// 用户显式点了「显示」。记一笔，不把钥匙写进活动日志。
#[tauri::command(async)]
pub fn key_providers_reveal(state: State<'_, AppState>, id: String) -> Result<String> {
    let provider = key_providers::get(&state.db, &id)?;
    let secret = key_providers::load_key(state.secrets.as_ref(), &provider.id)?;
    activity::info(
        &state.db,
        "provider",
        None,
        format!("查看了供应商「{}」的 API Key", provider.name),
    );
    Ok(secret.expose().to_string())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsQuery {
    pub base_url: String,
    pub api_format: ApiFormat,
    pub auth_field: AuthField,
    pub api_key: Option<String>,
    pub provider_id: Option<String>,
}

/// 从这家拉实时模型目录（委托至 `aetherhub_gateway::provider::probe_provider_models` SSOT）。
#[tauri::command]
pub async fn key_providers_models(
    state: State<'_, AppState>,
    query: ModelsQuery,
) -> Result<Vec<String>> {
    aetherhub_gateway::provider::probe_provider_models(
        &state.db,
        state.secrets.as_ref(),
        query.provider_id.as_deref(),
        &query.base_url,
        query.api_format,
        query.auth_field,
        query.api_key.as_deref().unwrap_or(""),
    )
    .await
}

/// 在线同步指定供应商 / 号池账号的模型列表并持久化写回 SQLite。
#[tauri::command]
pub async fn key_providers_sync_models(
    state: State<'_, AppState>,
    provider_id: String,
) -> Result<aetherhub_gateway::provider::SyncProviderModelsOutcome> {
    let out = state.gateway.sync_provider_models(&provider_id).await?;
    forget_provider_lanes(&state.gateway, &out.provider);
    activity::info(
        &state.db,
        "provider",
        Some(out.provider.name.as_str()),
        format!(
            "已同步模型目录：共 {} 个（新增 {}，来源：{}）",
            out.total, out.added, out.source
        ),
    );
    Ok(out)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PingQuery {
    pub provider_id: String,
    /// 空着就测这家清单里的第一个模型。
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderPing {
    pub text: String,
    pub model: String,
    pub duration_ms: u64,
}

/// 直接打这家供应商（不经过网关）：钥匙对不对、地址通不通、模型认不认。
/// 全部内置号池（含 Doubao / WorkBuddy / Trae / CatPaw / CodeArts / Raccoon / KimiCode / Loomy / QuWork / AmazonQuick / Copilot）
/// 与自定义供应商统一委托至 `aetherhub_gateway::provider::ping_provider_live`（内置号池走真实 `wire::execute`）。
#[tauri::command]
pub async fn key_providers_ping(
    state: State<'_, AppState>,
    query: PingQuery,
) -> Result<ProviderPing> {
    let provider = key_providers::get(&state.db, &query.provider_id)?;
    let (text, model, duration_ms) = aetherhub_gateway::provider::ping_provider_live(
        &state.db,
        &state.secrets,
        &provider,
        query.model.as_deref(),
    )
    .await?;
    forget_provider_lanes(&state.gateway, &provider);
    Ok(ProviderPing {
        text,
        model,
        duration_ms,
    })
}
