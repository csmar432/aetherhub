//! 服务端供应商（API Key 与内置号池）探测与模型拉取实现。

use crate::state::ServerState;
use aetherhub_core::Result;
use aetherhub_gateway::channel::PROVIDER;
use aetherhub_gateway::provider::{ping_provider_live, probe_provider_models};
use aetherhub_store::key_providers::{self, ApiFormat, AuthField};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsQuery {
    pub base_url: String,
    pub api_format: ApiFormat,
    pub auth_field: AuthField,
    pub api_key: Option<String>,
    pub provider_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PingQuery {
    pub provider_id: String,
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

pub async fn fetch_models(state: &ServerState, query: ModelsQuery) -> Result<Vec<String>> {
    probe_provider_models(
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

pub async fn ping_provider(state: &ServerState, query: PingQuery) -> Result<ProviderPing> {
    let provider = key_providers::get(&state.db, &query.provider_id)?;
    let (text, model, duration_ms) =
        ping_provider_live(&state.db, &state.secrets, &provider, query.model.as_deref()).await?;
    state.gateway.platform_forget(PROVIDER, &provider.name);
    if let Some(pool_id) = provider.api_format.builtin_pool_id() {
        state.gateway.platform_forget(pool_id, &provider.name);
    }
    Ok(ProviderPing {
        text,
        model,
        duration_ms,
    })
}
