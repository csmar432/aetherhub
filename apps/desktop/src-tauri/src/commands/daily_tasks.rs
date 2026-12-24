//! 每日签到、活动领奖（猫猫旅行 / 成长任务 / 活动礼包）与额度余额同步 Tauri 命令。

use crate::state::AppState;
use aetherhub_gateway::daily_tasks::{DailyActionLedgerEntry, DailyTaskSweepReport};
use aetherhub_gateway::KeepaliveStatus;
use aetherhub_store::activity;
use tauri::State;

/// 立即手动执行每日签到 / 活动领奖 / 额度同步（可按渠道、具体动作与单个账号筛选）。
#[tauri::command]
pub async fn keepalive_run_daily_now(
    state: State<'_, AppState>,
    platform: Option<String>,
    action: Option<String>,
    account_id: Option<String>,
) -> Result<DailyTaskSweepReport, String> {
    let report = state
        .gateway
        .keepalive_run_daily_now(
            platform.as_deref(),
            action.as_deref(),
            account_id.as_deref(),
        )
        .await;
    activity::info(
        &state.db,
        "keepalive",
        platform.as_deref(),
        format!(
            "每日任务执行完成（{}{}{}）：检查 {} 项，完成 {}，已签 {}，跳过 {}，失败 {}",
            platform.as_deref().unwrap_or("全部渠道"),
            action
                .as_deref()
                .map(|a| format!(" / {a}"))
                .unwrap_or_default(),
            account_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|id| format!(" / 账号 {id}"))
                .unwrap_or_default(),
            report.checked,
            report.done,
            report.already_done,
            report.skipped,
            report.failed
        ),
    );
    Ok(report)
}

/// 读取持久化每日任务账本（近 7 天记录，支持按平台筛选）。
#[tauri::command]
pub fn keepalive_daily_ledger(
    state: State<'_, AppState>,
    platform: Option<String>,
) -> Result<Vec<DailyActionLedgerEntry>, String> {
    Ok(state.gateway.keepalive_daily_ledger(platform.as_deref()))
}

/// 更新每日任务自动执行的全局开关与自然错峰时间窗（本地时钟小时）。
#[tauri::command]
pub fn keepalive_set_daily_config(
    state: State<'_, AppState>,
    daily_tasks_enabled: Option<bool>,
    daily_start_hour: Option<u8>,
    daily_end_hour: Option<u8>,
) -> Result<KeepaliveStatus, String> {
    let status = state
        .gateway
        .keepalive_set_daily_config(daily_tasks_enabled, daily_start_hour, daily_end_hour)
        .map_err(|e| e.to_string())?;
    activity::info(
        &state.db,
        "keepalive",
        None,
        format!(
            "更新每日任务配置：{}，执行窗口 {:02}:00–{:02}:00",
            if status.daily_tasks_enabled {
                "已开启自动签到/同步"
            } else {
                "仅手动触发"
            },
            status.daily_start_hour,
            status.daily_end_hour
        ),
    );
    Ok(status)
}
