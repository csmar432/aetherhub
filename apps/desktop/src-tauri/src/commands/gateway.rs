//! 本地网关命令。
//!
//! 网关默认关着；开 / 关 / 换当前号都是用户点击触发。状态一律整份返回（`GatewayStatus`），
//! 前端不用自己拼。**口令只经 `gateway_reveal_key` 一条路出去**，状态里只有「设了没设」。

use crate::commands::events;
use crate::state::AppState;
use aetherhub_core::{AppError, Result};
use aetherhub_gateway::models::CatalogEntry;
use aetherhub_gateway::playground::{self, TryEvent};
use aetherhub_gateway::provider::doubao::{
    DoubaoQrPoll, DoubaoQrStart, DoubaoSmsLoginResult, DoubaoSmsSendResult,
};
use aetherhub_gateway::provider::PoolBatchImportResult;
use aetherhub_gateway::reqlog::LogEntry;
use aetherhub_gateway::sub_keys::{
    SubKeyCreated, SubKeyInput, SubKeyPatch, SubKeyStatement, SubKeyView,
};
use aetherhub_gateway::{
    local_lan_ipv4s, probe_exit_ip, AccountIsolationOutcome, AutoPinOutcome, BundleExportOptions,
    BundleExportResult, BundleImportOptions, BundleImportResult, BundleInspectResult, ChannelInput,
    ChannelKeepalivePatch, ChannelPatch, DoubaoLocalProbe, ExitIpProbe, GatewaySettings,
    GatewayStatus, KeepalivePreset, KeepaliveStatus, KeepaliveSweepReport,
    LocalClientImportOutcome, LocalClientRadarItem, MediaJob, ModelRoutingRow, PlatformAccountView,
    ProxyTestOutcome, QuietHoursConfig, RecentRequest, RoutingPolicy, SettingsPatch,
    UnifiedPlatformPool, UsageSummary,
};
use aetherhub_playground::Endpoint;
use aetherhub_store::activity;
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

#[tauri::command(async)]
pub fn gateway_status(state: State<'_, AppState>) -> Result<GatewayStatus> {
    state.gateway.status()
}

/// 把运行中的网关解成「地址 + 口令」。**只在一次请求里活着**，不缓存、不落库。
///
/// 游乐场每次发送都走它：网关没开就在这里拦下来，几处对着网关发请求的地方说的是同一句话。
pub(crate) fn local_endpoint(state: &AppState) -> Result<Endpoint> {
    let status = state.gateway.status()?;
    let Some(running) = status.running else {
        return Err(AppError::invalid("本地网关没开。").with_hint("先在「本地网关」里开启。"));
    };
    Ok(Endpoint {
        base_url: running.base_url,
        api_key: state.gateway.api_key()?,
    })
}

/// 本地用量：最近 `days` 天方言口处理过的请求，按天 / 按模型 / 按账号聚合。
/// `tz_offset_min` 是前端的本地时区偏移（`-new Date().getTimezoneOffset()`），
/// 「今天」按用户墙上的钟算。
#[tauri::command(async)]
pub fn gateway_usage(
    state: State<'_, AppState>,
    days: u32,
    tz_offset_min: i32,
) -> Result<UsageSummary> {
    state.gateway.usage(days, tz_offset_min)
}

#[tauri::command(async)]
pub fn gateway_recent_usage(
    state: State<'_, AppState>,
    limit: usize,
) -> Result<Vec<RecentRequest>> {
    state.gateway.recent_usage(limit)
}

/// 模型广场的「本地」一列：每条通道各自报 `{通道}/{模型}`，带系列 / 档位 / 别名。
/// 订阅通道有号可接时才并进去。静态目录，不联网；某个号到底能不能跑其中某个模型，由上游在请求时裁决。
#[tauri::command(async)]
pub fn gateway_models(state: State<'_, AppState>) -> Vec<CatalogEntry> {
    state.gateway.catalog()
}

/// 一键刷新 ChatGPT 及全部活跃内置号池的实时模型目录（按区域每池抽 1 个健康号探源并广播写回同组账号）。
#[tauri::command]
pub async fn gateway_refresh_all_catalogs(
    state: State<'_, AppState>,
) -> Result<aetherhub_gateway::service::CatalogRefreshOutcome> {
    let out = state.gateway.refresh_all_catalogs().await;
    activity::info(
        &state.db,
        "gateway",
        None,
        format!(
            "全渠道模型目录同步完成：更新 {} 个号池 / {} 个账号（合计 {} 个模型，异常 {}）",
            out.refreshed_pools,
            out.refreshed_providers,
            out.total_models,
            out.errors.len()
        ),
    );
    Ok(out)
}

#[tauri::command]
pub async fn gateway_start(state: State<'_, AppState>) -> Result<GatewayStatus> {
    let proxy = state.gateway.settings().proxy_url;
    aetherhub_playground::set_outbound_proxy(proxy);
    let status = state.gateway.start().await?;
    if let Some(r) = &status.running {
        activity::info(
            &state.db,
            "gateway",
            None,
            format!("网关已开：{}", r.base_url),
        );
    }
    Ok(status)
}

#[tauri::command]
pub async fn gateway_stop(state: State<'_, AppState>) -> Result<GatewayStatus> {
    let status = state.gateway.stop().await?;
    activity::info(&state.db, "gateway", None, "网关已关");
    Ok(status)
}

#[tauri::command(async)]
pub fn gateway_update_settings(
    state: State<'_, AppState>,
    patch: SettingsPatch,
) -> Result<GatewaySettings> {
    let settings = state.gateway.update_settings(patch)?;
    aetherhub_playground::set_outbound_proxy(settings.proxy_url.clone());
    Ok(settings)
}

#[tauri::command]
pub async fn gateway_test_proxy(
    state: State<'_, AppState>,
    proxy_url: String,
) -> Result<ProxyTestOutcome> {
    state.gateway.test_proxy(&proxy_url).await
}

#[tauri::command(async)]
pub fn gateway_proxy_nodes_list(
    state: State<'_, AppState>,
) -> Vec<aetherhub_store::proxy_nodes::ProxyNode> {
    state.gateway.list_proxy_nodes()
}

#[tauri::command(async)]
pub fn gateway_proxy_node_upsert(
    state: State<'_, AppState>,
    input: aetherhub_store::proxy_nodes::ProxyNodeInput,
) -> Result<aetherhub_store::proxy_nodes::ProxyNode> {
    state.gateway.upsert_proxy_node(input)
}

#[tauri::command(async)]
pub fn gateway_proxy_node_delete(state: State<'_, AppState>, node_id: String) -> Result<bool> {
    state.gateway.delete_proxy_node(&node_id)
}

#[tauri::command(async)]
pub fn gateway_account_proxy_bindings_list(
    state: State<'_, AppState>,
) -> Vec<aetherhub_store::proxy_nodes::AccountProxyBinding> {
    state.gateway.list_account_proxy_bindings()
}

#[tauri::command(async)]
pub fn gateway_account_proxy_bind(
    state: State<'_, AppState>,
    platform: String,
    account_id: String,
    node_id: Option<String>,
) -> Result<Vec<aetherhub_store::proxy_nodes::AccountProxyBinding>> {
    state
        .gateway
        .bind_account_proxy(&platform, &account_id, node_id.as_deref())
}

#[tauri::command(async)]
pub fn gateway_account_proxy_auto_assign(
    state: State<'_, AppState>,
    platform: String,
    mode: Option<aetherhub_store::proxy_nodes::AutoAssignMode>,
) -> Result<aetherhub_store::proxy_nodes::AutoAssignOutcome> {
    state
        .gateway
        .auto_assign_account_proxies(&platform, mode.unwrap_or_default())
}

#[tauri::command(async)]
pub fn gateway_set_route(
    state: State<'_, AppState>,
    client: String,
    route: Option<aetherhub_gateway::routes::ClientRoute>,
) -> Result<GatewayStatus> {
    state.gateway.set_route(&client, route, None)?;
    state.gateway.status()
}

/// 把号放进网关的接力队。名单外的号网关一概不碰——这是用户显式点出来的动作，一次可以点几个。
#[tauri::command(async)]
pub fn gateway_enroll(state: State<'_, AppState>, labels: Vec<String>) -> Result<GatewayStatus> {
    let status = state.gateway.enroll(&labels)?;
    for l in &labels {
        activity::info(&state.db, "gateway", Some(l.as_str()), "加入网关号池");
    }
    Ok(status)
}

/// 把号移出接力队。它若正是当前号，接力立刻转到下一个。
#[tauri::command(async)]
pub fn gateway_unenroll(state: State<'_, AppState>, label: String) -> Result<GatewayStatus> {
    let status = state.gateway.unenroll(&label)?;
    activity::info(&state.db, "gateway", Some(label.as_str()), "移出网关号池");
    Ok(status)
}

/// 指定当前用哪个号。
#[tauri::command(async)]
pub fn gateway_set_current(state: State<'_, AppState>, label: String) -> Result<GatewayStatus> {
    let status = state.gateway.set_current(&label)?;
    activity::info(
        &state.db,
        "gateway",
        Some(label.as_str()),
        "手动指定网关当前号",
    );
    Ok(status)
}

/// 清掉耗尽 / 冷却记录（额度刚重置、或者想让它重试）。
#[tauri::command(async)]
pub fn gateway_reset_lane(state: State<'_, AppState>) -> Result<GatewayStatus> {
    state.gateway.reset_lane()
}

/// 用户建的一条通道：指定当前用哪个号。
#[tauri::command(async)]
pub fn gateway_channel_set_current(
    state: State<'_, AppState>,
    channel: String,
    label: String,
) -> Result<GatewayStatus> {
    let status = state.gateway.channel_set_current(&channel, &label)?;
    activity::info(
        &state.db,
        &channel,
        Some(label.as_str()),
        "手动指定通道当前号",
    );
    Ok(status)
}

/// 用户建的一条通道：清掉耗尽 / 冷却记录。
#[tauri::command(async)]
pub fn gateway_channel_reset_lane(
    state: State<'_, AppState>,
    channel: String,
) -> Result<GatewayStatus> {
    state.gateway.channel_reset_lane(&channel)
}

/// 某个平台的全部号：开没开、能不能用、已经在哪几条通道里。建通道、往通道里挑号时列它。
#[tauri::command(async)]
pub fn gateway_channel_accounts(
    state: State<'_, AppState>,
    platform: String,
) -> Result<Vec<PlatformAccountView>> {
    state.gateway.channel_accounts(&platform)
}

/// 新建一条通道：选平台、起前缀、挑号。
#[tauri::command(async)]
pub fn gateway_channel_create(
    state: State<'_, AppState>,
    input: ChannelInput,
) -> Result<GatewayStatus> {
    let platform = input.platform.clone();
    let members = input.members.len();
    let status = state.gateway.create_channel(input)?;
    if let Some(ch) = status.channels.last() {
        activity::info(
            &state.db,
            "gateway",
            None,
            format!(
                "新建通道「{}」（{}/，{platform}，{members} 个号）",
                ch.label, ch.id
            ),
        );
    }
    Ok(status)
}

/// 改一条通道的名字、换它的成员。前缀不能改。
#[tauri::command(async)]
pub fn gateway_channel_update(
    state: State<'_, AppState>,
    id: String,
    patch: ChannelPatch,
) -> Result<GatewayStatus> {
    let status = state.gateway.update_channel(&id, patch)?;
    activity::info(&state.db, "gateway", None, format!("修改了通道 {id}/"));
    Ok(status)
}

/// 删掉一条通道。它正借给 Mesh 设备的话一并停借：借出去的是这条通道，通道没了借约也该作废。
#[tauri::command]
pub async fn gateway_channel_delete(
    state: State<'_, AppState>,
    id: String,
) -> Result<GatewayStatus> {
    let key = id.trim().to_ascii_lowercase();
    let status = state.gateway.delete_channel(&key)?;
    let lent = state
        .mesh
        .get_status()
        .await
        .host_channels
        .into_iter()
        .find(|h| h.channel_id.eq_ignore_ascii_case(&key) && h.enabled);
    if let Some(mut host) = lent {
        host.enabled = false;
        host.allowed_models.clear();
        state.mesh.update_host_channel(host).await;
    }
    activity::info(&state.db, "gateway", None, format!("删除了通道 {key}/"));
    Ok(status)
}

/// 一个号在这个平台的哪几条通道里（整份换掉）。账号详情里勾选通道用。
#[tauri::command(async)]
pub fn gateway_account_channels(
    state: State<'_, AppState>,
    platform: String,
    account_id: String,
    channels: Vec<String>,
) -> Result<GatewayStatus> {
    state
        .gateway
        .set_account_channels(&platform, &account_id, &channels)
}

/// 账号页「用这个」：它在这个平台的哪几条通道里，就在哪几条里当当前号。
#[tauri::command(async)]
pub fn gateway_platform_set_current(
    state: State<'_, AppState>,
    platform: String,
    label: String,
) -> Result<GatewayStatus> {
    let status = state.gateway.platform_set_current(&platform, &label)?;
    activity::info(
        &state.db,
        &platform,
        Some(label.as_str()),
        "手动指定通道当前号",
    );
    Ok(status)
}

/// 账号页「重置接力状态」：这个平台的每条通道都清掉耗尽 / 冷却。
#[tauri::command(async)]
pub fn gateway_platform_reset_lane(
    state: State<'_, AppState>,
    platform: String,
) -> Result<GatewayStatus> {
    state.gateway.platform_reset_lane(&platform)
}

/// 最近的异步媒体任务（生视频）。
#[tauri::command(async)]
pub fn gateway_media_jobs(state: State<'_, AppState>, limit: Option<usize>) -> Vec<MediaJob> {
    state.gateway.media_jobs(limit.unwrap_or(20))
}

/// 最近请求的明细（只在内存里，新的在前）。
#[tauri::command(async)]
pub fn gateway_requests(state: State<'_, AppState>, limit: Option<usize>) -> Vec<LogEntry> {
    state.gateway.requests(limit.unwrap_or(100))
}

#[tauri::command(async)]
pub fn gateway_clear_requests(state: State<'_, AppState>) {
    state.gateway.clear_requests();
}

/// 秘密的唯一 IPC 出口。它是本机回环口令，不是上游凭证，但同样只在用户显式点「显示」时给。
#[tauri::command(async)]
pub fn gateway_reveal_key(state: State<'_, AppState>) -> Result<String> {
    let key = state.gateway.api_key()?;
    activity::info(&state.db, "gateway", None, "查看网关口令");
    Ok(key)
}

/// 换一把口令。已经配了旧口令的客户端会立刻 401。
#[tauri::command(async)]
pub fn gateway_rotate_key(state: State<'_, AppState>) -> Result<String> {
    let key = state.gateway.rotate_api_key()?;
    activity::info(&state.db, "gateway", None, "更换网关口令");
    Ok(key)
}

// ── 分发子密钥（Sub-Keys）与三段式 Nexus Cursor JWT ──────────────────────────

#[tauri::command(async)]
pub fn gateway_sub_keys_list(state: State<'_, AppState>) -> Result<Vec<SubKeyView>> {
    state.gateway.sub_keys_list()
}

#[tauri::command(async)]
pub fn gateway_sub_key_create(
    state: State<'_, AppState>,
    input: SubKeyInput,
) -> Result<SubKeyCreated> {
    let created = state.gateway.sub_key_create(input)?;
    activity::info(
        &state.db,
        "gateway",
        Some(&created.sub_key.label),
        format!("新建分发子密钥（{}）", created.sub_key.key_hint),
    );
    Ok(created)
}

#[tauri::command(async)]
pub fn gateway_sub_key_update(
    state: State<'_, AppState>,
    id: String,
    patch: SubKeyPatch,
) -> Result<SubKeyView> {
    let updated = state.gateway.sub_key_update(&id, patch)?;
    activity::info(
        &state.db,
        "gateway",
        Some(&updated.label),
        format!("修改了分发子密钥（{}）", updated.key_hint),
    );
    Ok(updated)
}

#[tauri::command(async)]
pub fn gateway_sub_key_delete(state: State<'_, AppState>, id: String) -> Result<()> {
    state.gateway.sub_key_delete(&id)?;
    activity::info(&state.db, "gateway", None, format!("已删除子密钥 {id}"));
    Ok(())
}

#[tauri::command(async)]
pub fn gateway_sub_key_reveal(state: State<'_, AppState>, id: String) -> Result<String> {
    let key = state.gateway.sub_key_reveal(&id)?;
    activity::warn(
        &state.db,
        "gateway",
        None,
        format!("已查看分发子密钥明文（{id}）"),
    );
    Ok(key)
}

#[tauri::command(async)]
pub fn gateway_sub_key_settle_reset(state: State<'_, AppState>, id: String) -> Result<SubKeyView> {
    let view = state.gateway.sub_key_settle_reset(&id)?;
    activity::info(
        &state.db,
        "gateway",
        Some(&view.label),
        "已结清并重置子密钥当前计费周期",
    );
    Ok(view)
}

#[tauri::command(async)]
pub fn gateway_sub_key_statement(
    state: State<'_, AppState>,
    id: String,
    cny_rate: Option<f64>,
) -> Result<SubKeyStatement> {
    state.gateway.sub_key_statement(&id, cny_rate)
}

#[tauri::command(async)]
pub fn gateway_mint_cursor_jwt(
    state: State<'_, AppState>,
    sub_key_id: Option<String>,
) -> Result<String> {
    state.gateway.mint_cursor_jwt(sub_key_id.as_deref())
}

#[tauri::command]
pub fn gateway_local_ips() -> Vec<String> {
    local_lan_ipv4s()
}

#[tauri::command(async)]
pub fn bundle_inspect(
    state: State<'_, AppState>,
    text: String,
    platform: Option<String>,
    safe_disabled: Option<bool>,
    protect_existing: Option<bool>,
    allow_expired: Option<bool>,
) -> Result<BundleInspectResult> {
    state.gateway.inspect_bundle(BundleImportOptions {
        text,
        platform,
        note: None,
        auto_channel: false,
        safe_disabled: safe_disabled.unwrap_or(true),
        protect_existing: protect_existing.unwrap_or(true),
        allow_expired: allow_expired.unwrap_or(false),
        proxy_node_id: None,
        auto_pin_machine_id: true,
    })
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn bundle_import(
    state: State<'_, AppState>,
    text: String,
    platform: Option<String>,
    note: Option<String>,
    auto_channel: Option<bool>,
    safe_disabled: Option<bool>,
    protect_existing: Option<bool>,
    allow_expired: Option<bool>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<BundleImportResult> {
    let res = state
        .gateway
        .import_bundle(BundleImportOptions {
            text,
            platform,
            note,
            auto_channel: auto_channel.unwrap_or(true),
            safe_disabled: safe_disabled.unwrap_or(false),
            protect_existing: protect_existing.unwrap_or(true),
            allow_expired: allow_expired.unwrap_or(false),
            proxy_node_id,
            auto_pin_machine_id: auto_pin_machine_id.unwrap_or(true),
        })
        .await?;
    activity::info(
        &state.db,
        "accounts",
        None,
        format!(
            "统一 JSON 导入：成功 {} 个账号（修复 {}，拦截 {}，防降级 {}，跳过 {}）",
            res.accepted, res.repaired, res.blocked, res.protected, res.failed
        ),
    );
    Ok(res)
}

#[tauri::command(async)]
pub fn bundle_export(
    state: State<'_, AppState>,
    options: Option<BundleExportOptions>,
) -> Result<BundleExportResult> {
    let res = state.gateway.export_bundle(options.unwrap_or_default())?;
    activity::warn(
        &state.db,
        "accounts",
        None,
        format!("已导出 {} 个账号的明文 JSON 凭证包", res.total),
    );
    Ok(res)
}

/// 「试一下」推给前端的一帧：带上请求 id，同一页里连点两次也分得清。
#[derive(Debug, Clone, Serialize)]
pub struct TryFrame {
    pub id: String,
    #[serde(flatten)]
    pub event: TryEvent,
}

/// 模型广场「试一下」：对着**正在运行的**网关发一句话，逐帧用事件推回去。
///
/// 走网关自己的 HTTP 口而不是直接调上游——用户想验证的就是「这个地址、这把口令」。
/// 命令本身等流走完才返回；中途的字都在 `gateway://try` 事件里。
#[tauri::command]
pub async fn gateway_try(
    app: AppHandle,
    state: State<'_, AppState>,
    request_id: String,
    model: String,
    prompt: String,
) -> Result<()> {
    let status = state.gateway.status()?;
    let Some(running) = status.running else {
        return Err(AppError::invalid("网关没开。").with_hint("先在「使用 → 本地网关」里开启。"));
    };
    let key = state.gateway.api_key()?;
    let prompt = prompt.trim().to_string();
    if prompt.is_empty() {
        return Err(AppError::invalid("说点什么再试。"));
    }
    let id = request_id.clone();
    playground::run(&running.base_url, &key, &model, &prompt, |event| {
        let _ = app.emit(
            events::GATEWAY_TRY,
            TryFrame {
                id: id.clone(),
                event,
            },
        );
    })
    .await
}

#[tauri::command(async)]
pub fn gateway_get_routing_policy(state: State<'_, AppState>) -> Result<RoutingPolicy> {
    Ok(state.gateway.routing_policy())
}

#[tauri::command(async)]
pub fn gateway_set_routing_policy(
    state: State<'_, AppState>,
    policy: RoutingPolicy,
) -> Result<RoutingPolicy> {
    let saved = state.gateway.set_routing_policy(policy)?;
    activity::info(
        &state.db,
        "gateway",
        None,
        format!(
            "已更新多厂商路由优先级（统一聚合：{}，跨通道容灾：{}，专属覆盖 {} 个模型）",
            if saved.unified_bare_routing {
                "开"
            } else {
                "关"
            },
            if saved.cross_channel_failover {
                "开"
            } else {
                "关"
            },
            saved.model_priorities.len()
        ),
    );
    Ok(saved)
}

#[tauri::command(async)]
pub fn gateway_model_routing_matrix(state: State<'_, AppState>) -> Result<Vec<ModelRoutingRow>> {
    Ok(state.gateway.model_routing_matrix())
}

#[tauri::command(async)]
pub fn pool_workbuddy_batch_import(
    state: State<'_, AppState>,
    lines: String,
    base_url: Option<String>,
    models: Option<Vec<String>>,
) -> Result<PoolBatchImportResult> {
    let res = state
        .gateway
        .batch_import_workbuddy_pool(&lines, base_url.as_deref(), models);
    if res.imported > 0 {
        activity::info(
            &state.db,
            "accounts",
            None,
            format!("WorkBuddy 号池批量导入 {} 个账号", res.imported),
        );
    }
    Ok(res)
}

#[tauri::command(async)]
pub fn pool_doubao_batch_import(
    state: State<'_, AppState>,
    lines: String,
    models: Option<Vec<String>>,
) -> Result<PoolBatchImportResult> {
    let res = state.gateway.batch_import_doubao_pool(&lines, models);
    if res.imported > 0 {
        activity::info(
            &state.db,
            "accounts",
            None,
            format!("豆包号池批量导入 {} 个账号", res.imported),
        );
    }
    Ok(res)
}

#[tauri::command(async)]
pub fn pool_preset_batch_import(
    state: State<'_, AppState>,
    preset_id: String,
    lines: String,
    models: Option<Vec<String>>,
) -> Result<PoolBatchImportResult> {
    let res = state
        .gateway
        .batch_import_preset_provider(&preset_id, &lines, models);
    if res.imported > 0 {
        activity::info(
            &state.db,
            "accounts",
            None,
            format!("划算渠道（{}）批量导入 {} 把 Key", preset_id, res.imported),
        );
    }
    Ok(res)
}

#[tauri::command(async)]
pub fn doubao_probe_local(state: State<'_, AppState>) -> DoubaoLocalProbe {
    state.gateway.probe_local_doubao()
}

#[tauri::command]
pub async fn doubao_qr_start(
    state: State<'_, AppState>,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
) -> Result<DoubaoQrStart> {
    state
        .gateway
        .start_doubao_qr_login(account_name, proxy_node_id)
        .await
}

#[tauri::command]
pub async fn doubao_qr_poll(
    state: State<'_, AppState>,
    session_id: String,
) -> Result<DoubaoQrPoll> {
    let res = state.gateway.poll_doubao_qr_login(&session_id).await?;
    if let Some(ref saved) = res.provider {
        activity::info(
            &state.db,
            "accounts",
            Some(saved.name.as_str()),
            "已通过内置扫码登录导入豆包账号（并自动锁定独立固定机器码）",
        );
    }
    Ok(res)
}

#[tauri::command]
pub fn doubao_qr_cancel(state: State<'_, AppState>, session_id: String) -> bool {
    state.gateway.cancel_doubao_qr_login(&session_id)
}

#[tauri::command]
pub async fn doubao_sms_send(
    state: State<'_, AppState>,
    phone: String,
    country_code: Option<String>,
    account_name: Option<String>,
    proxy_node_id: Option<String>,
) -> Result<DoubaoSmsSendResult> {
    state
        .gateway
        .send_doubao_sms_code(&phone, country_code.as_deref(), account_name, proxy_node_id)
        .await
}

#[tauri::command]
pub async fn doubao_sms_login(
    state: State<'_, AppState>,
    session_id: String,
    code: String,
    auto_pin_machine_id: Option<bool>,
) -> Result<DoubaoSmsLoginResult> {
    let res = state
        .gateway
        .complete_doubao_sms_login(&session_id, &code, auto_pin_machine_id.unwrap_or(true))
        .await?;
    activity::info(
        &state.db,
        "accounts",
        Some(res.provider.name.as_str()),
        "已通过手机验证码登录导入豆包账号",
    );
    Ok(res)
}

#[tauri::command(async)]
pub fn gateway_account_auto_pin_machine_ids(
    state: State<'_, AppState>,
    platform: Option<String>,
) -> Result<AutoPinOutcome> {
    let out = state
        .gateway
        .auto_pin_missing_machine_ids(platform.as_deref())?;
    if out.pinned > 0 {
        activity::info(
            &state.db,
            "accounts",
            platform.as_deref(),
            format!(
                "已为 {} 个账号批量生成独立 64 位固定机器码（已有 {} / 共 {}）",
                out.pinned, out.already_pinned, out.total
            ),
        );
    }
    Ok(out)
}

#[tauri::command(async)]
pub fn gateway_apply_account_isolation(
    state: State<'_, AppState>,
    platform: String,
    account_id: String,
    account_label: String,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<AccountIsolationOutcome> {
    state.gateway.apply_account_isolation(
        &platform,
        &account_id,
        &account_label,
        proxy_node_id.as_deref(),
        auto_pin_machine_id.unwrap_or(true),
    )
}

#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
pub fn pool_builtin_batch_import(
    state: State<'_, AppState>,
    platform: String,
    lines: String,
    base_url: Option<String>,
    models: Option<Vec<String>>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
    safe_disabled: Option<bool>,
) -> Result<PoolBatchImportResult> {
    let res = state.gateway.batch_import_builtin_pool_with_isolation(
        &platform,
        &lines,
        base_url.as_deref(),
        models,
        proxy_node_id.as_deref(),
        auto_pin_machine_id.unwrap_or(true),
        safe_disabled.unwrap_or(false),
    );
    if res.imported > 0 {
        activity::info(
            &state.db,
            "accounts",
            None,
            format!("{platform} 号池批量导入 {} 个账号", res.imported),
        );
    }
    Ok(res)
}

#[tauri::command(async)]
pub fn local_clients_scan(state: State<'_, AppState>) -> Result<Vec<LocalClientRadarItem>> {
    Ok(state.gateway.scan_local_clients())
}

#[tauri::command]
pub async fn local_client_import(
    state: State<'_, AppState>,
    platform: String,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<LocalClientImportOutcome> {
    let out = state
        .gateway
        .import_local_client_with_isolation(
            &platform,
            proxy_node_id.as_deref(),
            auto_pin_machine_id.unwrap_or(true),
        )
        .await?;
    if out.imported > 0 {
        activity::info(
            &state.db,
            "accounts",
            out.names.first().map(String::as_str),
            &out.message,
        );
    }
    Ok(out)
}

#[tauri::command(async)]
pub fn gateway_pool_overview(state: State<'_, AppState>) -> Result<Vec<UnifiedPlatformPool>> {
    Ok(state.gateway.pool_overview())
}

#[tauri::command(async)]
pub fn gateway_pool_set_members(
    state: State<'_, AppState>,
    platform: String,
    account_ids: Vec<String>,
) -> Result<GatewayStatus> {
    let count = account_ids.len();
    let status = state.gateway.pool_set_members(&platform, account_ids)?;
    activity::info(
        &state.db,
        "gateway",
        None,
        format!("更新 {platform} 聚合号池参战成员（{count} 个账号）"),
    );
    Ok(status)
}

#[tauri::command(async)]
pub fn gateway_pool_toggle_account(
    state: State<'_, AppState>,
    platform: String,
    account_id: String,
    enrolled: bool,
) -> Result<GatewayStatus> {
    let status = state
        .gateway
        .pool_toggle_account(&platform, &account_id, enrolled)?;
    activity::info(
        &state.db,
        "gateway",
        Some(account_id.as_str()),
        format!(
            "{} {platform} 聚合号池",
            if enrolled { "加入" } else { "移出" }
        ),
    );
    Ok(status)
}

#[tauri::command]
pub async fn gateway_probe_exit_ip(proxy_url: Option<String>) -> Result<ExitIpProbe> {
    probe_exit_ip(proxy_url.as_deref())
        .await
        .map_err(AppError::invalid)
}

#[tauri::command(async)]
pub fn keepalive_status(state: State<'_, AppState>) -> Result<KeepaliveStatus> {
    Ok(state.gateway.keepalive_status())
}

#[tauri::command(async)]
pub fn keepalive_set_config(
    state: State<'_, AppState>,
    enabled: Option<bool>,
    auto_resync_local: Option<bool>,
    interval_secs: Option<u64>,
    preset: Option<KeepalivePreset>,
    quiet_hours: Option<QuietHoursConfig>,
    reset_channels: Option<bool>,
) -> Result<KeepaliveStatus> {
    let status = state.gateway.keepalive_set_config(
        enabled,
        auto_resync_local,
        interval_secs,
        preset,
        quiet_hours,
        reset_channels,
    )?;
    activity::info(
        &state.db,
        "keepalive",
        None,
        format!(
            "更新全渠道保活配置：{}，本机热同步 {}，周期 {}s",
            if status.enabled {
                "已开启"
            } else {
                "已暂停"
            },
            if status.auto_resync_local {
                "开"
            } else {
                "关"
            },
            status.interval_secs
        ),
    );
    Ok(status)
}

#[tauri::command(async)]
pub fn keepalive_set_channel_config(
    state: State<'_, AppState>,
    patch: ChannelKeepalivePatch,
) -> Result<KeepaliveStatus> {
    let plat = patch.platform.clone();
    let status = state.gateway.keepalive_set_channel_config(patch)?;
    activity::info(
        &state.db,
        "keepalive",
        Some(&plat),
        format!("已更新 {plat} 渠道个性化保活策略"),
    );
    Ok(status)
}

#[tauri::command(async)]
pub fn keepalive_reset_circuit(
    state: State<'_, AppState>,
    platform: Option<String>,
) -> Result<KeepaliveStatus> {
    let status = state.gateway.keepalive_reset_circuit(platform.as_deref());
    activity::info(
        &state.db,
        "keepalive",
        platform.as_deref(),
        match platform.as_deref() {
            Some(p) => format!("已重置 {p} 保活熔断器与退避状态"),
            None => "已重置全部渠道保活熔断器".to_string(),
        },
    );
    Ok(status)
}

#[tauri::command]
pub async fn keepalive_run_now(
    state: State<'_, AppState>,
    platform: Option<String>,
) -> Result<KeepaliveSweepReport> {
    let report = state.gateway.keepalive_run_now(platform.as_deref()).await;
    activity::info(
        &state.db,
        "keepalive",
        platform.as_deref(),
        format!(
            "手动保活巡检完成（{}）：检查 {} 个，续期 {}，心跳 {}，本机热同步 {}，异常 {}",
            platform.as_deref().unwrap_or("全部渠道"),
            report.checked,
            report.refreshed,
            report.heartbeats,
            report.resynced,
            report.errors
        ),
    );
    Ok(report)
}
