//! Clash Verge 多端口节点导入、节点质量评级与智能 1:1 独享分配 Tauri 命令。

use crate::state::AppState;
use aetherhub_core::Result;
use aetherhub_gateway::clash_verge::{
    ClashApplyListenersOptions, ClashApplyListenersOutcome, ClashImportOptions, ClashImportOutcome,
    ClashRollbackOutcome, ClashVergeDetection,
};
use aetherhub_gateway::proxy_allocator::AccountPriorityProfile;
use aetherhub_gateway::proxy_quality::NodeEvaluationResult;
use aetherhub_store::activity;
use aetherhub_store::proxy_nodes::{AutoAssignOutcome, SmartAssignOptions};
use tauri::State;

/// 探测本机 Clash Verge / Clash Verge Rev 配置目录、活跃订阅、现有多端口监听器与可用节点。
#[tauri::command]
pub async fn gateway_clash_verge_detect(
    state: State<'_, AppState>,
    custom_dir: Option<String>,
) -> Result<ClashVergeDetection> {
    state
        .gateway
        .clash_verge_detect(custom_dir.as_deref())
        .await
}

/// 将 Clash Verge 已有的多端口监听器一键导入代理节点池（幂等去重）。
#[tauri::command]
pub async fn gateway_clash_verge_import_nodes(
    state: State<'_, AppState>,
    options: Option<ClashImportOptions>,
) -> Result<ClashImportOutcome> {
    let out = state
        .gateway
        .clash_verge_import_nodes(options.unwrap_or_default())
        .await?;
    if out.total_imported > 0 {
        activity::info(
            &state.db,
            "gateway",
            None,
            format!(
                "从 Clash Verge 导入代理节点：新增 {} 个，更新 {} 个",
                out.created, out.updated
            ),
        );
    }
    Ok(out)
}

/// 非破坏性生成并写入 Clash Verge 多端口监听器配置（自动备份 + 幂等围栏 + 尝试热重载）。
#[tauri::command]
pub async fn gateway_clash_verge_apply_listeners(
    state: State<'_, AppState>,
    options: Option<ClashApplyListenersOptions>,
) -> Result<ClashApplyListenersOutcome> {
    let out = state
        .gateway
        .clash_verge_apply_listeners(options.unwrap_or_default())
        .await?;
    if out.applied {
        activity::info(
            &state.db,
            "gateway",
            None,
            format!(
                "已为 Clash Verge 写入 {} 个多端口监听器（策略：{}，热重载：{}）",
                out.listeners_count,
                out.strategy,
                if out.reloaded {
                    "成功"
                } else {
                    "待手动重载"
                }
            ),
        );
    }
    Ok(out)
}

/// 回滚最近一次对 Clash Verge 多端口监听器配置的写入。
#[tauri::command]
pub async fn gateway_clash_verge_rollback_listeners(
    state: State<'_, AppState>,
    custom_dir: Option<String>,
) -> Result<ClashRollbackOutcome> {
    let out = state
        .gateway
        .clash_verge_rollback_listeners(custom_dir.as_deref())
        .await?;
    if out.restored {
        activity::info(
            &state.db,
            "gateway",
            None,
            format!("已回滚 Clash Verge 多端口监听器配置：{}", out.message),
        );
    }
    Ok(out)
}

/// 并发评估代理节点质量（出口 IP、纯净度、延迟、OpenAI/Claude/Google/Cursor/CN 探活与 S/A/B/C/F 评级）。
#[tauri::command]
pub async fn gateway_proxy_nodes_evaluate(
    state: State<'_, AppState>,
    node_ids: Option<Vec<String>>,
    concurrency: Option<usize>,
) -> Result<Vec<NodeEvaluationResult>> {
    state
        .gateway
        .evaluate_proxy_nodes(node_ids, concurrency)
        .await
}

/// 执行智能 1:1 独享优先 + 低配额尾部共享溢出代理节点分配。
#[tauri::command(async)]
pub fn gateway_account_proxy_smart_assign(
    state: State<'_, AppState>,
    options: Option<SmartAssignOptions>,
) -> Result<AutoAssignOutcome> {
    let out = state
        .gateway
        .smart_auto_assign_account_proxies(options.unwrap_or_default())?;
    activity::info(
        &state.db,
        "gateway",
        Some(out.platform.as_str()),
        format!(
            "智能线路分配完成：独享 {} 个，低配额共享 {} 个，未分配 {} 个",
            out.exclusive_assigned, out.shared_overflow_assigned, out.unassigned_due_to_cap
        ),
    );
    Ok(out)
}

/// 列出指定平台（或 `"all"` 全 18 渠道）所有账号的价值分级与风控优先级画像。
#[tauri::command(async)]
pub fn gateway_account_priority_profiles(
    state: State<'_, AppState>,
    platform: Option<String>,
) -> Result<Vec<AccountPriorityProfile>> {
    Ok(state
        .gateway
        .list_account_priority_profiles(platform.as_deref().unwrap_or("all")))
}
