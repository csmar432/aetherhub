//! 全渠道每日签到、活动领奖（猫猫旅行 / 成长任务 / 活动礼包）与额度余额同步引擎。
//!
//! 与 [`crate::keepalive`] 共享后台调度守护，但严格隔离以下三条防风控与可靠性红线：
//! 1. **独立熔断器（`DailyCircuitBreaker`）**：每日任务连续失败达到 5 次后当日熔断、次日自动重置，
//!    绝不影响令牌续期/心跳保活熔断状态；
//! 2. **强代理隔离门禁**：开启 `strict_proxy_isolation` 时，未绑定专属代理节点的账号一律跳过签到，
//!    绝不经本机直连 IP 暴露批量账号；
//! 3. **自然错峰防并发脉冲**：自动巡检仅在可配置的本地时间窗（默认 `08:00..22:00`）内执行，
//!    按 `sha256(date:platform:account_id)` 为每个账号分配确定性分钟槽位，相邻调用叠加 250–900ms 抖动；
//!    WorkBuddy 签到前严格校验令牌过期，过期直接返回 `auth_expired` 且绝不触发刷新，严守 60–180s 防吊销策略。

use crate::outbound;
use crate::provider::{
    bailian_coding, codearts, doubao, iflow, kimicode, loomy, opencode_zen, quwork, qwen_code,
    raccoon, trae, workbuddy,
};
use crate::service::GatewayService;
use aetherhub_core::{now_iso, Result};
use aetherhub_store::key_providers::KeyProvider;
use aetherhub_store::{settings, Db, QoderSecret, SecretStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use time::{Date, Month, OffsetDateTime};
use uuid::Uuid;

pub const SETTING_DAILY_LEDGER: &str = "gateway.keepalive.daily_ledger";
pub const DEFAULT_DAILY_START_HOUR: u8 = 8;
pub const DEFAULT_DAILY_END_HOUR: u8 = 22;
pub const DAILY_FAILURE_THRESHOLD: u32 = 5;
pub const DAILY_LEDGER_RETENTION_DAYS: i64 = 7;

const STRICT_PROXY_SKIP_MSG: &str = "严格防串号模式：未绑定独立线路，已跳过签到";
const DAILY_HTTP_TIMEOUT: Duration = Duration::from_secs(18);

/// 每日任务类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DailyTaskKind {
    CheckIn,
    Activity,
    QuotaSync,
}

impl DailyTaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CheckIn => "check_in",
            Self::Activity => "activity",
            Self::QuotaSync => "quota_sync",
        }
    }

    pub fn event_action(self) -> &'static str {
        match self {
            Self::CheckIn => "checkin",
            Self::Activity => "reward",
            Self::QuotaSync => "quota",
        }
    }
}

/// 声明式渠道每日动作规格（表驱动 SSOT）。
#[derive(Debug, Clone, Copy)]
pub struct DailyActionSpec {
    pub id: &'static str,
    pub kind: DailyTaskKind,
    pub label: &'static str,
    pub hint: &'static str,
    pub default_enabled: bool,
}

/// 面向前端的单渠道每日动作视图。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DailyActionView {
    pub id: String,
    pub kind: DailyTaskKind,
    pub label: String,
    pub hint: String,
    pub enabled: bool,
    pub today_done: usize,
    pub today_total: usize,
    pub last_summary: Option<String>,
}

/// 持久化每日任务账本条目（按 `platform:account_id:action_id` 索引，保留近 7 天）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DailyActionLedgerEntry {
    pub platform: String,
    pub account_id: String,
    pub account_label: String,
    pub action_id: String,
    pub action_label: String,
    /// 本地日历日期 `YYYY-MM-DD`。
    pub last_date: String,
    /// RFC3339 执行时间。
    pub last_at: String,
    /// `"done"` | `"already_done"` | `"skipped"` | `"auth_expired"` | `"error"`
    pub status: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reward_delta: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub balance_text: Option<String>,
}

/// 单次每日任务巡检汇总报告。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyTaskSweepReport {
    pub checked: usize,
    pub done: usize,
    pub already_done: usize,
    pub skipped: usize,
    pub failed: usize,
    pub entries: Vec<DailyActionLedgerEntry>,
}

/// 内部单动作执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionExecutionOutcome {
    pub status: &'static str,
    pub summary: String,
    pub reward_delta: Option<String>,
    pub balance_text: Option<String>,
}

impl ActionExecutionOutcome {
    fn done(
        summary: impl Into<String>,
        reward_delta: Option<String>,
        balance_text: Option<String>,
    ) -> Self {
        Self {
            status: "done",
            summary: summary.into(),
            reward_delta,
            balance_text,
        }
    }

    fn already_done(summary: impl Into<String>, balance_text: Option<String>) -> Self {
        Self {
            status: "already_done",
            summary: summary.into(),
            reward_delta: None,
            balance_text,
        }
    }

    fn skipped(summary: impl Into<String>) -> Self {
        Self {
            status: "skipped",
            summary: summary.into(),
            reward_delta: None,
            balance_text: None,
        }
    }

    fn auth_expired(summary: impl Into<String>) -> Self {
        Self {
            status: "auth_expired",
            summary: summary.into(),
            reward_delta: None,
            balance_text: None,
        }
    }

    fn error(summary: impl Into<String>) -> Self {
        Self {
            status: "error",
            summary: summary.into(),
            reward_delta: None,
            balance_text: None,
        }
    }
}

// ── 已验证渠道每日动作注册表 ────────────────────────────────────────────────────

const WORKBUDDY_ACTIONS: &[DailyActionSpec] = &[
    DailyActionSpec {
        id: "daily_checkin",
        kind: DailyTaskKind::CheckIn,
        label: "每日签到",
        hint: "查询当日签到状态并幂等签到；严守防吊销策略，令牌过期不主动刷新（企业号自动跳过）",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "benefits_claim",
        kind: DailyTaskKind::Activity,
        label: "补偿/新人礼包领取",
        hint: "检查并领取异常补偿与新人赠送礼包（企业号自动跳过）",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "buddy_travel",
        kind: DailyTaskKind::Activity,
        label: "猫猫旅行收菜/出发",
        hint: "到达自动收菜领奖，空闲自动派猫出发旅行",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "growth_tasks",
        kind: DailyTaskKind::Activity,
        label: "成长任务/连登领奖",
        hint: "自动接取免费成长任务、领取已完成任务奖励并兑换可用连登档位",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "credits_sync",
        kind: DailyTaskKind::QuotaSync,
        label: "积分余额同步",
        hint: "同步 WorkBuddy 个人有效未过期资源包或企业账户当前积分余量",
        default_enabled: true,
    },
];

const LOOMY_ACTIONS: &[DailyActionSpec] = &[
    DailyActionSpec {
        id: "first_login",
        kind: DailyTaskKind::CheckIn,
        label: "每日首登领积分",
        hint: "携带双鉴权头与 W3C traceparent 触发每日首登领积分并同步当日余额",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "onboarding_tasks",
        kind: DailyTaskKind::Activity,
        label: "日常任务领奖",
        hint: "扫描未完成的新手/日常任务键值并自动完成领奖",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "credits_sync",
        kind: DailyTaskKind::QuotaSync,
        label: "积分余额同步",
        hint: "通过 /api/v1/points/records 只读同步 Loomy 当前可用与当日积分余额",
        default_enabled: true,
    },
];

const RACCOON_ACTIONS: &[DailyActionSpec] = &[
    DailyActionSpec {
        id: "daily_checkin",
        kind: DailyTaskKind::CheckIn,
        label: "每日登录领积分",
        hint: "查询每日积分状态并调用桌面端登录积分发放接口领取奖励",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "credits_sync",
        kind: DailyTaskKind::QuotaSync,
        label: "积分余额同步",
        hint: "通过 /api/web/points/v1/balance 同步商汤小浣熊当前可用积分余额",
        default_enabled: true,
    },
];

const QUWORK_ACTIONS: &[DailyActionSpec] = &[
    DailyActionSpec {
        id: "monthly_gifts",
        kind: DailyTaskKind::Activity,
        label: "每日/月度福利领取",
        hint: "查询 QuWork 用户权益与月度福利（接口差异平滑降级，不影响保活）",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "credits_sync",
        kind: DailyTaskKind::QuotaSync,
        label: "积分余额同步",
        hint: "同步 QuWork 用户积分总额（points_entitlement.total_points）",
        default_enabled: true,
    },
];

const TRAE_ACTIONS: &[DailyActionSpec] = &[
    DailyActionSpec {
        id: "checkin_credits",
        kind: DailyTaskKind::CheckIn,
        label: "成长积分签到",
        hint: "检查 Trae 成长积分签到状态并在可签到时自动领取（每号独立 16 位数字设备指纹）",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "credits_sync",
        kind: DailyTaskKind::QuotaSync,
        label: "额度余额同步",
        hint: "通过 /trae/api/v2/pay/ide_user_ent_usage 只读同步 Trae 套餐及额外积分余量",
        default_enabled: true,
    },
];

const DOUBAO_ACTIONS: &[DailyActionSpec] = &[
    DailyActionSpec {
        id: "credits_sync",
        kind: DailyTaskKind::QuotaSync,
        label: "额度与积分同步",
        hint: "只读同步豆包订阅套餐与活动赠送额度窗口余量（绝不消耗额度）",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "daily_checkin",
        kind: DailyTaskKind::CheckIn,
        label: "每日签到/登录活跃",
        hint: "刷新每日登录活跃积分并只读核对活动打卡状态（严禁网页端强行代签以免触发 710010702 锁资格）",
        default_enabled: true,
    },
];

const CODEARTS_ACTIONS: &[DailyActionSpec] = &[
    DailyActionSpec {
        id: "daily_checkin",
        kind: DailyTaskKind::CheckIn,
        label: "每日登录领积分",
        hint: "检查 CodeArts IDE 每日登录活动（USER_LOGIN）并自动 claim + confirm 领奖",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "credits_sync",
        kind: DailyTaskKind::QuotaSync,
        label: "积分包余额同步",
        hint: "通过 /snap-manager/v1/statistics/plugin 同步 CodeArts 积分包余量",
        default_enabled: true,
    },
];

const QODER_ACTIONS: &[DailyActionSpec] = &[
    DailyActionSpec {
        id: "daily_checkin",
        kind: DailyTaskKind::CheckIn,
        label: "每日活动积分领取",
        hint: "扫描 /sash/api/v1/me/campaigns 可领取活动并自动领取每日积分",
        default_enabled: true,
    },
    DailyActionSpec {
        id: "quota_sync",
        kind: DailyTaskKind::QuotaSync,
        label: "每日额度同步",
        hint: "委托通道只读额度刷新，确保智能节点分配器始终掌握最新剩余额度",
        default_enabled: true,
    },
];

const ZCODE_ACTIONS: &[DailyActionSpec] = &[DailyActionSpec {
    id: "credits_sync",
    kind: DailyTaskKind::QuotaSync,
    label: "积分余额同步",
    hint: "通过 /api/v1/zcode-plan/billing/balance 同步 ZCode 套餐与体验额度余量",
    default_enabled: true,
}];

const KIMICODE_ACTIONS: &[DailyActionSpec] = &[DailyActionSpec {
    id: "credits_sync",
    kind: DailyTaskKind::QuotaSync,
    label: "Kimi 额度同步",
    hint: "通过 /coding/v1/usages 只读同步 Kimi Code 实时 5 小时与周额度余量",
    default_enabled: true,
}];

const QWEN_CODE_ACTIONS: &[DailyActionSpec] = &[DailyActionSpec {
    id: "credits_sync",
    kind: DailyTaskKind::QuotaSync,
    label: "Qwen Code 额度同步",
    hint: "只读同步通义 Qwen Code OAuth 账号可用状态与额度摘要",
    default_enabled: true,
}];

const IFLOW_ACTIONS: &[DailyActionSpec] = &[DailyActionSpec {
    id: "credits_sync",
    kind: DailyTaskKind::QuotaSync,
    label: "心流 iFlow 额度同步",
    hint: "只读同步心流 iFlow 账号 API Key 与额度状态摘要",
    default_enabled: true,
}];

const BAILIAN_CODING_ACTIONS: &[DailyActionSpec] = &[DailyActionSpec {
    id: "credits_sync",
    kind: DailyTaskKind::QuotaSync,
    label: "百炼 Coding 额度同步",
    hint: "只读探测阿里云百炼 Coding Plan API Key 可用性与模型目录状态",
    default_enabled: true,
}];

const OPENCODE_ZEN_ACTIONS: &[DailyActionSpec] = &[DailyActionSpec {
    id: "credits_sync",
    kind: DailyTaskKind::QuotaSync,
    label: "OpenCode Zen 额度同步",
    hint: "只读探测 OpenCode Zen 端点可用性与模型目录摘要",
    default_enabled: true,
}];

const SUBSCRIPTION_QUOTA_ACTIONS: &[DailyActionSpec] = &[DailyActionSpec {
    id: "quota_sync",
    kind: DailyTaskKind::QuotaSync,
    label: "每日额度同步",
    hint: "委托通道只读额度刷新，确保智能节点分配器始终掌握最新剩余额度",
    default_enabled: true,
}];

/// 查询某平台声明的每日任务动作列表。
pub fn daily_actions_for_platform(platform: &str) -> &'static [DailyActionSpec] {
    match platform.trim().to_ascii_lowercase().as_str() {
        "workbuddy" => WORKBUDDY_ACTIONS,
        "loomy" => LOOMY_ACTIONS,
        "raccoon" => RACCOON_ACTIONS,
        "quwork" => QUWORK_ACTIONS,
        "trae" => TRAE_ACTIONS,
        "doubao" => DOUBAO_ACTIONS,
        "codearts" => CODEARTS_ACTIONS,
        "kimicode" => KIMICODE_ACTIONS,
        "qwen-code" => QWEN_CODE_ACTIONS,
        "iflow" => IFLOW_ACTIONS,
        "bailian-coding" => BAILIAN_CODING_ACTIONS,
        "opencode-zen" => OPENCODE_ZEN_ACTIONS,
        "qoder" => QODER_ACTIONS,
        "zcode" => ZCODE_ACTIONS,
        "cursor" | "chatgpt" | "antigravity" | "claude" | "kiro" => SUBSCRIPTION_QUOTA_ACTIONS,
        _ => &[],
    }
}

// ── 独立每日任务熔断器（与保活令牌熔断完全隔离）────────────────────────────────

#[derive(Debug, Clone, Default)]
struct DailyCircuitState {
    date: String,
    consecutive_failures: u32,
    open: bool,
    last_error: Option<String>,
}

/// 每日任务专用熔断器：连续失败达到 5 次当日熔断，次日自动恢复，绝不污染保活熔断器。
#[derive(Default)]
pub struct DailyCircuitBreaker {
    inner: Mutex<HashMap<String, DailyCircuitState>>,
}

impl DailyCircuitBreaker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_open(&self, platform: &str, today: &str) -> bool {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(st) = map.get_mut(platform) else {
            return false;
        };
        if st.date != today {
            st.date = today.to_string();
            st.consecutive_failures = 0;
            st.open = false;
            st.last_error = None;
            return false;
        }
        st.open
    }

    pub fn consecutive_failures(&self, platform: &str, today: &str) -> u32 {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.get(platform)
            .filter(|st| st.date == today)
            .map(|st| st.consecutive_failures)
            .unwrap_or(0)
    }

    pub fn record_success(&self, platform: &str, today: &str) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let st = map.entry(platform.to_string()).or_default();
        st.date = today.to_string();
        st.consecutive_failures = 0;
        st.open = false;
        st.last_error = None;
    }

    pub fn record_failure(&self, platform: &str, today: &str, err: impl Into<String>) -> bool {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let st = map.entry(platform.to_string()).or_default();
        if st.date != today {
            st.date = today.to_string();
            st.consecutive_failures = 0;
            st.open = false;
        }
        st.consecutive_failures = st.consecutive_failures.saturating_add(1);
        st.last_error = Some(err.into());
        if st.consecutive_failures >= DAILY_FAILURE_THRESHOLD {
            st.open = true;
        }
        st.open
    }

    pub fn reset(&self, platform: Option<&str>) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = platform {
            map.remove(p);
        } else {
            map.clear();
        }
    }
}

// ── 持久化每日账本（SQLite settings，近 7 天自动裁剪）──────────────────────────

pub fn ledger_key(platform: &str, account_id: &str, action_id: &str) -> String {
    format!("{platform}:{account_id}:{action_id}")
}

pub fn load_daily_ledger(db: &Db) -> BTreeMap<String, DailyActionLedgerEntry> {
    settings::get_or(db, SETTING_DAILY_LEDGER, BTreeMap::new())
}

pub fn save_daily_ledger(db: &Db, ledger: &BTreeMap<String, DailyActionLedgerEntry>) -> Result<()> {
    settings::set(db, SETTING_DAILY_LEDGER, ledger)
}

pub fn list_ledger_entries(db: &Db, platform: Option<&str>) -> Vec<DailyActionLedgerEntry> {
    let filter = platform
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let mut items: Vec<DailyActionLedgerEntry> = load_daily_ledger(db)
        .into_values()
        .filter(|e| filter.as_deref().is_none_or(|p| e.platform == p))
        .collect();
    items.sort_by(|a, b| b.last_at.cmp(&a.last_at));
    items
}

fn parse_ymd(s: &str) -> Option<Date> {
    let mut parts = s.trim().split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: u8 = parts.next()?.parse().ok()?;
    let d: u8 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let month = Month::try_from(m).ok()?;
    Date::from_calendar_date(y, month, d).ok()
}

/// 裁剪超过 `keep_days`（默认 7 天）的历史账本记录。
pub fn prune_ledger(
    ledger: &mut BTreeMap<String, DailyActionLedgerEntry>,
    today: &str,
    keep_days: i64,
) {
    let Some(today_date) = parse_ymd(today) else {
        return;
    };
    let max_age = keep_days.max(1);
    ledger.retain(|_, entry| {
        let Some(d) = parse_ymd(&entry.last_date) else {
            return false;
        };
        let age = (today_date - d).whole_days();
        age >= -1 && age < max_age
    });
}

pub fn is_completed_today(entry: Option<&DailyActionLedgerEntry>, today: &str) -> bool {
    entry.is_some_and(|e| {
        e.last_date == today && matches!(e.status.as_str(), "done" | "already_done")
    })
}

/// 读取本机当前日历日期 `YYYY-MM-DD`（优先走 SQLite `localtime`）。
pub fn current_local_date(db: &Db) -> String {
    db.read(|conn| {
        conn.query_row("SELECT strftime('%Y-%m-%d', 'now', 'localtime')", [], |r| {
            r.get::<_, String>(0)
        })
    })
    .ok()
    .filter(|s| s.len() == 10)
    .unwrap_or_else(|| {
        let now = OffsetDateTime::now_utc();
        format!(
            "{:04}-{:02}-{:02}",
            now.year(),
            u8::from(now.month()),
            now.day()
        )
    })
}

/// 读取本机当前一天中的分钟数 `0..1440`（走 SQLite `localtime`）。
pub fn current_local_minute_of_day(db: &Db) -> u16 {
    db.read(|conn| {
        conn.query_row(
            "SELECT CAST(strftime('%H', 'now', 'localtime') AS INTEGER) * 60 + CAST(strftime('%M', 'now', 'localtime') AS INTEGER)",
            [],
            |r| r.get::<_, i64>(0),
        )
    })
    .ok()
    .map(|m| m.rem_euclid(1440) as u16)
    .unwrap_or_else(|| {
        let now = OffsetDateTime::now_utc();
        (now.hour() as u16) * 60 + (now.minute() as u16)
    })
}

// ── 自然错峰调度（防批量并发脉冲）────────────────────────────────────────────

fn window_bounds(start_hour: u8, end_hour: u8) -> (u16, u16) {
    let start_min = (start_hour % 24) as u16 * 60;
    let end_min = if end_hour >= 24 {
        1440
    } else {
        (end_hour % 24) as u16 * 60
    };
    let span = if start_min == end_min {
        1440
    } else if start_min < end_min {
        end_min - start_min
    } else {
        (1440 - start_min) + end_min
    };
    (start_min, span.max(1))
}

/// 判断给定本地分钟数是否处于允许自动签到的每日时间窗 `[start_hour, end_hour)` 内。
pub fn is_within_daily_window(minute_of_day: u16, start_hour: u8, end_hour: u8) -> bool {
    let m = minute_of_day % 1440;
    let (start_min, span) = window_bounds(start_hour, end_hour);
    if span >= 1440 {
        return true;
    }
    let elapsed = (m + 1440 - start_min) % 1440;
    elapsed < span
}

/// 按 `sha256(date:platform:account_id)` 为单个账号计算当天确定性错峰分钟偏移（落在时间窗内）。
pub fn deterministic_target_minute(
    date: &str,
    platform: &str,
    account_id: &str,
    start_hour: u8,
    end_hour: u8,
) -> u16 {
    let (start_min, span) = window_bounds(start_hour, end_hour);
    let digest = Sha256::digest(format!("{date}:{platform}:{account_id}").as_bytes());
    let num = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) as u64;
    let offset = (num % (span as u64)) as u16;
    (start_min + offset) % 1440
}

/// 判断该账号在自动巡检中此刻是否已到达其当天错峰槽位。
pub fn is_account_due_today(
    date: &str,
    platform: &str,
    account_id: &str,
    current_minute_of_day: u16,
    start_hour: u8,
    end_hour: u8,
) -> bool {
    if !is_within_daily_window(current_minute_of_day, start_hour, end_hour) {
        return false;
    }
    let (start_min, span) = window_bounds(start_hour, end_hour);
    let m = current_minute_of_day % 1440;
    let target = deterministic_target_minute(date, platform, account_id, start_hour, end_hour);
    let elapsed_now = (m + 1440 - start_min) % 1440;
    let target_offset = (target + 1440 - start_min) % 1440;
    elapsed_now < span && elapsed_now >= target_offset
}

async fn stagger_jittered() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let ms = 250 + (nanos % 651);
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

// ── 渠道汇总视图构建 ──────────────────────────────────────────────────────────

pub fn build_channel_daily_views(
    platform: &str,
    daily_enabled: bool,
    disabled_actions: &[String],
    enabled_accounts: usize,
    live_enabled_ids: Option<&HashSet<String>>,
    ledger: &BTreeMap<String, DailyActionLedgerEntry>,
    today: &str,
) -> (Vec<DailyActionView>, usize, usize) {
    let specs = daily_actions_for_platform(platform);
    if specs.is_empty() {
        return (Vec::new(), 0, 0);
    }
    let disabled: HashSet<&str> = disabled_actions.iter().map(String::as_str).collect();
    let mut views = Vec::with_capacity(specs.len());
    let mut chan_done = 0usize;
    let mut chan_total = 0usize;

    for spec in specs {
        let action_enabled = spec.default_enabled && !disabled.contains(spec.id);
        let mut done_count = 0usize;
        let mut latest: Option<&DailyActionLedgerEntry> = None;

        for entry in ledger.values() {
            if entry.platform != platform || entry.action_id != spec.id {
                continue;
            }
            if live_enabled_ids.is_some_and(|ids| !ids.contains(&entry.account_id)) {
                continue;
            }
            if is_completed_today(Some(entry), today) {
                done_count += 1;
            }
            if latest.is_none_or(|prev| entry.last_at > prev.last_at) {
                latest = Some(entry);
            }
        }

        let today_total = if daily_enabled && action_enabled {
            enabled_accounts
        } else {
            0
        };
        let capped_done = if today_total > 0 {
            done_count.min(today_total)
        } else {
            done_count.min(enabled_accounts)
        };
        if daily_enabled && action_enabled {
            chan_done += capped_done;
            chan_total += today_total;
        }

        let last_summary = latest.map(|e| {
            let mut parts = vec![e.summary.clone()];
            if let Some(ref delta) = e.reward_delta {
                if !delta.trim().is_empty() && !e.summary.contains(delta) {
                    parts.push(delta.clone());
                }
            }
            if let Some(ref bal) = e.balance_text {
                if !bal.trim().is_empty() && !e.summary.contains(bal) {
                    parts.push(bal.clone());
                }
            }
            parts.join(" · ")
        });

        views.push(DailyActionView {
            id: spec.id.to_string(),
            kind: spec.kind,
            label: spec.label.to_string(),
            hint: spec.hint.to_string(),
            enabled: action_enabled,
            today_done: capped_done,
            today_total,
            last_summary,
        });
    }

    (views, chan_done, chan_total)
}

// ── 统一渠道巡检入口 ──────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct DailySweepContext<'a> {
    pub platform: &'a str,
    pub disabled_actions: &'a [String],
    pub only_action: Option<&'a str>,
    pub only_account_id: Option<&'a str>,
    pub manual_force: bool,
    pub strict_isolation: bool,
    pub start_hour: u8,
    pub end_hour: u8,
    pub ide_cursor_email: Option<&'a str>,
}

fn is_quota_action_name(action: &str) -> bool {
    matches!(
        action.trim().to_ascii_lowercase().as_str(),
        "credits_sync" | "quota_sync"
    )
}

fn action_matches_filter(spec: &DailyActionSpec, want: &str) -> bool {
    let w = want.trim().to_ascii_lowercase();
    if spec.id.eq_ignore_ascii_case(&w) {
        return true;
    }
    if matches!(w.as_str(), "credits_sync" | "quota_sync") && spec.kind == DailyTaskKind::QuotaSync
    {
        return true;
    }
    if matches!(
        w.as_str(),
        "daily_checkin" | "checkin_status" | "checkin_credits" | "login_points" | "first_login"
    ) && (spec.kind == DailyTaskKind::CheckIn
        || (w == "daily_checkin" && spec.id == "monthly_gifts"))
    {
        return true;
    }
    false
}

/// 扫描单个渠道下所有已启用账号（或指定单个账号）的每日任务并持久化账本。
pub async fn sweep_channel_daily_tasks(
    svc: &GatewayService,
    all_providers: &[KeyProvider],
    ctx: DailySweepContext<'_>,
) -> DailyTaskSweepReport {
    let mut report = DailyTaskSweepReport::default();
    let specs = daily_actions_for_platform(ctx.platform);
    if specs.is_empty() {
        return report;
    }

    let today = current_local_date(&svc.db);
    let now_min = current_local_minute_of_day(&svc.db);
    let only_account = ctx.only_account_id.map(str::trim).filter(|s| !s.is_empty());
    let explicit_quota_sync = ctx.only_action.is_some_and(is_quota_action_name);
    let bypass_schedule = ctx.manual_force || only_account.is_some() || explicit_quota_sync;

    if bypass_schedule {
        svc.keepalive.daily_breaker.reset(Some(ctx.platform));
    } else {
        if !is_within_daily_window(now_min, ctx.start_hour, ctx.end_hour) {
            return report;
        }
        if svc.keepalive.daily_breaker.is_open(ctx.platform, &today) {
            return report;
        }
    }

    let disabled: HashSet<&str> = ctx.disabled_actions.iter().map(String::as_str).collect();
    let active_actions: Vec<&DailyActionSpec> = specs
        .iter()
        .filter(|s| {
            if let Some(want) = ctx.only_action {
                return action_matches_filter(s, want);
            }
            if ctx.manual_force || only_account.is_some() {
                !disabled.contains(s.id)
            } else {
                s.default_enabled && !disabled.contains(s.id)
            }
        })
        .collect();
    if active_actions.is_empty() {
        return report;
    }

    let ledger_snapshot = load_daily_ledger(&svc.db);
    let mut pending_updates: BTreeMap<String, DailyActionLedgerEntry> = BTreeMap::new();

    match ctx.platform {
        "workbuddy" | "loomy" | "raccoon" | "quwork" | "trae" | "doubao" | "codearts"
        | "kimicode" | "qwen-code" | "iflow" | "bailian-coding" | "opencode-zen" => {
            let accounts: Vec<&KeyProvider> = all_providers
                .iter()
                .filter(|p| p.api_format.builtin_pool_id() == Some(ctx.platform))
                .filter(|p| match only_account {
                    Some(target_id) => p.id == target_id,
                    None => p.enabled,
                })
                .collect();

            for p in accounts {
                if !bypass_schedule && svc.keepalive.daily_breaker.is_open(ctx.platform, &today) {
                    break;
                }
                if !bypass_schedule
                    && !is_account_due_today(
                        &today,
                        ctx.platform,
                        &p.id,
                        now_min,
                        ctx.start_hour,
                        ctx.end_hour,
                    )
                {
                    continue;
                }

                let scope = format!("{}:{}", ctx.platform, p.id);
                let prov_scope = format!("provider:{}", p.id);
                let proxy_blocked = ctx.strict_isolation
                    && !outbound::has_bound_proxy_for_scope(&scope)
                    && !outbound::has_bound_proxy_for_scope(&prov_scope);

                for spec in &active_actions {
                    if !bypass_schedule && svc.keepalive.daily_breaker.is_open(ctx.platform, &today)
                    {
                        break;
                    }
                    let key = ledger_key(ctx.platform, &p.id, spec.id);
                    // 显式查额度（单号或批量 credits_sync / quota_sync）永远实时查询，绝不命中「今日已完成」缓存！
                    let bypass_done_cache = ctx.manual_force
                        || explicit_quota_sync
                        || (only_account.is_some() && spec.kind == DailyTaskKind::QuotaSync);
                    let existing_entry = pending_updates
                        .get(&key)
                        .or_else(|| ledger_snapshot.get(&key));
                    if !bypass_done_cache && is_completed_today(existing_entry, &today) {
                        report.already_done += 1;
                        continue;
                    }
                    report.checked += 1;

                    if proxy_blocked {
                        record_daily_outcome(
                            &svc.keepalive.daily_breaker,
                            &ledger_snapshot,
                            &mut pending_updates,
                            &mut report,
                            ctx.platform,
                            &today,
                            &p.id,
                            &p.name,
                            spec,
                            ActionExecutionOutcome::skipped(STRICT_PROXY_SKIP_MSG),
                        );
                        continue;
                    }

                    let outcome = execute_pool_daily_action(
                        &svc.db,
                        svc.secrets.as_ref(),
                        p,
                        ctx.platform,
                        spec.id,
                    )
                    .await;
                    let did_net = outcome.status != "skipped";
                    record_daily_outcome(
                        &svc.keepalive.daily_breaker,
                        &ledger_snapshot,
                        &mut pending_updates,
                        &mut report,
                        ctx.platform,
                        &today,
                        &p.id,
                        &p.name,
                        spec,
                        outcome,
                    );
                    if did_net && only_account.is_none() {
                        stagger_jittered().await;
                    }
                }
            }
        }
        "cursor" | "chatgpt" | "antigravity" | "claude" | "kiro" | "qoder" | "zcode" => {
            let sub_accounts =
                collect_subscription_targets(svc, ctx.platform, ctx.ide_cursor_email, only_account);
            for target in sub_accounts {
                if !bypass_schedule && svc.keepalive.daily_breaker.is_open(ctx.platform, &today) {
                    break;
                }
                if !bypass_schedule
                    && !is_account_due_today(
                        &today,
                        ctx.platform,
                        &target.id,
                        now_min,
                        ctx.start_hour,
                        ctx.end_hour,
                    )
                {
                    continue;
                }
                let proxy_blocked = ctx.strict_isolation
                    && !target
                        .proxy_scopes
                        .iter()
                        .any(|sc| outbound::has_bound_proxy_for_scope(sc));

                for spec in &active_actions {
                    let key = ledger_key(ctx.platform, &target.id, spec.id);
                    let bypass_done_cache = ctx.manual_force
                        || explicit_quota_sync
                        || (only_account.is_some() && spec.kind == DailyTaskKind::QuotaSync);
                    let existing_entry = pending_updates
                        .get(&key)
                        .or_else(|| ledger_snapshot.get(&key));
                    if !bypass_done_cache && is_completed_today(existing_entry, &today) {
                        report.already_done += 1;
                        continue;
                    }
                    report.checked += 1;

                    if proxy_blocked {
                        record_daily_outcome(
                            &svc.keepalive.daily_breaker,
                            &ledger_snapshot,
                            &mut pending_updates,
                            &mut report,
                            ctx.platform,
                            &today,
                            &target.id,
                            &target.label,
                            spec,
                            ActionExecutionOutcome::skipped(STRICT_PROXY_SKIP_MSG),
                        );
                        continue;
                    }

                    let outcome = if ctx.platform == "qoder" && spec.id == "daily_checkin" {
                        execute_qoder_daily_checkin(svc, &target.id).await
                    } else {
                        execute_subscription_quota_sync(svc, ctx.platform, &target.id).await
                    };
                    record_daily_outcome(
                        &svc.keepalive.daily_breaker,
                        &ledger_snapshot,
                        &mut pending_updates,
                        &mut report,
                        ctx.platform,
                        &today,
                        &target.id,
                        &target.label,
                        spec,
                        outcome,
                    );
                    if only_account.is_none() {
                        stagger_jittered().await;
                    }
                }
            }
        }
        _ => {}
    }

    if !pending_updates.is_empty() {
        let _guard = svc
            .keepalive
            .daily_ledger_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut latest = load_daily_ledger(&svc.db);
        for (k, v) in pending_updates {
            latest.insert(k, v);
        }
        prune_ledger(&mut latest, &today, DAILY_LEDGER_RETENTION_DAYS);
        let _ = save_daily_ledger(&svc.db, &latest);
    }

    report
}

#[allow(clippy::too_many_arguments)]
fn record_daily_outcome(
    breaker: &DailyCircuitBreaker,
    ledger_snapshot: &BTreeMap<String, DailyActionLedgerEntry>,
    pending_updates: &mut BTreeMap<String, DailyActionLedgerEntry>,
    report: &mut DailyTaskSweepReport,
    platform: &str,
    today: &str,
    account_id: &str,
    account_label: &str,
    spec: &DailyActionSpec,
    outcome: ActionExecutionOutcome,
) {
    match outcome.status {
        "done" => {
            report.done += 1;
            breaker.record_success(platform, today);
        }
        "already_done" => {
            report.already_done += 1;
            breaker.record_success(platform, today);
        }
        "skipped" => {
            report.skipped += 1;
        }
        "auth_expired" => {
            // 凭证过期计入失败但不触发全渠道熔断，绝不误伤同渠道其他健康账号
            report.failed += 1;
        }
        _ => {
            report.failed += 1;
            breaker.record_failure(platform, today, &outcome.summary);
        }
    }

    let key = ledger_key(platform, account_id, spec.id);
    let preserved_balance = outcome.balance_text.or_else(|| {
        if matches!(outcome.status, "error" | "skipped") {
            pending_updates
                .get(&key)
                .or_else(|| ledger_snapshot.get(&key))
                .and_then(|prev| prev.balance_text.clone())
        } else {
            None
        }
    });
    let entry = DailyActionLedgerEntry {
        platform: platform.to_string(),
        account_id: account_id.to_string(),
        account_label: account_label.to_string(),
        action_id: spec.id.to_string(),
        action_label: spec.label.to_string(),
        last_date: today.to_string(),
        last_at: now_iso(),
        status: outcome.status.to_string(),
        summary: outcome.summary,
        reward_delta: outcome.reward_delta,
        balance_text: preserved_balance,
    };
    pending_updates.insert(key, entry.clone());
    report.entries.push(entry);
}

struct SubDailyTarget {
    id: String,
    label: String,
    proxy_scopes: Vec<String>,
}

fn collect_subscription_targets(
    svc: &GatewayService,
    platform: &str,
    ide_cursor_email: Option<&str>,
    only_account: Option<&str>,
) -> Vec<SubDailyTarget> {
    let mut targets = match platform {
        "cursor" => svc
            .accounts
            .repo
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.archived_at.is_none() && (a.has_refresh || a.has_api_key))
            .filter(|a| !ide_cursor_email.is_some_and(|em| em.eq_ignore_ascii_case(a.email.trim())))
            .map(|a| {
                let id = a.id.to_string();
                SubDailyTarget {
                    proxy_scopes: vec![format!("cursor:{id}")],
                    id,
                    label: a.email,
                }
            })
            .collect(),
        "chatgpt" => svc
            .chatgpt
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| {
                (only_account.is_some() || a.enabled)
                    && a.status == aetherhub_chatgpt::ChatGptStatus::Active
            })
            .map(|a| {
                let id = a.id.to_string();
                let label = a.email.clone().unwrap_or_else(|| a.account_ref.clone());
                SubDailyTarget {
                    proxy_scopes: vec![format!("chatgpt:{id}"), format!("codex:{label}")],
                    id,
                    label,
                }
            })
            .collect(),
        "antigravity" => svc
            .antigravity
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| {
                (only_account.is_some() || a.enabled)
                    && a.status == aetherhub_antigravity::AntigravityStatus::Active
            })
            .map(|a| {
                let id = a.id.to_string();
                let label = a.email.clone().unwrap_or_else(|| a.label.clone());
                SubDailyTarget {
                    proxy_scopes: vec![format!("antigravity:{id}")],
                    id,
                    label,
                }
            })
            .collect(),
        "claude" => svc
            .claude
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| {
                (only_account.is_some() || a.enabled)
                    && a.status == aetherhub_claude::ClaudeStatus::Active
            })
            .map(|a| {
                let id = a.id.to_string();
                let label = a.email.clone().unwrap_or_else(|| a.label.clone());
                SubDailyTarget {
                    proxy_scopes: vec![format!("claude:{id}")],
                    id,
                    label,
                }
            })
            .collect(),
        "kiro" => svc
            .kiro
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| {
                (only_account.is_some() || a.enabled)
                    && a.status == aetherhub_kiro::KiroStatus::Active
            })
            .map(|a| {
                let id = a.id.to_string();
                let label = a.email.clone().unwrap_or_else(|| a.label());
                SubDailyTarget {
                    proxy_scopes: vec![format!("kiro:{id}")],
                    id,
                    label,
                }
            })
            .collect(),
        "qoder" => svc
            .qoder
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| (only_account.is_some() || a.enabled) && a.has_credential())
            .map(|a| {
                let id = a.id.to_string();
                let label = a.email.clone().unwrap_or_else(|| a.label.clone());
                SubDailyTarget {
                    proxy_scopes: vec![format!("qoder:{id}")],
                    id,
                    label,
                }
            })
            .collect(),
        "zcode" => svc
            .zcode
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|a| (only_account.is_some() || a.enabled) && (a.has_jwt || a.has_api_key))
            .map(|a| {
                let id = a.id.to_string();
                let label = a.label();
                SubDailyTarget {
                    proxy_scopes: vec![format!("zcode:{id}"), format!("zcode:{label}")],
                    id,
                    label,
                }
            })
            .collect(),
        _ => Vec::new(),
    };
    if let Some(aid) = only_account {
        targets.retain(|t| t.id == aid);
    }
    targets
}

// ── 订阅渠道只读额度同步 ──────────────────────────────────────────────────────

async fn execute_subscription_quota_sync(
    svc: &GatewayService,
    platform: &str,
    account_id: &str,
) -> ActionExecutionOutcome {
    match platform {
        "cursor" => {
            let aid = aetherhub_core::AccountId::from_raw(account_id.to_string());
            match svc.accounts.refresh_usage(&aid, None).await {
                Ok(u) => {
                    let bal = u
                        .total_percent_used
                        .map(|p| format!("已用 {p:.0}%"))
                        .or_else(|| u.plan.clone());
                    ActionExecutionOutcome::done("Cursor 额度已同步", None, bal)
                }
                Err(e) => classify_sub_error("Cursor", &e),
            }
        }
        "chatgpt" => {
            let aid = aetherhub_core::ChatGptAccountId::from_raw(account_id.to_string());
            match svc.chatgpt.refresh_usage(&aid).await {
                Ok(u) => {
                    let bal = u
                        .primary
                        .as_ref()
                        .and_then(|w| w.used_percent)
                        .map(|p| format!("5h 已用 {p:.0}%"))
                        .or_else(|| {
                            u.secondary
                                .as_ref()
                                .and_then(|w| w.used_percent)
                                .map(|p| format!("7d 已用 {p:.0}%"))
                        })
                        .or(u.plan_type);
                    ActionExecutionOutcome::done("ChatGPT 额度已同步", None, bal)
                }
                Err(e) => classify_sub_error("ChatGPT", &e),
            }
        }
        "antigravity" => match svc.antigravity.refresh_quota(account_id).await {
            Ok(acc) => {
                let bal = acc
                    .usage
                    .as_ref()
                    .and_then(|u| {
                        u.percent_remaining
                            .map(|p| format!("剩余 {p:.0}%"))
                            .or_else(|| u.percent_used.map(|p| format!("已用 {p:.0}%")))
                            .or_else(|| u.tier.clone())
                    })
                    .or(acc.tier);
                ActionExecutionOutcome::done("Antigravity 配额已同步", None, bal)
            }
            Err(e) => classify_sub_error("Antigravity", &e),
        },
        "claude" => {
            let aid = aetherhub_core::ClaudeAccountId::from_raw(account_id.to_string());
            match svc.claude.refresh_quota(&aid).await {
                Ok(acc) => {
                    let bal = acc
                        .usage
                        .as_ref()
                        .and_then(|u| u.credit_usage_percent.map(|p| format!("已用 {p:.0}%")))
                        .or(acc.plan_type);
                    ActionExecutionOutcome::done("Claude 额度已同步", None, bal)
                }
                Err(e) => classify_sub_error("Claude", &e),
            }
        }
        "kiro" => {
            let aid = aetherhub_core::KiroAccountId::from_raw(account_id.to_string());
            match svc.kiro.refresh_usage(&aid).await {
                Ok(acc) => {
                    let bal = acc
                        .usage
                        .as_ref()
                        .map(|u| format!("已用 {:.0}/{:.0} ({:.0}%)", u.used, u.limit, u.percent));
                    ActionExecutionOutcome::done("Kiro 额度已同步", None, bal)
                }
                Err(e) => classify_sub_error("Kiro", &e),
            }
        }
        "qoder" => {
            let aid = aetherhub_core::QoderAccountId::from_raw(account_id.to_string());
            match svc.qoder.refresh_usage(&aid).await {
                Ok(acc) => {
                    let bal = acc.usage.as_ref().map(|u| {
                        if u.unlimited {
                            format!("{}（不限量）", u.plan)
                        } else if let Some(p) = u.percent {
                            format!("{} · 已用 {p:.0}%", u.plan)
                        } else {
                            u.plan.clone()
                        }
                    });
                    ActionExecutionOutcome::done("Qoder 额度已同步", None, bal)
                }
                Err(e) => classify_sub_error("Qoder", &e),
            }
        }
        "zcode" => match svc.zcode.refresh_quota(account_id).await {
            Ok(summary) => ActionExecutionOutcome::done(
                format!("ZCode 额度已同步（{}）", summary.summary_text),
                None,
                Some(summary.summary_text),
            ),
            Err(e) => classify_sub_error("ZCode", &e),
        },
        _ => ActionExecutionOutcome::skipped("不支持的额度同步平台"),
    }
}

/// 解析 Qoder `GET /sash/api/v1/me/campaigns` 中的活动行。
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedQoderCampaign {
    pub campaign_id: String,
    pub action_type: String,
    pub claim_status: String,
    pub amount: f64,
    pub end_at: i64,
}

pub fn parse_qoder_campaigns(v: &Value) -> Vec<ParsedQoderCampaign> {
    let rows = v
        .get("campaigns")
        .and_then(Value::as_array)
        .or_else(|| v.pointer("/data/campaigns").and_then(Value::as_array))
        .or_else(|| v.get("data").and_then(Value::as_array))
        .or_else(|| v.as_array());
    let Some(items) = rows else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(campaign_id) = pick_id_any(item, &["campaignId", "campaign_id", "id"]) else {
            continue;
        };
        let action_type = pick_str_any(item, &["actionType", "action_type"]).unwrap_or_default();
        let claim_status = pick_str_any(item, &["claimStatus", "claim_status", "status"])
            .unwrap_or_default()
            .to_ascii_uppercase();
        let claimable_bool = pick_bool_any(item, &["claimable", "canClaim", "can_claim"]);
        let claimed_bool = pick_bool_any(item, &["claimed", "isClaimed", "is_claimed"]);
        let normalized_status = if !claim_status.is_empty() {
            claim_status
        } else if claimed_bool == Some(true) {
            "CLAIMED".to_string()
        } else if claimable_bool == Some(true) {
            "CLAIMABLE".to_string()
        } else {
            String::new()
        };
        let amount = item
            .pointer("/benefit/amount")
            .and_then(value_as_f64)
            .or_else(|| pick_f64_any(item, &["amount", "benefitAmount", "points", "credits"]))
            .unwrap_or(0.0);
        let end_at = pick_i64_any(item, &["endAt", "end_at"]).unwrap_or(0);
        out.push(ParsedQoderCampaign {
            campaign_id,
            action_type,
            claim_status: normalized_status,
            amount,
            end_at,
        });
    }
    out
}

pub async fn execute_qoder_campaigns_at(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> ActionExecutionOutcome {
    let base = base_url.trim().trim_end_matches('/');
    let list_url = format!("{base}/sash/api/v1/me/campaigns");
    let build_headers = |req: reqwest::RequestBuilder| {
        req.timeout(DAILY_HTTP_TIMEOUT)
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {token}"))
            .header("Cosy-ClientType", "10")
            .header("User-Agent", "Qoder")
    };

    let resp = match build_headers(client.get(&list_url)).send().await {
        Ok(r) => r,
        Err(e) => return ActionExecutionOutcome::error(format!("Qoder 活动查询网络异常：{e}")),
    };
    let code = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if code == 401 || code == 403 {
        return ActionExecutionOutcome::auth_expired(format!("Qoder 登录态失效（HTTP {code}）"));
    }
    if !(200..300).contains(&code) {
        return ActionExecutionOutcome::error(format!("Qoder 活动列表返回 HTTP {code}"));
    }
    let val: Value = match serde_json::from_str::<Value>(&text) {
        Ok(v) if v.is_object() || v.is_array() => v,
        _ => {
            return ActionExecutionOutcome::error(
                "Qoder 活动列表返回非 JSON 响应（可能被网关/WAF 拦截）",
            );
        }
    };
    if val.is_object() {
        if let Some(err) = check_biz_envelope_error(&val, "Qoder 活动列表") {
            return err;
        }
    }
    let rows = parse_qoder_campaigns(&val);

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let is_benefit = |c: &ParsedQoderCampaign| {
        c.action_type.is_empty() || c.action_type.eq_ignore_ascii_case("CLAIM_BENEFIT")
    };

    if let Some(done) = rows.iter().find(|c| {
        is_benefit(c) && c.claim_status == "CLAIMED" && (c.end_at == 0 || c.end_at > now_secs)
    }) {
        let summary = if done.amount > 0.0 {
            format!(
                "Qoder 今日活动积分已领取（+{} 积分）",
                format_compact_num(done.amount)
            )
        } else {
            "Qoder 今日活动积分已领取".to_string()
        };
        return ActionExecutionOutcome::already_done(summary, None);
    }

    let targets: Vec<&ParsedQoderCampaign> = rows
        .iter()
        .filter(|c| is_benefit(c) && c.claim_status == "CLAIMABLE")
        .collect();
    if targets.is_empty() {
        return ActionExecutionOutcome::already_done("Qoder 今日暂无可领取的活动积分", None);
    }

    let mut total_claimed = 0.0f64;
    let mut claimed_count = 0usize;
    let mut already_count = 0usize;
    let mut first_err: Option<String> = None;

    for target in targets {
        let claim_url = format!(
            "{base}/sash/api/v1/me/campaigns/{}/claim",
            target.campaign_id
        );
        let c_resp = match build_headers(client.post(&claim_url))
            .header("Content-Type", "application/json")
            .body("")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(format!("领取请求网络异常：{e}"));
                }
                continue;
            }
        };
        let c_code = c_resp.status().as_u16();
        let c_text = c_resp.text().await.unwrap_or_default();
        if c_code == 401 || c_code == 403 {
            return ActionExecutionOutcome::auth_expired(format!(
                "Qoder 领取鉴权失效（HTTP {c_code}）"
            ));
        }
        if !(200..300).contains(&c_code) {
            if first_err.is_none() {
                first_err = Some(format!("领取接口返回 HTTP {c_code}"));
            }
            continue;
        }
        let c_val: Value = match serde_json::from_str::<Value>(&c_text) {
            Ok(v) if v.is_object() => v,
            _ => {
                if first_err.is_none() {
                    first_err =
                        Some("Qoder 领取接口返回非 JSON 响应（可能被网关/WAF 拦截）".to_string());
                }
                continue;
            }
        };
        if let Some(err) = check_biz_envelope_error(&c_val, "Qoder 领取接口") {
            if err.status == "auth_expired" {
                return err;
            }
            if first_err.is_none() {
                first_err = Some(err.summary);
            }
            continue;
        }
        if c_val.get("replayed").and_then(Value::as_bool) == Some(true) {
            already_count += 1;
            continue;
        }
        let status = pick_str_any(&c_val, &["status"])
            .unwrap_or_default()
            .to_ascii_uppercase();
        if status.is_empty() || status == "CLAIMED" {
            claimed_count += 1;
            let amt = c_val
                .pointer("/benefit/amount")
                .and_then(value_as_f64)
                .or_else(|| pick_f64_any(&c_val, &["amount", "points", "credits"]))
                .unwrap_or(target.amount);
            total_claimed += amt.max(0.0);
        } else if first_err.is_none() {
            first_err = Some(format!("领取未完成（status={status}）"));
        }
    }

    if claimed_count > 0 {
        let reward = if total_claimed > 0.0 {
            Some(format!("+{} 积分", format_compact_num(total_claimed)))
        } else {
            Some(format!("{claimed_count} 项活动"))
        };
        let summary = match &reward {
            Some(r) => format!("Qoder 每日活动积分领取成功（{r}）"),
            None => "Qoder 每日活动积分领取成功".to_string(),
        };
        ActionExecutionOutcome::done(summary, reward, None)
    } else if already_count > 0 {
        ActionExecutionOutcome::already_done("Qoder 今日活动积分已领取", None)
    } else {
        ActionExecutionOutcome::error(
            first_err.unwrap_or_else(|| "Qoder 活动积分领取失败".to_string()),
        )
    }
}

async fn execute_qoder_daily_checkin(
    svc: &GatewayService,
    account_id: &str,
) -> ActionExecutionOutcome {
    let aid = aetherhub_core::QoderAccountId::from_raw(account_id.to_string());
    let account = match svc.qoder.get(&aid) {
        Ok(a) => a,
        Err(e) => return classify_sub_error("Qoder", &e),
    };
    let token = match svc.qoder.credential(&aid).await {
        Ok(s) if !s.expose().trim().is_empty() => s.expose().trim().to_string(),
        Ok(_) => match svc.qoder.repo.secret(&aid, QoderSecret::Pat) {
            Ok(Some(p)) if !p.expose().trim().is_empty() => p.expose().trim().to_string(),
            _ => return ActionExecutionOutcome::auth_expired("Qoder 账号凭证为空"),
        },
        Err(e) => match svc.qoder.repo.secret(&aid, QoderSecret::Pat) {
            Ok(Some(p)) if !p.expose().trim().is_empty() => p.expose().trim().to_string(),
            _ => return classify_sub_error("Qoder", &e),
        },
    };
    let base = std::env::var("QODER_OPENAPI_BASE_OVERRIDE")
        .ok()
        .filter(|s| is_local_mock_url(s))
        .unwrap_or_else(|| aetherhub_qoder::protocol::openapi_base(account.backend).to_string());
    let scope = format!("qoder:{account_id}");
    let client = outbound::http_client_for_account(&scope);
    execute_qoder_campaigns_at(&client, &base, &token).await
}

fn classify_sub_error(label: &str, err: &aetherhub_core::AppError) -> ActionExecutionOutcome {
    if err.code == aetherhub_core::ErrorCode::Unauthorized
        || err.message.contains("401")
        || err.message.contains("invalid_grant")
    {
        ActionExecutionOutcome::auth_expired(format!("{label} 登录态失效：{}", err.message))
    } else {
        ActionExecutionOutcome::error(format!("{label} 额度同步失败：{}", err.message))
    }
}

// ── URL 来源派生（本地 Mock 127.0.0.1/localhost 优先）────────────────────────

fn is_local_mock_url(url: &str) -> bool {
    let low = url.trim().to_ascii_lowercase();
    low.starts_with("http://127.0.0.1")
        || low.starts_with("http://localhost")
        || low.starts_with("http://[::1]")
}

fn origin_from_base_url(base_url: &str, fallback: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return fallback.trim_end_matches('/').to_string();
    }
    if let Ok(parsed) = reqwest::Url::parse(trimmed) {
        if let Some(host) = parsed.host_str() {
            return match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            };
        }
    }
    trimmed.to_string()
}

fn mock_or_default_origin(base_url: &str, default_origin: &str) -> String {
    if is_local_mock_url(base_url) {
        origin_from_base_url(base_url, default_origin)
    } else {
        default_origin.trim_end_matches('/').to_string()
    }
}

// ── 内置号池每日任务分发 ──────────────────────────────────────────────────────

async fn execute_pool_daily_action(
    db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    platform: &str,
    action_id: &str,
) -> ActionExecutionOutcome {
    let raw_key = match secrets.get(&aetherhub_store::keys::key_provider_secret(&provider.id)) {
        Ok(Some(s)) => s.expose().to_string(),
        _ => return ActionExecutionOutcome::auth_expired("账号凭证为空或未配置"),
    };
    if raw_key.trim().is_empty() {
        return ActionExecutionOutcome::auth_expired("账号凭证为空");
    }

    match (platform, action_id) {
        ("workbuddy", _) => execute_workbuddy_action(provider, &raw_key, action_id).await,
        ("loomy", _) => execute_loomy_action(provider, &raw_key, action_id).await,
        ("raccoon", _) => {
            execute_raccoon_action(provider, &raw_key, action_id, Some(secrets)).await
        }
        ("quwork", _) => execute_quwork_action(provider, &raw_key, action_id).await,
        ("trae", _) => execute_trae_action(provider, &raw_key, action_id, Some(secrets)).await,
        ("doubao", _) => execute_doubao_action(provider, &raw_key, action_id, Some(secrets)).await,
        ("codearts", _) => {
            execute_codearts_action(provider, &raw_key, action_id, Some(secrets)).await
        }
        ("kimicode", _) => {
            execute_kimicode_action(db, secrets, provider, &raw_key, action_id).await
        }
        ("qwen-code", _) => {
            execute_qwen_code_action(db, secrets, provider, &raw_key, action_id).await
        }
        ("iflow", _) => execute_iflow_action(db, secrets, provider, &raw_key, action_id).await,
        ("bailian-coding", _) => {
            execute_bailian_coding_action(db, secrets, provider, &raw_key, action_id).await
        }
        ("opencode-zen", _) => {
            execute_opencode_zen_action(db, secrets, provider, &raw_key, action_id).await
        }
        _ => ActionExecutionOutcome::skipped("未注册的每日任务动作"),
    }
}

async fn execute_kimicode_action(
    db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
) -> ActionExecutionOutcome {
    match action_id {
        "credits_sync" | "quota_sync" => {
            match kimicode::fetch_usage_summary(db, secrets, provider, raw_key).await {
                Ok(summary) => ActionExecutionOutcome::done(
                    format!("Kimi 额度已同步（{summary}）"),
                    None,
                    Some(summary),
                ),
                Err(err) => {
                    if err.code == aetherhub_core::ErrorCode::Unauthorized {
                        ActionExecutionOutcome::auth_expired(err.message)
                    } else {
                        ActionExecutionOutcome::error(err.message)
                    }
                }
            }
        }
        _ => ActionExecutionOutcome::skipped("未知 Kimi Code 每日动作"),
    }
}

async fn execute_qwen_code_action(
    db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
) -> ActionExecutionOutcome {
    match action_id {
        "credits_sync" | "quota_sync" => {
            match qwen_code::fetch_usage_summary(db, secrets, provider, raw_key).await {
                Ok(summary) => ActionExecutionOutcome::done(
                    format!("Qwen Code 额度已同步（{summary}）"),
                    None,
                    Some(summary),
                ),
                Err(err) => {
                    if err.code == aetherhub_core::ErrorCode::Unauthorized {
                        ActionExecutionOutcome::auth_expired(err.message)
                    } else {
                        ActionExecutionOutcome::error(err.message)
                    }
                }
            }
        }
        _ => ActionExecutionOutcome::skipped("未知 Qwen Code 每日动作"),
    }
}

async fn execute_iflow_action(
    db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
) -> ActionExecutionOutcome {
    match action_id {
        "credits_sync" | "quota_sync" => {
            match iflow::fetch_usage_summary(db, secrets, provider, raw_key).await {
                Ok(summary) => ActionExecutionOutcome::done(
                    format!("心流 iFlow 额度已同步（{summary}）"),
                    None,
                    Some(summary),
                ),
                Err(err) => {
                    if err.code == aetherhub_core::ErrorCode::Unauthorized {
                        ActionExecutionOutcome::auth_expired(err.message)
                    } else {
                        ActionExecutionOutcome::error(err.message)
                    }
                }
            }
        }
        _ => ActionExecutionOutcome::skipped("未知 iFlow 每日动作"),
    }
}

async fn execute_bailian_coding_action(
    db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
) -> ActionExecutionOutcome {
    match action_id {
        "credits_sync" | "quota_sync" => {
            match bailian_coding::fetch_usage_summary(db, secrets, provider, raw_key).await {
                Ok(summary) => ActionExecutionOutcome::done(
                    format!("百炼 Coding Plan 额度已同步（{summary}）"),
                    None,
                    Some(summary),
                ),
                Err(err) => {
                    if err.code == aetherhub_core::ErrorCode::Unauthorized {
                        ActionExecutionOutcome::auth_expired(err.message)
                    } else {
                        ActionExecutionOutcome::error(err.message)
                    }
                }
            }
        }
        _ => ActionExecutionOutcome::skipped("未知百炼 Coding Plan 每日动作"),
    }
}

async fn execute_opencode_zen_action(
    db: &Db,
    secrets: &dyn SecretStore,
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
) -> ActionExecutionOutcome {
    match action_id {
        "credits_sync" | "quota_sync" => {
            match opencode_zen::fetch_usage_summary(db, secrets, provider, raw_key).await {
                Ok(summary) => ActionExecutionOutcome::done(
                    format!("OpenCode Zen 额度已同步（{summary}）"),
                    None,
                    Some(summary),
                ),
                Err(err) => {
                    if err.code == aetherhub_core::ErrorCode::Unauthorized {
                        ActionExecutionOutcome::auth_expired(err.message)
                    } else {
                        ActionExecutionOutcome::error(err.message)
                    }
                }
            }
        }
        _ => ActionExecutionOutcome::skipped("未知 OpenCode Zen 每日动作"),
    }
}

// ── 1. WorkBuddy（每日签到 / 补偿礼包 / 猫猫旅行 / 成长任务 / 积分同步）─────────

const WORKBUDDY_ENTERPRISE_SKIP_MSG: &str = "企业号不适用个人签到/礼包";
const WORKBUDDY_INTL_SKIP_MSG: &str = "WorkBuddy 国际版暂不支持国内活动任务";

fn workbuddy_api_root(base_url: &str, realm: Option<&str>) -> String {
    if is_local_mock_url(base_url) {
        return origin_from_base_url(base_url, "https://www.codebuddy.cn");
    }
    let eff = workbuddy::effective_base_url(base_url, realm);
    let trimmed = eff.trim().trim_end_matches('/');
    trimmed
        .strip_suffix("/v2")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_string()
}

fn is_workbuddy_enterprise_account(raw_key: &str, creds: &workbuddy::WorkBuddyCredentials) -> bool {
    if creds.enterprise_id.is_some() {
        return true;
    }
    let trimmed = raw_key.trim();
    if !trimmed.starts_with('{') {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
        return false;
    };
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(&v);
    pick_str_any(data, &["account_type", "accountType", "type"])
        .or_else(|| pick_str_any(&v, &["account_type", "accountType", "type"]))
        .is_some_and(|t| {
            let low = t.to_ascii_lowercase();
            low == "enterprise" || low == "ultimate"
        })
}

fn is_workbuddy_expired_readonly(raw_key: &str, creds: &workbuddy::WorkBuddyCredentials) -> bool {
    if creds.access_token.trim().is_empty() {
        return true;
    }
    if workbuddy::is_token_expired(raw_key, 0) {
        return true;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    workbuddy::jwt_exp_unix(&creds.access_token)
        .or(creds.expires_at)
        .is_some_and(|exp| now >= exp)
}

async fn execute_workbuddy_action(
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
) -> ActionExecutionOutcome {
    let creds = workbuddy::WorkBuddyCredentials::parse(raw_key);
    // 严守 WorkBuddy 防吊销策略：令牌过期时只读返回 AuthExpired，绝不主动调用 refresh！
    if is_workbuddy_expired_readonly(raw_key, &creds) {
        return ActionExecutionOutcome::auth_expired(
            "WorkBuddy 令牌已过期（严守防吊销策略，未触发主动刷新）",
        );
    }

    let enterprise_id = creds.enterprise_id.clone();
    let is_enterprise = is_workbuddy_enterprise_account(raw_key, &creds);
    let is_intl = !is_local_mock_url(&provider.base_url)
        && (workbuddy::is_intl_realm_hint(Some(&provider.base_url))
            || workbuddy::is_intl_realm_hint(creds.realm.as_deref()));
    let root = workbuddy_api_root(&provider.base_url, creds.realm.as_deref());
    let scope = format!("workbuddy:{}", provider.id);
    let client = outbound::http_client_for_account(&scope);

    let build_req = |method: reqwest::Method, url: &str| {
        let mut req = client
            .request(method, url)
            .timeout(DAILY_HTTP_TIMEOUT)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json");
        for (k, v) in workbuddy::build_headers_for_scope(&root, raw_key, Some(&scope)) {
            req = req.header(k, v);
        }
        req
    };

    match action_id {
        "daily_checkin" => {
            if is_enterprise {
                return ActionExecutionOutcome::skipped(WORKBUDDY_ENTERPRISE_SKIP_MSG);
            }
            let status_url = format!("{root}/v2/billing/meter/checkin-activity-status");
            let resp = match build_req(reqwest::Method::POST, &status_url)
                .json(&json!({}))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => return ActionExecutionOutcome::error(format!("签到状态网络异常：{e}")),
            };
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "签到鉴权失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("签到状态接口返回 HTTP {code}"));
            }
            let val: Value = match serde_json::from_str::<Value>(&text) {
                Ok(v) if v.is_object() => v,
                _ => {
                    return ActionExecutionOutcome::error(
                        "签到状态返回非 JSON 响应（可能被网关/WAF 拦截）",
                    );
                }
            };
            if pick_i64_any(&val, &["code", "errCode", "error_code"]) == Some(10001) {
                return ActionExecutionOutcome::skipped(WORKBUDDY_ENTERPRISE_SKIP_MSG);
            }
            if let Some(err) = check_biz_envelope_error(&val, "WorkBuddy 签到状态") {
                return err;
            }
            let parsed_status = parse_workbuddy_checkin_status(&val);
            if parsed_status.checked_in {
                let summary = match parsed_status.streak_days {
                    Some(d) if d > 0 => format!("今日已签到（连签 {d} 天）"),
                    _ => "今日已签到".to_string(),
                };
                return ActionExecutionOutcome::already_done(summary, parsed_status.balance_text);
            }

            stagger_jittered().await;
            let checkin_url = format!("{root}/v2/billing/meter/daily-checkin");
            let resp2 = match build_req(reqwest::Method::POST, &checkin_url)
                .json(&json!({}))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => return ActionExecutionOutcome::error(format!("执行签到网络异常：{e}")),
            };
            let code2 = resp2.status().as_u16();
            let text2 = resp2.text().await.unwrap_or_default();
            if code2 == 401 || code2 == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "签到鉴权失效（HTTP {code2}）"
                ));
            }
            if !(200..300).contains(&code2) {
                return ActionExecutionOutcome::error(format!("执行签到返回 HTTP {code2}"));
            }
            let val2: Value = serde_json::from_str(&text2).unwrap_or(Value::Null);
            if pick_i64_any(&val2, &["code", "errCode"]) == Some(10001) {
                return ActionExecutionOutcome::skipped(WORKBUDDY_ENTERPRISE_SKIP_MSG);
            }
            parse_workbuddy_checkin_claim(&val2)
        }
        "benefits_claim" => {
            if is_enterprise {
                return ActionExecutionOutcome::skipped(WORKBUDDY_ENTERPRISE_SKIP_MSG);
            }
            if is_intl {
                return ActionExecutionOutcome::skipped(WORKBUDDY_INTL_SKIP_MSG);
            }
            let mut claimed_labels: Vec<String> = Vec::new();
            let mut total_credit = 0.0f64;
            let mut saw_enterprise_10001 = false;
            let mut saw_any_ok = false;

            // 注意：补偿与新人礼包端点均不带 `/v2` 前缀！
            let benefit_specs = [
                (
                    "异常补偿",
                    format!("{root}/billing/meter/compensation-status"),
                    format!("{root}/billing/meter/claim-compensation"),
                ),
                (
                    "新人礼包",
                    format!("{root}/billing/meter/check-gift-claimed"),
                    format!("{root}/billing/meter/claim-gift"),
                ),
            ];
            for (label, status_url, claim_url) in benefit_specs {
                let Ok(resp) = build_req(reqwest::Method::POST, &status_url)
                    .json(&json!({}))
                    .send()
                    .await
                else {
                    continue;
                };
                let code = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                if code == 401 || code == 403 {
                    return ActionExecutionOutcome::auth_expired(format!(
                        "{label}查询鉴权失效（HTTP {code}）"
                    ));
                }
                if !(200..300).contains(&code) {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if !val.is_object() {
                    continue;
                }
                let biz_code = pick_i64_any(&val, &["code", "errCode", "error_code"]);
                if biz_code == Some(10001) {
                    saw_enterprise_10001 = true;
                    continue;
                }
                if !is_ok_json_envelope(&val) {
                    continue;
                }
                saw_any_ok = true;
                let data = val.get("data").filter(|d| d.is_object()).unwrap_or(&val);
                let active =
                    pick_bool_any(data, &["active", "is_active", "isActive"]).unwrap_or(true);
                let claimed =
                    pick_bool_any(data, &["claimed", "is_claimed", "isClaimed"]).unwrap_or(false);
                let claimable = pick_bool_any(data, &["claimable", "can_claim", "canClaim"])
                    .unwrap_or(active && !claimed);
                if !claimable || claimed {
                    continue;
                }
                let credit_num =
                    pick_f64_any(data, &["credit_num", "creditNum", "credit", "credits"])
                        .unwrap_or(0.0);
                if let Ok(c_resp) = build_req(reqwest::Method::POST, &claim_url)
                    .json(&json!({}))
                    .send()
                    .await
                {
                    let c_code = c_resp.status().as_u16();
                    let c_text = c_resp.text().await.unwrap_or_default();
                    if c_code == 401 || c_code == 403 {
                        return ActionExecutionOutcome::auth_expired(format!(
                            "{label}领取鉴权失效（HTTP {c_code}）"
                        ));
                    }
                    if (200..300).contains(&c_code) {
                        if let Ok(c_val) = serde_json::from_str::<Value>(&c_text) {
                            if is_ok_json_envelope(&c_val) {
                                let c_data = c_val
                                    .get("data")
                                    .filter(|d| d.is_object())
                                    .unwrap_or(&c_val);
                                let got = pick_f64_any(
                                    c_data,
                                    &[
                                        "credit",
                                        "credit_num",
                                        "credit_granted",
                                        "credits",
                                        "amount",
                                    ],
                                )
                                .unwrap_or(credit_num);
                                total_credit += got.max(0.0);
                                claimed_labels.push(label.to_string());
                            }
                        }
                    }
                }
            }

            if !claimed_labels.is_empty() {
                let reward = if total_credit > 0.0 {
                    Some(format!("+{} 积分", format_compact_num(total_credit)))
                } else {
                    Some(format!("领取 {}", claimed_labels.join(" / ")))
                };
                ActionExecutionOutcome::done(
                    format!("已领取 WorkBuddy {}", claimed_labels.join("、")),
                    reward,
                    None,
                )
            } else if saw_enterprise_10001 && !saw_any_ok {
                ActionExecutionOutcome::skipped(WORKBUDDY_ENTERPRISE_SKIP_MSG)
            } else if saw_any_ok {
                ActionExecutionOutcome::already_done("当前无可领取的补偿或新人礼包", None)
            } else {
                ActionExecutionOutcome::skipped("补偿/新人礼包接口暂不可用")
            }
        }
        "buddy_travel" => {
            if is_enterprise {
                return ActionExecutionOutcome::skipped(WORKBUDDY_ENTERPRISE_SKIP_MSG);
            }
            if is_intl {
                return ActionExecutionOutcome::skipped(WORKBUDDY_INTL_SKIP_MSG);
            }
            let status_url = format!("{root}/v2/activity/growth/buddy/travel/status");
            let resp = match build_req(reqwest::Method::GET, &status_url).send().await {
                Ok(r) => r,
                Err(e) => {
                    return ActionExecutionOutcome::error(format!("猫猫旅行状态网络异常：{e}"))
                }
            };
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "猫猫旅行鉴权失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("猫猫旅行状态返回 HTTP {code}"));
            }
            let val: Value = match serde_json::from_str::<Value>(&text) {
                Ok(v) if v.is_object() => v,
                _ => {
                    return ActionExecutionOutcome::error(
                        "猫猫旅行状态返回非 JSON 响应（可能被网关/WAF 拦截）",
                    );
                }
            };
            if pick_i64_any(&val, &["code", "errCode", "error_code"]) == Some(10001) {
                return ActionExecutionOutcome::skipped(WORKBUDDY_ENTERPRISE_SKIP_MSG);
            }
            if let Some(err) = check_biz_envelope_error(&val, "猫猫旅行状态") {
                return err;
            }
            let parsed = parse_workbuddy_travel_status(&val);
            match parsed.state.as_str() {
                "arrived" => {
                    let Some(record_id) = parsed.record_id else {
                        return ActionExecutionOutcome::skipped("猫猫已到达但缺少 record_id");
                    };
                    let claim_url = format!("{root}/v2/activity/growth/buddy/travel/claim");
                    let claim_resp = match build_req(reqwest::Method::POST, &claim_url)
                        .json(&json!({ "recordId": record_id, "record_id": record_id }))
                        .send()
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            return ActionExecutionOutcome::error(format!(
                                "猫猫旅行收菜网络异常：{e}"
                            ))
                        }
                    };
                    let c_code = claim_resp.status().as_u16();
                    let c_text = claim_resp.text().await.unwrap_or_default();
                    if c_code == 401 || c_code == 403 {
                        return ActionExecutionOutcome::auth_expired("猫猫收菜鉴权失效");
                    }
                    if !(200..300).contains(&c_code) {
                        return ActionExecutionOutcome::error(format!(
                            "猫猫旅行收菜返回 HTTP {c_code}"
                        ));
                    }
                    let c_val: Value = match serde_json::from_str::<Value>(&c_text) {
                        Ok(v) if v.is_object() => v,
                        _ => {
                            return ActionExecutionOutcome::error(
                                "猫猫旅行收菜返回非 JSON 响应（可能被网关/WAF 拦截）",
                            );
                        }
                    };
                    if let Some(err) = check_biz_envelope_error(&c_val, "猫猫旅行收菜") {
                        return err;
                    }
                    let reward = extract_reward_text(&c_val);
                    // 收菜后顺手再次派猫出发（尽力而为，不影响收菜成功判定）
                    stagger_jittered().await;
                    let loc_id = parsed.location_id.unwrap_or(1);
                    let depart_url = format!("{root}/v2/activity/growth/buddy/travel/depart");
                    let departed = match build_req(reqwest::Method::POST, &depart_url)
                        .json(&json!({ "locationId": loc_id, "location_id": loc_id }))
                        .send()
                        .await
                    {
                        Ok(r) if r.status().is_success() => {
                            let d_text = r.text().await.unwrap_or_default();
                            serde_json::from_str::<Value>(&d_text)
                                .ok()
                                .is_some_and(|v| is_ok_json_envelope(&v))
                        }
                        _ => false,
                    };
                    let summary = if departed {
                        format!("猫猫旅行已收菜并再次出发（地点 #{loc_id}）")
                    } else {
                        "猫猫旅行已收菜领奖".to_string()
                    };
                    ActionExecutionOutcome::done(summary, reward, None)
                }
                "idle" => {
                    let loc_id = parsed.location_id.unwrap_or(1);
                    let depart_url = format!("{root}/v2/activity/growth/buddy/travel/depart");
                    let dep_resp = match build_req(reqwest::Method::POST, &depart_url)
                        .json(&json!({ "locationId": loc_id, "location_id": loc_id }))
                        .send()
                        .await
                    {
                        Ok(r) => r,
                        Err(e) => {
                            return ActionExecutionOutcome::error(format!(
                                "猫猫旅行出发网络异常：{e}"
                            ))
                        }
                    };
                    let d_code = dep_resp.status().as_u16();
                    let d_text = dep_resp.text().await.unwrap_or_default();
                    if d_code == 401 || d_code == 403 {
                        return ActionExecutionOutcome::auth_expired("猫猫出发鉴权失效");
                    }
                    if !(200..300).contains(&d_code) {
                        return ActionExecutionOutcome::error(format!(
                            "猫猫旅行出发返回 HTTP {d_code}"
                        ));
                    }
                    let d_val: Value = match serde_json::from_str::<Value>(&d_text) {
                        Ok(v) if v.is_object() => v,
                        _ => {
                            return ActionExecutionOutcome::error(
                                "猫猫旅行出发返回非 JSON 响应（可能被网关/WAF 拦截）",
                            );
                        }
                    };
                    if let Some(err) = check_biz_envelope_error(&d_val, "猫猫旅行出发") {
                        return err;
                    }
                    ActionExecutionOutcome::done(
                        format!("猫猫已出发旅行（地点 #{loc_id}）"),
                        None,
                        None,
                    )
                }
                "traveling" => ActionExecutionOutcome::already_done("猫猫正在旅行途中", None),
                _ => {
                    ActionExecutionOutcome::skipped(format!("猫猫旅行状态未知（{}）", parsed.state))
                }
            }
        }
        "growth_tasks" => {
            if is_enterprise {
                return ActionExecutionOutcome::skipped(WORKBUDDY_ENTERPRISE_SKIP_MSG);
            }
            if is_intl {
                return ActionExecutionOutcome::skipped(WORKBUDDY_INTL_SKIP_MSG);
            }
            let tasks_url = format!("{root}/v2/activity/growth/tasks");
            let resp = match build_req(reqwest::Method::GET, &tasks_url).send().await {
                Ok(r) => r,
                Err(e) => return ActionExecutionOutcome::error(format!("成长任务网络异常：{e}")),
            };
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "成长任务鉴权失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("成长任务接口返回 HTTP {code}"));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if pick_i64_any(&val, &["code", "errCode"]) == Some(10001) {
                return ActionExecutionOutcome::skipped(WORKBUDDY_ENTERPRISE_SKIP_MSG);
            }
            let tasks = parse_workbuddy_growth_tasks(&val);

            let mut accepted = 0usize;
            let mut claimed = 0usize;
            for t in &tasks {
                if t.can_accept && t.is_free {
                    stagger_jittered().await;
                    let accept_url = format!("{root}/v2/activity/growth/tasks/accept");
                    if let Ok(r) = build_req(reqwest::Method::POST, &accept_url)
                        .json(&json!({ "taskCode": t.code, "task_code": t.code }))
                        .send()
                        .await
                    {
                        if r.status().is_success() {
                            accepted += 1;
                        }
                    }
                } else if t.can_claim {
                    stagger_jittered().await;
                    let claim_url = format!("{root}/v2/activity/growth/tasks/{}/claim", t.code);
                    if let Ok(r) = build_req(reqwest::Method::POST, &claim_url)
                        .json(&json!({}))
                        .send()
                        .await
                    {
                        if r.status().is_success() {
                            claimed += 1;
                        }
                    }
                }
            }

            // 读取连登进度并自动兑换所有 status == "available" 的连登档位（带 UUID client_token 防 400）
            let mut streak_note: Option<String> = None;
            let mut redeemed_tiers = Vec::new();
            let mut redeemed_credits = 0.0f64;
            let streak_urls = [
                format!("{root}/v2/activity/growth/streak"),
                format!("{root}/activity/growth/streak"),
            ];
            for s_url in streak_urls {
                let Ok(r) = build_req(reqwest::Method::GET, &s_url).send().await else {
                    continue;
                };
                if r.status().as_u16() == 404 {
                    continue;
                }
                if r.status().is_success() {
                    let s_text = r.text().await.unwrap_or_default();
                    let s_val: Value = serde_json::from_str(&s_text).unwrap_or(Value::Null);
                    let detail = parse_workbuddy_streak_detail(&s_val);
                    streak_note = detail.days.map(|d| format!("连登 {d} 天"));
                    for tier in detail.available_tiers {
                        let client_token = Uuid::new_v4().to_string();
                        let redeem_body = json!({
                            "tier": tier,
                            "client_token": client_token,
                        });
                        // 官方成长中心路径为 `/activity/growth/redeem`，404 时兼容 `/v2/activity/growth/redeem`
                        let redeem_urls = [
                            format!("{root}/activity/growth/redeem"),
                            format!("{root}/v2/activity/growth/redeem"),
                        ];
                        for r_url in redeem_urls {
                            let Ok(rr) = build_req(reqwest::Method::POST, &r_url)
                                .json(&redeem_body)
                                .send()
                                .await
                            else {
                                continue;
                            };
                            if rr.status().as_u16() == 404 {
                                continue;
                            }
                            if rr.status().is_success() {
                                let r_text = rr.text().await.unwrap_or_default();
                                let r_val: Value =
                                    serde_json::from_str(&r_text).unwrap_or(Value::Null);
                                let r_code =
                                    pick_i64_any(&r_val, &["code", "errCode"]).unwrap_or(0);
                                if r_code == 0 || r_code == 200 {
                                    let r_data = r_val
                                        .get("data")
                                        .filter(|d| d.is_object())
                                        .unwrap_or(&r_val);
                                    if pick_bool_any(r_data, &["already_claimed", "alreadyClaimed"])
                                        != Some(true)
                                    {
                                        let c = pick_f64_any(
                                            r_data,
                                            &[
                                                "credit_granted",
                                                "creditGranted",
                                                "credit",
                                                "credits",
                                            ],
                                        )
                                        .unwrap_or(0.0);
                                        redeemed_credits += c.max(0.0);
                                        redeemed_tiers.push(tier.clone());
                                    }
                                }
                            }
                            break;
                        }
                    }
                    break;
                }
            }

            let mut parts = Vec::new();
            if accepted > 0 {
                parts.push(format!("接取 {accepted} 项任务"));
            }
            if claimed > 0 {
                parts.push(format!("领奖 {claimed} 项"));
            }
            if !redeemed_tiers.is_empty() {
                parts.push(format!("兑换连登档位 {}", redeemed_tiers.join("/")));
            }
            if let Some(st) = streak_note {
                parts.push(st);
            }
            if accepted > 0 || claimed > 0 || !redeemed_tiers.is_empty() {
                let reward = if redeemed_credits > 0.0 {
                    Some(format!("+{} 积分", format_compact_num(redeemed_credits)))
                } else if claimed > 0 {
                    Some(format!("领取 {claimed} 项任务奖励"))
                } else {
                    None
                };
                ActionExecutionOutcome::done(parts.join(" · "), reward, None)
            } else {
                let summary = if parts.is_empty() {
                    "成长任务暂无可领奖励".to_string()
                } else {
                    format!("成长任务已核对 · {}", parts.join(" · "))
                };
                ActionExecutionOutcome::already_done(summary, None)
            }
        }
        "credits_sync" => {
            // 1. 若已知为企业号，优先直接查企业表 `/billing/meter/get-enterprise-user-usage`（注意无 `/v2` 前缀）
            let query_enterprise = |eid: Option<String>| {
                let url = format!("{root}/billing/meter/get-enterprise-user-usage");
                let body = match eid {
                    Some(id) => json!({ "enterprise_id": id }),
                    None => json!({}),
                };
                build_req(reqwest::Method::POST, &url).json(&body)
            };

            if is_enterprise {
                match query_enterprise(enterprise_id.clone()).send().await {
                    Ok(resp) => {
                        let code = resp.status().as_u16();
                        let text = resp.text().await.unwrap_or_default();
                        if code == 401 || code == 403 {
                            return ActionExecutionOutcome::auth_expired(format!(
                                "企业积分鉴权失效（HTTP {code}）"
                            ));
                        }
                        if (200..300).contains(&code) {
                            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                            if let Some(bal) = parse_workbuddy_enterprise_usage(&val) {
                                return ActionExecutionOutcome::done(
                                    format!("企业积分余额已同步（{bal}）"),
                                    None,
                                    Some(bal),
                                );
                            }
                        }
                    }
                    Err(e) => {
                        return ActionExecutionOutcome::error(format!(
                            "企业积分余额查询网络异常：{e}"
                        ))
                    }
                }
            }

            // 2. 优先尝试官方新计费聚合端点：
            //    - `POST /billing/meter/get-user-resource-summary`
            //    - `POST /billing/meter/get-user-resource-free-packages` + `paid-packages`
            //    未命中/404 时无缝回退至 `/v2/billing/meter/get-user-resource`
            let mut last_status = 0u16;
            let summary_url = format!("{root}/billing/meter/get-user-resource-summary");
            if let Ok(resp) = build_req(reqwest::Method::POST, &summary_url)
                .json(&json!({}))
                .send()
                .await
            {
                let code = resp.status().as_u16();
                last_status = code;
                if code == 401 || code == 403 {
                    return ActionExecutionOutcome::auth_expired(format!(
                        "积分余额鉴权失效（HTTP {code}）"
                    ));
                }
                if (200..300).contains(&code) {
                    let text = resp.text().await.unwrap_or_default();
                    let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    if let Some(bal) = parse_workbuddy_resource_summary(&val) {
                        return ActionExecutionOutcome::done(
                            format!("积分余额已同步（{bal}）"),
                            None,
                            Some(bal),
                        );
                    }
                }
            }

            let mut pkg_total = 0.0f64;
            let mut pkg_saw_any = false;
            for pkg_path in [
                "/billing/meter/get-user-resource-free-packages",
                "/billing/meter/get-user-resource-paid-packages",
            ] {
                let pkg_url = format!("{root}{pkg_path}");
                if let Ok(resp) = build_req(reqwest::Method::POST, &pkg_url)
                    .json(&json!({ "PageNumber": 1, "PageSize": 100 }))
                    .send()
                    .await
                {
                    let code = resp.status().as_u16();
                    last_status = code;
                    if code == 401 || code == 403 {
                        return ActionExecutionOutcome::auth_expired(format!(
                            "积分余额鉴权失效（HTTP {code}）"
                        ));
                    }
                    if (200..300).contains(&code) {
                        let text = resp.text().await.unwrap_or_default();
                        let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                        if let Some(sum) = parse_workbuddy_resource_accounts_sum(&val) {
                            pkg_saw_any = true;
                            pkg_total += sum;
                        }
                    }
                }
            }
            if pkg_saw_any {
                let bal = format!("{} 积分", format_compact_num(pkg_total));
                return ActionExecutionOutcome::done(
                    format!("积分余额已同步（{bal}）"),
                    None,
                    Some(bal),
                );
            }

            // 2b. 回退个人表 `POST /v2/billing/meter/get-user-resource`（严格过滤 `CapacityUnit in {credit, credits}` 且排除已过期包）
            let now_dt = OffsetDateTime::now_utc();
            let begin_str = format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                now_dt.year(),
                u8::from(now_dt.month()),
                now_dt.day(),
                now_dt.hour(),
                now_dt.minute(),
                now_dt.second(),
            );
            let end_str = format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                now_dt.year() + 100,
                u8::from(now_dt.month()),
                now_dt.day(),
                now_dt.hour(),
                now_dt.minute(),
                now_dt.second(),
            );
            let resource_url = format!("{root}/v2/billing/meter/get-user-resource");
            let mut personal_empty = false;
            if let Ok(resp) = build_req(reqwest::Method::POST, &resource_url)
                .json(&json!({
                    "PageNumber": 1,
                    "PageSize": 100,
                    "ProductCode": "p_tcaca",
                    "Status": [0, 3],
                    "PackageEndTimeRangeBegin": begin_str,
                    "PackageEndTimeRangeEnd": end_str,
                }))
                .send()
                .await
            {
                let code = resp.status().as_u16();
                last_status = code;
                if code == 401 || code == 403 {
                    return ActionExecutionOutcome::auth_expired(format!(
                        "积分余额鉴权失效（HTTP {code}）"
                    ));
                }
                if (200..300).contains(&code) {
                    let text = resp.text().await.unwrap_or_default();
                    let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    if let Some(bal) = parse_workbuddy_user_resource_credits(&val) {
                        return ActionExecutionOutcome::done(
                            format!("积分余额已同步（{bal}）"),
                            None,
                            Some(bal),
                        );
                    }
                    personal_empty = true;
                }
            }

            // 3. 个人表 Accounts 为空时自动回退查询企业表 `/billing/meter/get-enterprise-user-usage`（无 `/v2` 前缀）
            if personal_empty || !is_enterprise {
                if let Ok(resp) = query_enterprise(enterprise_id).send().await {
                    let code = resp.status().as_u16();
                    if code == 401 || code == 403 {
                        return ActionExecutionOutcome::auth_expired(format!(
                            "企业积分鉴权失效（HTTP {code}）"
                        ));
                    }
                    if (200..300).contains(&code) {
                        let text = resp.text().await.unwrap_or_default();
                        let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                        if let Some(bal) = parse_workbuddy_enterprise_usage(&val) {
                            return ActionExecutionOutcome::done(
                                format!("企业积分余额已同步（{bal}）"),
                                None,
                                Some(bal),
                            );
                        }
                    }
                }
            }

            let candidates = [
                (
                    reqwest::Method::GET,
                    format!("{root}/v2/billing/meter/balance"),
                ),
                (
                    reqwest::Method::GET,
                    format!("{root}/v2/billing/meter/credits"),
                ),
                (
                    reqwest::Method::POST,
                    format!("{root}/v2/billing/meter/checkin-activity-status"),
                ),
            ];
            for (method, url) in candidates {
                let mut req = build_req(method.clone(), &url);
                if method == reqwest::Method::POST {
                    req = req.json(&json!({}));
                }
                let Ok(resp) = req.send().await else {
                    continue;
                };
                let code = resp.status().as_u16();
                last_status = code;
                if code == 401 || code == 403 {
                    return ActionExecutionOutcome::auth_expired(format!(
                        "积分余额鉴权失效（HTTP {code}）"
                    ));
                }
                if !(200..300).contains(&code) {
                    continue;
                }
                let text = resp.text().await.unwrap_or_default();
                let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                if let Some(bal) = parse_workbuddy_credits_balance(&val) {
                    return ActionExecutionOutcome::done(
                        format!("积分余额已同步（{bal}）"),
                        None,
                        Some(bal),
                    );
                }
            }
            if personal_empty {
                return ActionExecutionOutcome::done(
                    "积分余额已同步（0 积分）",
                    None,
                    Some("0 积分".to_string()),
                );
            }
            if last_status == 0 {
                ActionExecutionOutcome::error("积分余额查询网络失败")
            } else {
                ActionExecutionOutcome::skipped(format!(
                    "未解析到可用积分字段（最近 HTTP {last_status}）"
                ))
            }
        }
        _ => ActionExecutionOutcome::skipped("未知 WorkBuddy 每日动作"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedWorkBuddyCheckinStatus {
    pub checked_in: bool,
    pub streak_days: Option<i64>,
    pub balance_text: Option<String>,
}

pub fn parse_workbuddy_checkin_status(v: &Value) -> ParsedWorkBuddyCheckinStatus {
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let checked_in = pick_bool_any(
        data,
        &[
            "checkedIn",
            "checked_in",
            "isCheckedIn",
            "is_checked_in",
            "todayCheckedIn",
            "today_checked_in",
            "hasCheckedIn",
            "signedIn",
        ],
    )
    .or_else(|| {
        pick_str_any(data, &["status", "checkinStatus", "checkin_status"]).map(|s| {
            let low = s.to_ascii_lowercase();
            matches!(
                low.as_str(),
                "checked" | "checked_in" | "signed" | "done" | "claimed"
            )
        })
    })
    .unwrap_or(false);

    let streak_days = pick_i64_any(
        data,
        &[
            "streakDays",
            "streak_days",
            "consecutiveDays",
            "consecutive_days",
            "continueDays",
            "continue_days",
            "streak",
        ],
    );
    let balance_text = parse_workbuddy_credits_balance(v);
    ParsedWorkBuddyCheckinStatus {
        checked_in,
        streak_days,
        balance_text,
    }
}

pub fn parse_workbuddy_checkin_claim(v: &Value) -> ActionExecutionOutcome {
    if !v.is_object() {
        return ActionExecutionOutcome::error("签到返回非 JSON 响应（可能被网关/WAF 拦截）");
    }
    let msg = pick_str_any(v, &["message", "msg", "error"]).unwrap_or_default();
    let code = pick_i64_any(v, &["code", "errCode", "error_code"]);
    if let Some(c) = code {
        if c != 0 && c != 200 {
            let low = msg.to_ascii_lowercase();
            if msg.contains("已签到") || low.contains("already") {
                return ActionExecutionOutcome::already_done(
                    "今日已签到",
                    parse_workbuddy_credits_balance(v),
                );
            }
            if c == 401 || c == 403 || low.contains("unauth") || low.contains("expired") {
                return ActionExecutionOutcome::auth_expired(format!("签到鉴权失败（code {c}）"));
            }
            return ActionExecutionOutcome::error(format!(
                "签到返回业务错误（code {c}{}）",
                if msg.is_empty() {
                    String::new()
                } else {
                    format!(": {msg}")
                }
            ));
        }
    }
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        let low = msg.to_ascii_lowercase();
        if msg.contains("已签到") || low.contains("already") {
            return ActionExecutionOutcome::already_done(
                "今日已签到",
                parse_workbuddy_credits_balance(v),
            );
        }
        if low.contains("unauth") || low.contains("expired") {
            return ActionExecutionOutcome::auth_expired("签到鉴权失败");
        }
        return ActionExecutionOutcome::error(format!(
            "签到返回失败（success=false{}）",
            if msg.is_empty() {
                String::new()
            } else {
                format!(": {msg}")
            }
        ));
    }
    let reward = extract_reward_text(v);
    let balance = parse_workbuddy_credits_balance(v);
    let summary = match &reward {
        Some(r) => format!("每日签到成功（{r}）"),
        None => "每日签到成功".to_string(),
    };
    ActionExecutionOutcome::done(summary, reward, balance)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedWorkBuddyTravelStatus {
    /// `"arrived"` | `"idle"` | `"traveling"` | `"unknown"`
    pub state: String,
    pub record_id: Option<String>,
    pub location_id: Option<i64>,
}

pub fn parse_workbuddy_travel_status(v: &Value) -> ParsedWorkBuddyTravelStatus {
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let raw_state = pick_str_any(data, &["status", "travelStatus", "travel_status", "state"])
        .unwrap_or_default()
        .to_ascii_lowercase();

    let record_id = pick_id_any(
        data,
        &[
            "recordId",
            "record_id",
            "travelRecordId",
            "travel_record_id",
            "id",
        ],
    )
    .or_else(|| {
        data.get("currentTravel")
            .or_else(|| data.get("current_travel"))
            .or_else(|| data.get("record"))
            .and_then(|sub| pick_id_any(sub, &["recordId", "record_id", "id"]))
    });

    let location_id = pick_i64_any(
        data,
        &[
            "defaultLocationId",
            "default_location_id",
            "locationId",
            "location_id",
        ],
    )
    .or_else(|| {
        data.get("availableLocations")
            .or_else(|| data.get("available_locations"))
            .or_else(|| data.get("locations"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|item| pick_i64_any(item, &["locationId", "location_id", "id"]))
    });

    let state = match raw_state.as_str() {
        "arrived" | "completed" | "finished" | "claimable" | "ready" | "can_claim" => {
            "arrived".to_string()
        }
        "idle" | "none" | "ready_to_depart" | "not_started" | "home" => "idle".to_string(),
        "traveling" | "travelling" | "in_progress" | "running" | "departed" | "ongoing" => {
            "traveling".to_string()
        }
        _ => {
            if pick_bool_any(data, &["canClaim", "can_claim", "arrived"]) == Some(true)
                && record_id.is_some()
            {
                "arrived".to_string()
            } else if pick_bool_any(data, &["canDepart", "can_depart", "isIdle", "is_idle"])
                == Some(true)
            {
                "idle".to_string()
            } else {
                "unknown".to_string()
            }
        }
    };

    ParsedWorkBuddyTravelStatus {
        state,
        record_id,
        location_id,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGrowthTask {
    pub code: String,
    pub is_free: bool,
    pub can_accept: bool,
    pub can_claim: bool,
}

pub fn parse_workbuddy_growth_tasks(v: &Value) -> Vec<ParsedGrowthTask> {
    let arr = v
        .get("data")
        .and_then(|d| {
            d.as_array()
                .or_else(|| d.get("tasks").and_then(Value::as_array))
                .or_else(|| d.get("list").and_then(Value::as_array))
        })
        .or_else(|| v.get("tasks").and_then(Value::as_array))
        .or_else(|| v.as_array());

    let Some(items) = arr else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in items {
        let Some(code) = pick_id_any(item, &["taskCode", "task_code", "code", "id"]) else {
            continue;
        };
        let need_pay =
            pick_bool_any(item, &["needPay", "need_pay", "isPaid", "paid"]).unwrap_or(false);
        let is_free = pick_bool_any(item, &["isFree", "is_free"]).unwrap_or(!need_pay);
        let status = pick_str_any(item, &["status", "taskStatus", "state"])
            .unwrap_or_default()
            .to_ascii_lowercase();
        let status_num = pick_i64_any(item, &["status", "taskStatus"]);

        let can_claim = pick_bool_any(item, &["canClaim", "can_claim", "claimable"])
            .unwrap_or_else(|| {
                matches!(
                    status.as_str(),
                    "completed" | "claimable" | "can_claim" | "unclaimed" | "done" | "reward_ready"
                ) || status_num == Some(2)
            });
        let can_accept = pick_bool_any(item, &["canAccept", "can_accept"]).unwrap_or_else(|| {
            matches!(
                status.as_str(),
                "unaccepted" | "not_accepted" | "available" | "init" | "pending_accept"
            ) || status_num == Some(0)
        });

        out.push(ParsedGrowthTask {
            code,
            is_free,
            can_accept,
            can_claim,
        });
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedWorkBuddyStreak {
    pub days: Option<i64>,
    pub available_tiers: Vec<String>,
}

pub fn parse_workbuddy_streak_detail(v: &Value) -> ParsedWorkBuddyStreak {
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let days = data
        .get("streak")
        .and_then(|s| pick_i64_any(s, &["days", "streak_days", "streakDays"]))
        .or_else(|| {
            pick_i64_any(
                data,
                &[
                    "streakDays",
                    "streak_days",
                    "currentStreak",
                    "days",
                    "consecutiveDays",
                ],
            )
        });
    let mut available_tiers = Vec::new();
    if let Some(redemption) = data.get("redemption_status").and_then(Value::as_object) {
        for tier in ["7d", "14d", "28d"] {
            let key = format!("tier_{tier}_status");
            if redemption
                .get(&key)
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("available"))
            {
                available_tiers.push(tier.to_string());
            }
        }
    }
    ParsedWorkBuddyStreak {
        days,
        available_tiers,
    }
}

pub fn parse_workbuddy_streak(v: &Value) -> Option<String> {
    let detail = parse_workbuddy_streak_detail(v);
    let days = detail.days?;
    if detail.available_tiers.is_empty() {
        Some(format!("连登 {days} 天"))
    } else {
        Some(format!(
            "连登 {days} 天（可兑 {}）",
            detail.available_tiers.join("/")
        ))
    }
}

pub fn parse_workbuddy_credits_balance(v: &Value) -> Option<String> {
    if let Some(res) = parse_workbuddy_user_resource_credits(v) {
        return Some(res);
    }
    if let Some(ent) = parse_workbuddy_enterprise_usage(v) {
        return Some(ent);
    }
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let num = pick_f64_any(
        data,
        &[
            "availableCredits",
            "available_credits",
            "remainingCredits",
            "remaining_credits",
            "totalCredits",
            "total_credits",
            "credits",
            "balance",
            "points",
            "totalPoints",
            "total_points",
            "freeCredits",
        ],
    )?;
    Some(format!("{} 积分", format_compact_num(num)))
}

/// 解析 WorkBuddy 企业表 `POST /billing/meter/get-enterprise-user-usage`：
/// 上游 `{ credit: 已用, limitNum: 总额 }`，真实余量为 `limitNum - credit`！
pub fn parse_workbuddy_enterprise_usage(v: &Value) -> Option<String> {
    if let Some(code) = v.get("code").and_then(Value::as_i64) {
        if code != 0 && code != 200 {
            return None;
        }
    }
    let wrapper = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let inner = wrapper
        .get("Data")
        .filter(|d| d.is_object())
        .unwrap_or(wrapper);
    let limit = pick_f64_any(inner, &["limitNum", "limit_num", "limit"])?;
    let used = pick_f64_any(inner, &["credit", "usedCredit", "used_credit"])?;
    let remain = (limit - used).max(0.0);
    if remain <= 0.0 {
        Some(format!(
            "企业积分 0 / {} 积分（已耗尽）",
            format_compact_num(limit)
        ))
    } else {
        Some(format!(
            "企业积分 剩余 {} / {} 积分",
            format_compact_num(remain),
            format_compact_num(limit)
        ))
    }
}

/// 解析时间戳（支持 Unix 秒、Unix 毫秒、RFC3339 与 `YYYY-MM-DD HH:MM:SS`）。
fn parse_expiry_unix_secs(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            let raw = n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?;
            if raw <= 0 {
                return None;
            }
            Some(if raw > 10_000_000_000 {
                raw / 1000
            } else {
                raw
            })
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(raw) = t.parse::<i64>() {
                if raw <= 0 {
                    return None;
                }
                return Some(if raw > 10_000_000_000 {
                    raw / 1000
                } else {
                    raw
                });
            }
            if let Ok(dt) = OffsetDateTime::parse(t, &time::format_description::well_known::Rfc3339)
            {
                return Some(dt.unix_timestamp());
            }
            // 解析 "YYYY-MM-DD HH:MM:SS" 或 "YYYY-MM-DDTHH:MM:SS"
            let normalized = t.replace('T', " ");
            let mut parts = normalized.split_whitespace();
            let date_part = parts.next()?;
            let time_part = parts.next().unwrap_or("00:00:00");
            let date = parse_ymd(date_part)?;
            let mut tp = time_part.split(':');
            let hh: u8 = tp.next()?.parse().ok()?;
            let mm: u8 = tp.next()?.parse().ok()?;
            let ss: u8 = tp
                .next()
                .and_then(|x| x.split('.').next())
                .and_then(|x| x.parse().ok())
                .unwrap_or(0);
            let tm = time::Time::from_hms(hh, mm, ss).ok()?;
            Some(date.with_time(tm).assume_utc().unix_timestamp())
        }
        _ => None,
    }
}

/// 解析 WorkBuddy 官方 `/billing/meter/get-user-resource-summary` 返回的积分余量。
pub fn parse_workbuddy_resource_summary(v: &Value) -> Option<String> {
    if let Some(code) = v.get("code").and_then(Value::as_i64) {
        if code != 0 && code != 200 {
            return None;
        }
    }
    if let Some(res) = parse_workbuddy_user_resource_credits(v) {
        return Some(res);
    }
    let wrapper = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let inner = wrapper
        .pointer("/Response/Data")
        .or_else(|| wrapper.get("Data"))
        .filter(|d| d.is_object())
        .unwrap_or(wrapper);

    // 优先读取高精度切片/周期/总剩余字段
    let remain = [
        "SlicePeriodCapacityRemainPrecise",
        "slicePeriodCapacityRemainPrecise",
        "CycleCapacityRemainPrecise",
        "cycleCapacityRemainPrecise",
        "CapacityRemainPrecise",
        "capacityRemainPrecise",
        "RemainPrecise",
        "remainPrecise",
        "TotalRemainPrecise",
        "totalRemainPrecise",
        "SlicePeriodCapacityRemain",
        "CycleCapacityRemain",
        "CapacityRemain",
        "TotalRemain",
        "totalRemain",
        "total_remain",
        "availableCredits",
        "available_credits",
        "remainingCredits",
        "remaining_credits",
    ]
    .iter()
    .find_map(|k| inner.get(*k).and_then(value_as_f64))?;

    Some(format!("{} 积分", format_compact_num(remain.max(0.0))))
}

fn parse_workbuddy_resource_accounts_sum(v: &Value) -> Option<f64> {
    if let Some(code) = v.get("code").and_then(Value::as_i64) {
        if code != 0 && code != 200 {
            return None;
        }
    }
    let accounts = v
        .pointer("/data/Response/Data/Accounts")
        .or_else(|| v.pointer("/Response/Data/Accounts"))
        .or_else(|| v.pointer("/data/Response/Data/Packages"))
        .or_else(|| v.pointer("/data/Data/Accounts"))
        .or_else(|| v.pointer("/data/Data/Packages"))
        .or_else(|| v.pointer("/data/Accounts"))
        .or_else(|| v.pointer("/data/Packages"))
        .or_else(|| v.pointer("/data/packages"))
        .or_else(|| v.pointer("/data/list"))
        .or_else(|| v.get("Accounts"))
        .or_else(|| v.get("Packages"))
        .and_then(Value::as_array)?;
    if accounts.is_empty() {
        return None;
    }

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut total = 0.0f64;
    for acc in accounts {
        let unit = acc
            .get("CapacityUnit")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let sub_product = acc
            .get("SubProductCode")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if let Some(u) = unit {
            let low = u.to_ascii_lowercase();
            if low != "credit" && low != "credits" {
                continue;
            }
        } else if sub_product.contains("resource_points") {
            continue;
        }

        // 过滤已过期包（CapacityType == 4 为月度循环包，不按 ExpiredTime 丢弃）
        let is_monthly = pick_i64_any(acc, &["CapacityType"]) == Some(4);
        if !is_monthly {
            if let Some(exp_secs) = acc
                .get("ExpiredTime")
                .or_else(|| acc.get("expiredTime"))
                .or_else(|| acc.get("expired_time"))
                .and_then(parse_expiry_unix_secs)
            {
                if exp_secs > 0 && exp_secs < now_secs {
                    continue;
                }
            }
        }

        let has_slice = acc.get("SlicePeriodCapacityRemainPrecise").is_some()
            || acc.get("SlicePeriodCapacityRemain").is_some();
        let has_cycle = acc.get("CycleCapacityRemainPrecise").is_some()
            || acc.get("CycleCapacityRemain").is_some();
        let remain = if has_slice {
            acc.get("SlicePeriodCapacityRemainPrecise")
                .and_then(value_as_f64)
                .or_else(|| acc.get("SlicePeriodCapacityRemain").and_then(value_as_f64))
                .unwrap_or(0.0)
        } else if has_cycle {
            acc.get("CycleCapacityRemainPrecise")
                .and_then(value_as_f64)
                .or_else(|| acc.get("CycleCapacityRemain").and_then(value_as_f64))
                .unwrap_or(0.0)
        } else {
            acc.get("CapacityRemainPrecise")
                .and_then(value_as_f64)
                .or_else(|| acc.get("CapacityRemain").and_then(value_as_f64))
                .unwrap_or(0.0)
        };
        if remain > 0.0 {
            total += remain;
        }
    }

    Some(total)
}

/// 解析 WorkBuddy `POST /v2/billing/meter/get-user-resource` 返回的真实积分余额。
/// 严格过滤 `CapacityUnit in {"credit","credits"}` 且排除 `"point"` / `resource_points`，
/// 同时过滤掉 `ExpiredTime` 已过期的一次性资源包（月度周期包 `CapacityType == 4` 不过滤）。
pub fn parse_workbuddy_user_resource_credits(v: &Value) -> Option<String> {
    let total = parse_workbuddy_resource_accounts_sum(v)?;
    Some(format!("{} 积分", format_compact_num(total)))
}

// ── 2. Loomy（每日首登领积分 / 日常与新手任务 / 积分同步）──────────────────────

fn loomy_api_base(base_url: &str) -> String {
    let origin = origin_from_base_url(base_url, loomy::DEFAULT_ORIGIN);
    format!("{origin}/api/v1")
}

async fn execute_loomy_action(
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
) -> ActionExecutionOutcome {
    let creds = loomy::LoomyCredentials::parse(raw_key);
    if creds.session.trim().is_empty() {
        return ActionExecutionOutcome::auth_expired("Loomy session 为空");
    }

    let api_base = loomy_api_base(&provider.base_url);
    let scope = format!("loomy:{}", provider.id);
    let client = outbound::http_client_for_account(&scope);

    let build_req = |method: reqwest::Method, url: &str| {
        let mut req = client
            .request(method, url)
            .timeout(DAILY_HTTP_TIMEOUT)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json");
        for (k, v) in loomy::build_headers(raw_key) {
            req = req.header(k, v);
        }
        req
    };

    match action_id {
        "first_login" | "daily_checkin" => {
            let url = format!("{api_base}/points/first-login");
            let resp = match build_req(reqwest::Method::POST, &url)
                .json(&json!({}))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => return ActionExecutionOutcome::error(format!("Loomy 首登网络异常：{e}")),
            };
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "Loomy 登录态失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("Loomy 首登接口返回 HTTP {code}"));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            parse_loomy_first_login(&val)
        }
        "onboarding_tasks" => {
            let list_url = format!("{api_base}/onboarding/tasks");
            let resp = match build_req(reqwest::Method::GET, &list_url).send().await {
                Ok(r) => r,
                Err(e) => return ActionExecutionOutcome::error(format!("Loomy 任务查询异常：{e}")),
            };
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "Loomy 登录态失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("Loomy 任务接口返回 HTTP {code}"));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let tasks = match evaluate_loomy_onboarding_list(&val) {
                Ok(t) => t,
                Err(outcome) => return outcome,
            };
            let complete_url = format!("{api_base}/onboarding/tasks/complete");
            let mut completed = 0usize;
            let mut latest_bal: Option<String> = None;
            let mut last_err: Option<String> = None;
            for task_key in &tasks {
                stagger_jittered().await;
                match build_req(reqwest::Method::POST, &complete_url)
                    .json(&json!({ "key": task_key }))
                    .send()
                    .await
                {
                    Ok(r) => {
                        let c_status = r.status().as_u16();
                        let c_text = r.text().await.unwrap_or_default();
                        if c_status == 401 || c_status == 403 {
                            return ActionExecutionOutcome::auth_expired(format!(
                                "Loomy 任务领取鉴权失效（HTTP {c_status}）"
                            ));
                        }
                        if !(200..300).contains(&c_status) {
                            last_err =
                                Some(format!("Loomy 任务 {task_key} 领取返回 HTTP {c_status}"));
                            continue;
                        }
                        let c_val: Value = serde_json::from_str(&c_text).unwrap_or(Value::Null);
                        if !c_val.is_object() {
                            last_err = Some(format!("Loomy 任务 {task_key} 领取返回非 JSON 响应"));
                            continue;
                        }
                        if is_loomy_auth_code(&c_val) {
                            return ActionExecutionOutcome::auth_expired(
                                "Loomy 会话失效（业务码 100002/020002）",
                            );
                        }
                        if let Some(biz_code) = loomy_biz_error(&c_val) {
                            let msg = pick_str_any(&c_val, &["message", "msg"]).unwrap_or_default();
                            last_err = Some(format!(
                                "Loomy 任务 {task_key} 返回业务码 {biz_code}{}",
                                if msg.is_empty() {
                                    String::new()
                                } else {
                                    format!(": {msg}")
                                }
                            ));
                            continue;
                        }
                        let c_data = c_val
                            .get("data")
                            .filter(|d| d.is_object())
                            .unwrap_or(&c_val);
                        if let Some(b) = pick_f64_any(c_data, &["balance", "availableBalance"]) {
                            latest_bal = Some(format!("{} 积分", format_compact_num(b)));
                        }
                        if pick_bool_any(c_data, &["alreadyCompleted", "already_completed"])
                            != Some(true)
                        {
                            completed += 1;
                        }
                    }
                    Err(e) => {
                        last_err = Some(format!("Loomy 任务 {task_key} 领取异常：{e}"));
                    }
                }
            }
            if completed > 0 {
                ActionExecutionOutcome::done(
                    format!("已完成并领取 {completed} 项 Loomy 日常任务"),
                    Some(format!("{completed} 项任务")),
                    latest_bal,
                )
            } else if let Some(err) = last_err {
                ActionExecutionOutcome::error(err)
            } else {
                ActionExecutionOutcome::already_done("Loomy 日常任务已全部完成", latest_bal)
            }
        }
        "credits_sync" | "quota_sync" => {
            let url = format!("{api_base}/points/records?pageNo=1&pageSize=1&recordType=all");
            let resp = match build_req(reqwest::Method::GET, &url).send().await {
                Ok(r) => r,
                Err(e) => return ActionExecutionOutcome::error(format!("Loomy 积分查询异常：{e}")),
            };
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "Loomy 登录态失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("Loomy 积分接口返回 HTTP {code}"));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if is_loomy_auth_code(&val) {
                return ActionExecutionOutcome::auth_expired(
                    "Loomy 会话失效（业务码 100002/020002）",
                );
            }
            match parse_loomy_points_balance(&val) {
                Some(bal) => ActionExecutionOutcome::done(
                    format!("Loomy 积分已同步（{bal}）"),
                    None,
                    Some(bal),
                ),
                None => ActionExecutionOutcome::skipped("Loomy /points/records 未含可用积分字段"),
            }
        }
        _ => ActionExecutionOutcome::skipped("未知 Loomy 每日动作"),
    }
}

pub fn parse_loomy_points_balance(v: &Value) -> Option<String> {
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let explicit_avail = pick_f64_any(
        data,
        &[
            "availableBalance",
            "available_balance",
            "totalPoints",
            "total_points",
            "points",
        ],
    );
    let base_balance = pick_f64_any(data, &["balance"]);
    let daily = pick_f64_any(data, &["dailyBalance", "daily_balance"]);
    let avail = explicit_avail.or(match (base_balance, daily) {
        (Some(b), Some(d)) => Some(b + d),
        (Some(b), None) => Some(b),
        (None, _) => None,
    });
    match (avail, daily) {
        (Some(a), Some(d)) if d > 0.0 && (a - d).abs() > 1e-6 => Some(format!(
            "可用 {} 积分（当日 {}）",
            format_compact_num(a),
            format_compact_num(d)
        )),
        (Some(a), _) => Some(format!("{} 积分", format_compact_num(a))),
        (None, Some(d)) => Some(format!("当日 {} 积分", format_compact_num(d))),
        (None, None) => None,
    }
}

fn is_loomy_auth_code(v: &Value) -> bool {
    let code = pick_id_any(v, &["code", "errCode", "error_code"]);
    matches!(code.as_deref(), Some("100002" | "020002"))
}

fn loomy_biz_error(v: &Value) -> Option<String> {
    let code = pick_id_any(v, &["code", "errCode", "error_code"])?;
    let trimmed = code.trim();
    if trimmed.is_empty() || matches!(trimmed, "0" | "000000" | "200") {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn evaluate_loomy_onboarding_list(
    v: &Value,
) -> std::result::Result<Vec<String>, ActionExecutionOutcome> {
    if !v.is_object() {
        return Err(ActionExecutionOutcome::error(
            "Loomy 任务接口返回非 JSON 响应",
        ));
    }
    if is_loomy_auth_code(v) {
        return Err(ActionExecutionOutcome::auth_expired(
            "Loomy 会话失效（业务码 100002/020002）",
        ));
    }
    if let Some(biz_code) = loomy_biz_error(v) {
        let msg = pick_str_any(v, &["message", "msg"]).unwrap_or_default();
        return Err(ActionExecutionOutcome::error(format!(
            "Loomy 任务接口返回业务码 {biz_code}{}",
            if msg.is_empty() {
                String::new()
            } else {
                format!(": {msg}")
            }
        )));
    }
    Ok(parse_loomy_onboarding_tasks(v))
}

pub fn parse_loomy_first_login(v: &Value) -> ActionExecutionOutcome {
    if !v.is_object() {
        return ActionExecutionOutcome::error("Loomy 首登接口返回非 JSON 响应");
    }
    if is_loomy_auth_code(v) {
        return ActionExecutionOutcome::auth_expired("Loomy 登录会话已失效");
    }
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let msg = pick_str_any(v, &["message", "msg"])
        .or_else(|| pick_str_any(data, &["message", "msg"]))
        .unwrap_or_default();
    let daily_quota = pick_f64_any(data, &["dailyQuota", "daily_quota"]);
    let daily_balance = pick_f64_any(data, &["dailyBalance", "daily_balance"]);
    let daily_consumed = pick_f64_any(data, &["dailyConsumed", "daily_consumed"]);
    let balance = pick_f64_any(
        data,
        &[
            "availableBalance",
            "available_balance",
            "totalPoints",
            "total_points",
            "balance",
            "currentPoints",
            "current_points",
        ],
    )
    .map(|n| format!("{} 积分", format_compact_num(n)))
    .or_else(|| match (daily_balance, daily_quota) {
        (Some(b), Some(q)) if q > 0.0 => Some(format!(
            "剩余 {} / {} 积分",
            format_compact_num(b),
            format_compact_num(q)
        )),
        (Some(b), _) => Some(format!("{} 积分", format_compact_num(b))),
        (None, Some(q)) => Some(format!("剩余 {} 积分", format_compact_num(q))),
        (None, None) => None,
    });

    let already = pick_bool_any(
        data,
        &[
            "alreadyProcessed",
            "already_processed",
            "alreadyClaimed",
            "already_claimed",
            "claimed",
            "isFirstLoginDone",
        ],
    ) == Some(true)
        || pick_bool_any(data, &["awarded", "granted", "isFirstLogin", "first_login"])
            == Some(false)
        || msg.contains("已领取")
        || msg.contains("重复")
        || msg.to_ascii_lowercase().contains("already");

    if already {
        let summary = match (daily_balance, daily_quota) {
            (Some(b), Some(q)) if q > 0.0 => format!(
                "今日首登积分已领取（每日 {}/{}）",
                format_compact_num(b),
                format_compact_num(q)
            ),
            _ => "今日首登积分已领取".to_string(),
        };
        return ActionExecutionOutcome::already_done(summary, balance);
    }

    if let Some(c) = loomy_biz_error(v) {
        return ActionExecutionOutcome::error(format!(
            "Loomy 首登领积分返回业务码 {c}{}",
            if msg.is_empty() {
                String::new()
            } else {
                format!(": {msg}")
            }
        ));
    }

    let reward = extract_reward_text(v).or_else(|| {
        let granted = match (daily_quota, daily_consumed) {
            (Some(q), Some(c)) => Some((q - c).max(0.0)),
            (Some(q), None) => Some(q),
            _ => daily_balance,
        }?;
        (granted > 0.0).then(|| format!("+{} 积分", format_compact_num(granted)))
    });
    let summary = match &reward {
        Some(r) => format!("每日首登领积分成功（{r}）"),
        None => "每日首登领积分成功".to_string(),
    };
    ActionExecutionOutcome::done(summary, reward, balance)
}

/// 解析 Loomy `GET /api/v1/onboarding/tasks`：
/// 上游 `data.tasks` 是布尔对象映射（`{"first_message": true, "pick_skill": false}`），
/// 返回所有值为 `false` 的任务 key；同时向下兼容历史数组结构。
pub fn parse_loomy_onboarding_tasks(v: &Value) -> Vec<String> {
    let tasks_node = v
        .pointer("/data/tasks")
        .or_else(|| v.get("tasks"))
        .or_else(|| v.get("data"));

    if let Some(map) = tasks_node.and_then(Value::as_object) {
        let mut keys: Vec<String> = map
            .iter()
            .filter(|(_, val)| val.as_bool() == Some(false))
            .map(|(k, _)| k.clone())
            .collect();
        keys.sort();
        if !keys.is_empty() || map.values().all(Value::is_boolean) {
            return keys;
        }
    }

    let arr = v
        .get("data")
        .and_then(|d| {
            d.as_array()
                .or_else(|| d.get("tasks").and_then(Value::as_array))
                .or_else(|| d.get("list").and_then(Value::as_array))
        })
        .or_else(|| v.get("tasks").and_then(Value::as_array))
        .or_else(|| v.as_array());
    let Some(items) = arr else {
        return Vec::new();
    };
    let mut eligible = Vec::new();
    for item in items {
        let Some(id) = pick_id_any(
            item,
            &["key", "taskId", "task_id", "taskCode", "code", "id"],
        ) else {
            continue;
        };
        let claimed = pick_bool_any(item, &["claimed", "rewarded", "isClaimed"]).unwrap_or(false);
        if claimed {
            continue;
        }
        let status = pick_str_any(item, &["status", "state"])
            .unwrap_or_default()
            .to_ascii_lowercase();
        let can_complete = pick_bool_any(
            item,
            &["canComplete", "can_complete", "claimable", "canClaim"],
        )
        .unwrap_or(matches!(
            status.as_str(),
            "claimable" | "can_claim" | "completable" | "ready" | "available" | "unclaimed"
        ));
        if can_complete {
            eligible.push(id);
        }
    }
    eligible
}

// ── 3. Raccoon 商汤小浣熊（每日登录积分 / 积分余额同步）────────────────────────

async fn execute_raccoon_action(
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
    secrets: Option<&dyn SecretStore>,
) -> ActionExecutionOutcome {
    let mut creds = raccoon::RaccoonCredentials::parse(raw_key);
    if creds.access_token.trim().is_empty() && creds.refresh_token.is_none() {
        return ActionExecutionOutcome::auth_expired("小浣熊 access_token 为空");
    }
    let origin = origin_from_base_url(&provider.base_url, raccoon::ORIGIN);
    let scope = format!("raccoon:{}", provider.id);
    let client = outbound::http_client_for_account(&scope);

    // 调用 resolve_access_token 在过期前自动经 refresh_token 刷新 JWT
    match raccoon::resolve_access_token(&client, &scope, raw_key, Some(&provider.id), secrets).await
    {
        Ok(fresh_tok) => {
            creds.access_token = fresh_tok;
        }
        Err(err) => {
            return if err.kind == crate::error::UpstreamKind::Auth {
                ActionExecutionOutcome::auth_expired(err.message)
            } else {
                ActionExecutionOutcome::error(err.message)
            };
        }
    }

    let build_req = |method: reqwest::Method, url: &str| {
        let mut req = client.request(method, url).timeout(DAILY_HTTP_TIMEOUT);
        for (k, v) in raccoon::build_headers(&creds) {
            req = req.header(k, v);
        }
        req
    };

    match action_id {
        "daily_checkin" | "login_points" => {
            // 1) 查询每日积分状态（GET /api/web/office/v3/setting_info -> data.daily_point_claim）
            let mut daily_claim_note: Option<String> = None;
            let mut daily_claim_done = false;
            let mut daily_claim_claimable = false;
            let setting_url = format!("{origin}/api/web/office/v3/setting_info");
            if let Ok(s_resp) = build_req(reqwest::Method::GET, &setting_url).send().await {
                let s_code = s_resp.status().as_u16();
                let s_text = s_resp.text().await.unwrap_or_default();
                if s_code == 401 || s_code == 403 {
                    return ActionExecutionOutcome::auth_expired(format!(
                        "小浣熊登录态失效（HTTP {s_code}）"
                    ));
                }
                if (200..300).contains(&s_code) {
                    let s_val: Value = serde_json::from_str(&s_text).unwrap_or(Value::Null);
                    if let Some(claim) = s_val
                        .pointer("/data/daily_point_claim")
                        .or_else(|| s_val.get("daily_point_claim"))
                        .filter(|v| v.is_object())
                    {
                        let status = pick_str_any(claim, &["status"])
                            .unwrap_or_default()
                            .to_ascii_lowercase();
                        let pts = pick_f64_any(claim, &["points"]).unwrap_or(0.0);
                        if status == "claimed" {
                            daily_claim_done = true;
                            daily_claim_note = Some(if pts > 0.0 {
                                format!("每日 {} 积分已领取", format_compact_num(pts))
                            } else {
                                "每日积分已领取".to_string()
                            });
                        } else if status == "claimable" {
                            daily_claim_claimable = true;
                            daily_claim_note = Some(if pts > 0.0 {
                                format!("每日 {} 积分待网页滑块领取", format_compact_num(pts))
                            } else {
                                "每日积分待网页滑块领取".to_string()
                            });
                        }
                    }
                }
            }

            // 2) 调用桌面端登录积分发放（POST /api/web/desktop/v1/login/points/grant）
            let url = format!("{origin}/api/web/desktop/v1/login/points/grant");
            let resp = match build_req(reqwest::Method::POST, &url)
                .header("Content-Type", "application/json")
                .json(&json!({}))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    return ActionExecutionOutcome::error(format!("小浣熊每日登录领积分异常：{e}"))
                }
            };
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "小浣熊登录态失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!(
                    "小浣熊登录领积分接口返回 HTTP {code}"
                ));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let mut outcome = parse_raccoon_login_points(&val);
            if outcome.status == "already_done" && daily_claim_claimable {
                // 严禁在 daily_point_claim.status == "claimable" 时伪造“今日已签到”！
                return ActionExecutionOutcome::skipped(
                    "小浣熊每日 +300 积分签到需滑动验证码，请点击手动完成",
                );
            }
            if let Some(note) = daily_claim_note {
                if !outcome.summary.contains(&note) {
                    outcome.summary = format!("{}（{note}）", outcome.summary);
                }
            } else if daily_claim_done && outcome.status == "already_done" {
                outcome.summary = "今日小浣熊登录与每日积分已领取".to_string();
            }
            outcome
        }
        "credits_sync" | "quota_sync" => {
            let points_url = format!("{origin}/api/web/points/v1/balance");
            let resp = match build_req(reqwest::Method::GET, &points_url).send().await {
                Ok(r) => r,
                Err(e) => {
                    return ActionExecutionOutcome::error(format!("小浣熊积分查询网络异常：{e}"))
                }
            };
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "小浣熊积分接口鉴权失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("小浣熊积分接口返回 HTTP {code}"));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let Some(bal) = parse_raccoon_points_balance(&val) else {
                return ActionExecutionOutcome::skipped(
                    "小浣熊 /points/v1/balance 未含可用积分字段",
                );
            };

            // 可选补充近一条账单摘要（不影响余额同步主结果）
            let bills_url =
                format!("{origin}/api/web/points/v1/bills?paging.limit=5&paging.offset=0");
            let bill_note = match build_req(reqwest::Method::GET, &bills_url).send().await {
                Ok(r) if r.status().is_success() => {
                    let b_text = r.text().await.unwrap_or_default();
                    let b_val: Value = serde_json::from_str(&b_text).unwrap_or(Value::Null);
                    b_val
                        .pointer("/data/items")
                        .and_then(Value::as_array)
                        .filter(|items| !items.is_empty())
                        .map(|items| format!("近 {} 条流水", items.len()))
                }
                _ => None,
            };
            let summary = match bill_note {
                Some(note) => format!("小浣熊积分已同步（{bal} · {note}）"),
                None => format!("小浣熊积分已同步（{bal}）"),
            };
            ActionExecutionOutcome::done(summary, None, Some(bal))
        }
        _ => ActionExecutionOutcome::skipped("未知小浣熊每日动作"),
    }
}

pub fn parse_raccoon_points_balance(v: &Value) -> Option<String> {
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let avail = pick_f64_any(
        data,
        &[
            "available_points",
            "availablePoints",
            "total_points",
            "totalPoints",
            "balance",
            "points",
        ],
    );
    let daily = pick_f64_any(data, &["daily_points", "dailyPoints"]);
    match (avail, daily) {
        (Some(a), Some(d)) if d > 0.0 && (a - d).abs() > 1e-6 => Some(format!(
            "可用 {} 积分（每日 {}）",
            format_compact_num(a),
            format_compact_num(d)
        )),
        (Some(a), _) => Some(format!("{} 积分", format_compact_num(a))),
        (None, Some(d)) => Some(format!("每日 {} 积分", format_compact_num(d))),
        (None, None) => None,
    }
}

pub fn parse_raccoon_login_points(v: &Value) -> ActionExecutionOutcome {
    if !v.is_object() {
        return ActionExecutionOutcome::error(
            "小浣熊登录领积分返回非 JSON 响应（可能被网关/WAF 拦截）",
        );
    }
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let msg = pick_str_any(v, &["message", "msg"])
        .or_else(|| pick_str_any(data, &["message", "msg"]))
        .unwrap_or_default();
    let balance = parse_raccoon_points_balance(v);
    let already = pick_bool_any(
        data,
        &[
            "already_granted",
            "alreadyGranted",
            "already_claimed",
            "alreadyClaimed",
        ],
    ) == Some(true)
        || pick_bool_any(data, &["granted", "awarded"]) == Some(false)
        || msg.contains("已领取")
        || msg.contains("重复")
        || msg.to_ascii_lowercase().contains("already");
    if already {
        return ActionExecutionOutcome::already_done("今日小浣熊登录积分已领取", balance);
    }
    if let Some(c) = pick_i64_any(v, &["code", "errCode", "error_code"]) {
        if c != 0 && c != 200 {
            if c == 401 || c == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "小浣熊登录领积分鉴权失效（code {c}）"
                ));
            }
            return ActionExecutionOutcome::error(format!(
                "小浣熊登录领积分返回业务码 {c}{}",
                if msg.is_empty() {
                    String::new()
                } else {
                    format!(": {msg}")
                }
            ));
        }
    }
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        return ActionExecutionOutcome::error(format!(
            "小浣熊登录领积分返回失败（success=false{}）",
            if msg.is_empty() {
                String::new()
            } else {
                format!(": {msg}")
            }
        ));
    }
    let popup_pts = data
        .get("popup")
        .and_then(|p| pick_f64_any(p, &["points", "reward_points", "credit", "amount"]))
        .filter(|&n| n > 0.0)
        .map(|n| format!("+{} 积分", format_compact_num(n)));
    let reward = popup_pts.or_else(|| extract_reward_text(v));
    let summary = match &reward {
        Some(r) => format!("每日登录领积分成功（{r}）"),
        None => "每日登录领积分成功".to_string(),
    };
    ActionExecutionOutcome::done(summary, reward, balance)
}

// ── 4. QuWork 微服（月度/每日福利与积分同步）──────────────────────────────────

async fn execute_quwork_action(
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
) -> ActionExecutionOutcome {
    let creds = quwork::QuworkCredentials::parse(raw_key);
    let tok = creds
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| creds.llm_key.trim());
    if tok.is_empty() {
        return ActionExecutionOutcome::auth_expired("QuWork 令牌为空");
    }

    let fallback_origin = origin_from_base_url(&provider.base_url, "https://llm.quwork.cn");
    let origins: Vec<String> = if !is_local_mock_url(&provider.base_url)
        && fallback_origin.eq_ignore_ascii_case("https://llm.quwork.cn")
    {
        vec!["https://api.quwork.cn".to_string(), fallback_origin]
    } else {
        vec![fallback_origin]
    };
    let scope = format!("quwork:{}", provider.id);
    let client = outbound::http_client_for_account(&scope);
    let build_get = |url: &str| {
        client
            .get(url)
            .timeout(DAILY_HTTP_TIMEOUT)
            .header("Authorization", format!("Bearer {tok}"))
            .header("X-QurWork-Env", "prod")
            .header("X-QurWork-Version", quwork::QURWORK_VERSION)
            .header("Accept", "application/json")
    };
    let fetch_quwork_get = |path: &'static str| {
        let origins = origins.clone();
        async move {
            let mut last_resp: Option<(u16, String)> = None;
            let mut last_err: Option<String> = None;
            for orig in &origins {
                let url = format!("{orig}{path}");
                match build_get(&url).send().await {
                    Ok(r) => {
                        let code = r.status().as_u16();
                        let text = r.text().await.unwrap_or_default();
                        if (200..300).contains(&code) || code == 401 || code == 403 {
                            return Ok((code, text));
                        }
                        last_resp = Some((code, text));
                    }
                    Err(e) => {
                        last_err = Some(e.to_string());
                    }
                }
            }
            if let Some(resp) = last_resp {
                Ok(resp)
            } else {
                Err(last_err.unwrap_or_else(|| "request failed".to_string()))
            }
        }
    };

    match action_id {
        "monthly_gifts" | "daily_checkin" => {
            let self_bal = match fetch_quwork_get("/api/user/self").await {
                Ok((code, t)) if (200..300).contains(&code) => serde_json::from_str::<Value>(&t)
                    .ok()
                    .and_then(|v| parse_quwork_self_points(&v)),
                _ => None,
            };

            let (code, text) = match fetch_quwork_get("/api/user/benefit/monthly-gifts").await {
                Ok(pair) => pair,
                Err(e) => {
                    return ActionExecutionOutcome::skipped(format!(
                        "QuWork 福利接口暂不可达（不影响保活）：{e}"
                    ))
                }
            };
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "QuWork 福利接口鉴权失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                // 平滑处理非 200 / schema 差异，绝不触发保活故障或熔断
                return ActionExecutionOutcome::skipped(format!(
                    "QuWork 福利接口返回 HTTP {code}（已平滑忽略）"
                ));
            }
            let Ok(val) = serde_json::from_str::<Value>(&text) else {
                return ActionExecutionOutcome::skipped(
                    "QuWork 福利接口返回非 JSON 内容（已平滑忽略）",
                );
            };
            parse_quwork_monthly_gifts(&val, self_bal)
        }
        "credits_sync" | "quota_sync" => {
            let (code, text) = match fetch_quwork_get("/api/user/self").await {
                Ok(pair) => pair,
                Err(e) => {
                    return ActionExecutionOutcome::error(format!("QuWork 积分查询异常：{e}"))
                }
            };
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "QuWork 用户接口鉴权失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::skipped(format!(
                    "QuWork 用户接口返回 HTTP {code}（已平滑忽略）"
                ));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            match parse_quwork_self_points(&val) {
                Some(bal) => ActionExecutionOutcome::done(
                    format!("QuWork 积分已同步（{bal}）"),
                    None,
                    Some(bal),
                ),
                None => ActionExecutionOutcome::skipped("QuWork /api/user/self 未含积分字段"),
            }
        }
        _ => ActionExecutionOutcome::skipped("未知 QuWork 每日动作"),
    }
}

pub fn parse_quwork_self_points(v: &Value) -> Option<String> {
    let pts = v
        .pointer("/data/points_entitlement/total_points")
        .or_else(|| v.pointer("/data/pointsEntitlement/totalPoints"))
        .or_else(|| v.pointer("/points_entitlement/total_points"))
        .and_then(value_as_f64)
        .or_else(|| {
            let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
            pick_f64_any(data, &["total_points", "totalPoints", "points", "balance"])
        })?;
    Some(format!("{} 积分", format_compact_num(pts)))
}

pub fn parse_quwork_monthly_gifts(
    v: &Value,
    balance_text: Option<String>,
) -> ActionExecutionOutcome {
    if !v.is_object() && !v.is_array() {
        return ActionExecutionOutcome::skipped("QuWork 福利接口返回非有效 JSON（已平滑忽略）");
    }
    if v.is_object() {
        if pick_bool_any(v, &["success", "ok"]) == Some(false) {
            let msg = pick_str_any(v, &["message", "msg", "error"]).unwrap_or_default();
            return ActionExecutionOutcome::skipped(if msg.is_empty() {
                "QuWork 福利接口返回失败状态（已平滑忽略）".to_string()
            } else {
                format!("QuWork 福利接口返回失败（已平滑忽略）：{msg}")
            });
        }
        if let Some(biz) = pick_id_any(v, &["code", "errCode", "error_code"]) {
            let t = biz.trim();
            if !t.is_empty() && !matches!(t, "0" | "000000" | "200") {
                let msg = pick_str_any(v, &["message", "msg"]).unwrap_or_default();
                return ActionExecutionOutcome::skipped(format!(
                    "QuWork 福利接口返回业务码 {t}{}",
                    if msg.is_empty() {
                        "（已平滑忽略）".to_string()
                    } else {
                        format!("（已平滑忽略）：{msg}")
                    }
                ));
            }
        }
        if v.get("error")
            .is_some_and(|e| !e.is_null() && e.as_bool() != Some(false))
        {
            return ActionExecutionOutcome::skipped("QuWork 福利接口返回错误对象（已平滑忽略）");
        }
    }
    let data = v.get("data").unwrap_or(v);
    if let Some(arr) = data
        .as_array()
        .or_else(|| data.get("gifts").and_then(Value::as_array))
        .or_else(|| data.get("list").and_then(Value::as_array))
    {
        let claimed = arr
            .iter()
            .filter(|g| {
                pick_bool_any(g, &["claimed", "received", "is_claimed"]).unwrap_or(false)
                    || pick_str_any(g, &["status"]).is_some_and(|s| {
                        matches!(
                            s.to_ascii_lowercase().as_str(),
                            "claimed" | "received" | "granted"
                        )
                    })
            })
            .count();
        let total = arr.len();
        return ActionExecutionOutcome::already_done(
            format!("月度福利已同步（已领 {claimed}/{total}）"),
            balance_text,
        );
    }
    if let Some(bal) = parse_quwork_self_points(v).or(balance_text) {
        return ActionExecutionOutcome::already_done(
            format!("月度福利状态已核对（{bal}）"),
            Some(bal),
        );
    }
    ActionExecutionOutcome::skipped("QuWork 福利接口未含有效月度福利字段（已平滑忽略）")
}

// ── 5. Trae 字节 IDE（成长积分签到 / 额度余额同步）────────────────────────────

/// 按 `sha256("trae-checkin\0{base}\0{uid}" [+"\0retry\0{gen}"])` 确定性派生每号 16 位纯数字 `x-device-id`。
pub fn trae_checkin_device_id(base: &str, uid: &str, generation: u32) -> String {
    let seed = if generation > 0 {
        format!("trae-checkin\0{base}\0{uid}\0retry\0{generation}")
    } else {
        format!("trae-checkin\0{base}\0{uid}")
    };
    let digest = Sha256::digest(seed.as_bytes());
    let value = u64::from_be_bytes(digest[..8].try_into().expect("8 bytes"));
    let id = 1_000_000_000_000_000u64 + (value % 9_000_000_000_000_000u64);
    id.to_string()
}

fn trae_checkin_headers(token: &str, device_id: &str, uid: &str) -> Vec<(String, String)> {
    let trace_hex: String = Uuid::new_v4().simple().to_string();
    let sess_digest = Sha256::digest(format!("sess:{uid}").as_bytes());
    let session_id: String = sess_digest.iter().map(|b| format!("{b:02x}")).collect();
    let market_digest = Sha256::digest(format!("market:{uid}").as_bytes());
    let mut m = [0u8; 16];
    m.copy_from_slice(&market_digest[..16]);
    m[6] = (m[6] & 0x0f) | 0x40;
    m[8] = (m[8] & 0x3f) | 0x80;
    let mhex: String = m.iter().map(|b| format!("{b:02x}")).collect();
    let market_uid = format!(
        "{}-{}-{}-{}-{}",
        &mhex[0..8],
        &mhex[8..12],
        &mhex[12..16],
        &mhex[16..20],
        &mhex[20..32]
    );
    vec![
        ("Content-Type".into(), "application/json".into()),
        ("Accept".into(), "*/*".into()),
        ("Accept-Language".into(), "zh-CN".into()),
        ("User-Agent".into(), "VSCode 1.107.1 (TRAE SOLO CN)".into()),
        ("Authorization".into(), format!("Cloud-IDE-JWT {token}")),
        ("X-Market-Client-Id".into(), "VSCode 1.107.1".into()),
        ("X-Market-User-Id".into(), market_uid),
        ("X-User-Region".into(), "CN".into()),
        ("x-device-id".into(), device_id.to_string()),
        ("X-Lgw-Req-Sdk-Type".into(), "3".into()),
        ("Package-Type".into(), "stable_cn".into()),
        ("X-Lscbd-Aid".into(), "787976".into()),
        ("X-Lscbd-Platform".into(), "windows".into()),
        ("App-Version".into(), trae::IDE_VERSION_CN.into()),
        ("X-Tt-Trace-Id".into(), format!("00-{trace_hex}-01")),
        ("Vscode-Sessionid".into(), session_id),
        ("X-Request-Id".into(), Uuid::new_v4().to_string()),
    ]
}

async fn execute_trae_action(
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
    secrets: Option<&dyn SecretStore>,
) -> ActionExecutionOutcome {
    let scope = format!("trae:{}", provider.id);
    let mut creds = match trae::TraeCredentials::parse_with_base_url(raw_key, &provider.base_url) {
        Ok(c) => c.with_pinned_machine_id(&scope),
        Err(e) => return ActionExecutionOutcome::auth_expired(format!("Trae 凭证解析失败：{e}")),
    };
    if creds.token.trim().is_empty() && creds.refresh_token.is_none() {
        return ActionExecutionOutcome::auth_expired("Trae token 为空");
    }

    let is_local_mock = is_local_mock_url(&provider.base_url);
    let is_intl = !is_local_mock
        && (!trae::is_cn_base_url(&provider.base_url) || creds.realm.eq_ignore_ascii_case("intl"));
    if is_intl {
        return match action_id {
            "credits_sync" | "quota_sync" => {
                ActionExecutionOutcome::skipped("Trae 国际版（trae.ai）暂不支持国内用量查询接口")
            }
            _ => ActionExecutionOutcome::skipped("Trae 国际版（trae.ai）暂不支持国内成长积分签到"),
        };
    }

    // 固定使用 `https://api.trae.cn`（本地模拟测试优先走 `127.0.0.1` / `localhost`）
    let base_host = mock_or_default_origin(&provider.base_url, "https://api.trae.cn");
    let client = outbound::http_client_for_account(&scope);

    // 签到/查额度前若 token 临期/已过期且具备 refresh_token，自动经 refresh_token_if_needed 刷新
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let token_expiring = creds.token.trim().is_empty()
        || trae::jwt_exp_unix(&creds.token)
            .is_some_and(|exp| exp <= now_secs + trae::TOKEN_REFRESH_MARGIN_SECS);
    if token_expiring && creds.refresh_token.is_some() {
        match trae::refresh_token_if_needed(
            &client,
            &provider.name,
            creds.clone(),
            Some(&provider.base_url),
            false,
            Some(&provider.id),
            secrets,
        )
        .await
        {
            Ok(refreshed) => {
                creds = refreshed.with_pinned_machine_id(&scope);
            }
            Err(err) => {
                return if err.kind == crate::error::UpstreamKind::Auth {
                    ActionExecutionOutcome::auth_expired(err.message)
                } else {
                    ActionExecutionOutcome::error(err.message)
                };
            }
        }
    }
    if creds.token.trim().is_empty() {
        return ActionExecutionOutcome::auth_expired("Trae token 为空");
    }

    let did_seed_base = if !creds.device_id.trim().is_empty() {
        creds.device_id.trim().to_string()
    } else if !creds.machine_id.trim().is_empty() {
        creds.machine_id.trim().to_string()
    } else {
        provider.id.clone()
    };
    let uid = creds
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(provider.id.as_str())
        .to_string();

    let send_post = |token: &str, path: &str, body: String, generation: u32| {
        let url = format!("{base_host}{path}");
        let did = trae_checkin_device_id(&did_seed_base, &uid, generation);
        let mut req = client.post(url).timeout(DAILY_HTTP_TIMEOUT).body(body);
        for (k, v) in trae_checkin_headers(token.trim(), &did, &uid) {
            req = req.header(k, v);
        }
        req
    };

    let send_post_with_401_retry = async |creds: &mut trae::TraeCredentials,
                                          path: &str,
                                          body: &str,
                                          generation: u32|
           -> std::result::Result<(u16, String), String> {
        for attempt in 0..2 {
            let resp = send_post(&creds.token, path, body.to_string(), generation)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let body_auth_1001 = (200..300).contains(&code)
                && serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| pick_i64_any(&v, &["code", "errCode"]))
                    == Some(1001);
            if (code == 401 || body_auth_1001) && attempt == 0 && creds.refresh_token.is_some() {
                if let Ok(refreshed) = trae::refresh_token_if_needed(
                    &client,
                    &provider.name,
                    creds.clone(),
                    Some(&provider.base_url),
                    true,
                    Some(&provider.id),
                    secrets,
                )
                .await
                {
                    *creds = refreshed.with_pinned_machine_id(&scope);
                    continue;
                }
            }
            return Ok((code, text));
        }
        Err("Trae 请求重试未完成".to_string())
    };

    match action_id {
        "checkin_credits" | "daily_checkin" => {
            let (code, text) = match send_post_with_401_retry(
                &mut creds,
                "/trae/api/v2/ug/checkin_credits/status",
                "{}",
                0,
            )
            .await
            {
                Ok(pair) => pair,
                Err(e) => {
                    return ActionExecutionOutcome::error(format!("Trae 签到状态网络异常：{e}"))
                }
            };
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "Trae 登录态失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("Trae 签到状态返回 HTTP {code}"));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let parsed = match evaluate_trae_checkin_status(&val) {
                Ok(p) => p,
                Err(outcome) => return outcome,
            };

            // 最多尝试 generation 0，遇上游 9074 换 generation 1 重试一次
            for gen in [0u32, 1u32] {
                if gen == 1 {
                    stagger_jittered().await;
                }
                let (c_code, c_text) = match send_post_with_401_retry(
                    &mut creds,
                    "/trae/api/v2/ug/checkin_credits/claim",
                    "{}",
                    gen,
                )
                .await
                {
                    Ok(pair) => pair,
                    Err(e) => {
                        return ActionExecutionOutcome::error(format!("Trae 执行签到网络异常：{e}"))
                    }
                };
                if c_code == 401 || c_code == 403 {
                    return ActionExecutionOutcome::auth_expired(format!(
                        "Trae 签到鉴权失效（HTTP {c_code}）"
                    ));
                }
                if !(200..300).contains(&c_code) {
                    return ActionExecutionOutcome::error(format!(
                        "Trae 执行签到返回 HTTP {c_code}"
                    ));
                }
                let c_val: Value = match serde_json::from_str::<Value>(&c_text) {
                    Ok(v) if v.is_object() => v,
                    _ => {
                        return ActionExecutionOutcome::error(
                            "Trae 签到返回非 JSON 响应（可能被网关/WAF 拦截）",
                        );
                    }
                };
                let biz_code = pick_i64_any(&c_val, &["code", "errCode", "error_code"]);
                if biz_code == Some(1005) {
                    return ActionExecutionOutcome::skipped(
                        "Trae 当前套餐周期签到次数已达上限 (1005)",
                    );
                }
                if biz_code == Some(9074) {
                    if gen == 0 {
                        continue;
                    }
                    let msg = pick_str_any(&c_val, &["message", "msg"])
                        .unwrap_or_else(|| "签到人数过多，请稍后再试".to_string());
                    return ActionExecutionOutcome::error(format!(
                        "Trae 签到返回 9074（已切换派生设备号重试）：{msg}"
                    ));
                }
                if let Some(err) = check_biz_envelope_error(&c_val, "Trae 签到") {
                    return err;
                }
                let reward = extract_reward_text(&c_val).or_else(|| {
                    parsed
                        .daily_credits
                        .filter(|&n| n > 0.0)
                        .map(|n| format!("+{} 积分", format_compact_num(n)))
                });
                let balance = parse_trae_checkin_status(&c_val)
                    .balance_text
                    .or(parsed.balance_text);
                let summary = match &reward {
                    Some(r) => format!("Trae 成长积分签到成功（{r}）"),
                    None => "Trae 成长积分签到成功".to_string(),
                };
                return ActionExecutionOutcome::done(summary, reward, balance);
            }
            ActionExecutionOutcome::error("Trae 签到重试未完成")
        }
        "credits_sync" | "quota_sync" => {
            let body = json!({ "require_usage": true, "req_source": 2 }).to_string();
            let (code, text) = match send_post_with_401_retry(
                &mut creds,
                "/trae/api/v2/pay/ide_user_ent_usage",
                &body,
                0,
            )
            .await
            {
                Ok(pair) => pair,
                Err(e) => {
                    return ActionExecutionOutcome::error(format!("Trae 额度同步网络异常：{e}"))
                }
            };
            if code == 401 || code == 403 {
                return ActionExecutionOutcome::auth_expired(format!(
                    "Trae 登录态失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("Trae 额度接口返回 HTTP {code}"));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if let Some(err_outcome) = check_trae_biz_error(&val, "额度接口") {
                return err_outcome;
            }
            match parse_trae_ent_usage(&val) {
                Some(bal) => ActionExecutionOutcome::done(
                    format!("Trae 额度已同步（{bal}）"),
                    None,
                    Some(bal),
                ),
                None => ActionExecutionOutcome::skipped("Trae ide_user_ent_usage 未含有效额度包"),
            }
        }
        _ => ActionExecutionOutcome::skipped("未知 Trae 每日动作"),
    }
}

fn check_trae_biz_error(v: &Value, endpoint_label: &str) -> Option<ActionExecutionOutcome> {
    if !v.is_object() {
        return Some(ActionExecutionOutcome::error(format!(
            "Trae {endpoint_label}返回非 JSON 响应"
        )));
    }
    let biz_code = pick_i64_any(v, &["code", "errCode"])?;
    if biz_code == 0 {
        return None;
    }
    if biz_code == 1001 || biz_code == 401 {
        return Some(ActionExecutionOutcome::auth_expired(format!(
            "Trae 登录态失效（业务码 {biz_code}）"
        )));
    }
    let msg = pick_str_any(v, &["message", "msg"]).unwrap_or_default();
    Some(ActionExecutionOutcome::error(format!(
        "Trae {endpoint_label}返回业务码 {biz_code}{}",
        if msg.is_empty() {
            String::new()
        } else {
            format!(": {msg}")
        }
    )))
}

pub fn evaluate_trae_checkin_status(
    v: &Value,
) -> std::result::Result<ParsedTraeCheckinStatus, ActionExecutionOutcome> {
    if let Some(err_outcome) = check_trae_biz_error(v, "签到状态") {
        return Err(err_outcome);
    }
    let parsed = parse_trae_checkin_status(v);
    if parsed.disabled {
        return Err(ActionExecutionOutcome::skipped(
            "Trae 成长积分签到活动未启用",
        ));
    }
    if parsed.checked_in.is_none() {
        return Err(ActionExecutionOutcome::skipped(
            "Trae 签到状态响应缺少有效签到字段",
        ));
    }
    if !parsed.can_checkin {
        let summary = match parsed.streak_days {
            Some(d) if d > 0 => format!("Trae 今日已签到（连签 {d} 天）"),
            _ => "Trae 今日已签到".to_string(),
        };
        return Err(ActionExecutionOutcome::already_done(
            summary,
            parsed.balance_text,
        ));
    }
    Ok(parsed)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedTraeCheckinStatus {
    pub can_checkin: bool,
    pub checked_in: Option<bool>,
    pub biz_code: Option<i64>,
    pub disabled: bool,
    pub streak_days: Option<i64>,
    pub daily_credits: Option<f64>,
    pub balance_text: Option<String>,
}

pub fn parse_trae_checkin_status(v: &Value) -> ParsedTraeCheckinStatus {
    let biz_code = pick_i64_any(v, &["code", "errCode"]);
    let has_nonzero_code = biz_code.is_some_and(|c| c != 0);
    let data_opt = v
        .get("data")
        .or_else(|| v.get("Result"))
        .filter(|d| d.is_object())
        .or_else(|| v.is_object().then_some(v));
    if has_nonzero_code || data_opt.is_none() {
        return ParsedTraeCheckinStatus {
            can_checkin: false,
            checked_in: None,
            biz_code,
            disabled: false,
            streak_days: None,
            daily_credits: None,
            balance_text: None,
        };
    }
    let data = data_opt.expect("data object");
    let disabled = pick_bool_any(data, &["enable", "enabled"]) == Some(false);
    let explicit_can = pick_bool_any(data, &["can_checkin", "canCheckin", "can_sign_in"]);
    let explicit_checked = pick_bool_any(data, &["checked_in", "checkedIn", "today_checked_in"]);
    let checked_in = explicit_checked.or_else(|| explicit_can.map(|c| !c));
    let can_checkin = explicit_can.unwrap_or_else(|| explicit_checked == Some(false));
    let streak_days = pick_i64_any(
        data,
        &["continuous_days", "streak_days", "streakDays", "streak"],
    );
    let daily_credits = pick_f64_any(data, &["credits", "daily_credits", "dailyCredits"]);
    let balance_text = pick_f64_any(
        data,
        &[
            "total_credits",
            "totalCredits",
            "balance",
            "current_credits",
            "points",
        ],
    )
    .or_else(|| {
        // 若响应没有 total_credits，且没有 checked_in 字段时保留 credits 兼容
        if data.get("checked_in").is_none() {
            daily_credits
        } else {
            None
        }
    })
    .map(|n| format!("{} 积分", format_compact_num(n)));

    ParsedTraeCheckinStatus {
        can_checkin,
        checked_in,
        biz_code,
        disabled,
        streak_days,
        daily_credits,
        balance_text,
    }
}

/// 解析 Trae `POST /trae/api/v2/pay/ide_user_ent_usage` 的 `user_entitlement_pack_list[]`（含 credits / fast / slow / extra）。
pub fn parse_trae_ent_usage(v: &Value) -> Option<String> {
    let pack_list = v
        .get("user_entitlement_pack_list")
        .or_else(|| v.pointer("/data/user_entitlement_pack_list"))
        .or_else(|| v.pointer("/Result/user_entitlement_pack_list"))
        .and_then(Value::as_array)?;
    if pack_list.is_empty() {
        return None;
    }

    let mut total_rem = 0.0f64;
    let mut total_limit = 0.0f64;
    let mut breakdown: Vec<String> = Vec::new();
    let mut saw_any = false;

    for item in pack_list {
        let Some(base) = item.get("entitlement_base_info").and_then(Value::as_object) else {
            continue;
        };
        let Some(quota) = base.get("quota").and_then(Value::as_object) else {
            continue;
        };
        let usage = item.get("usage").and_then(Value::as_object);

        let credits_limit = quota
            .get("credits_limit")
            .and_then(value_as_f64)
            .unwrap_or(0.0);
        let fast_limit = quota
            .get("premium_model_fast_request_limit")
            .or_else(|| quota.get("fast_request_limit"))
            .and_then(value_as_f64)
            .unwrap_or(0.0);
        let extra_limit = quota
            .get("extra_quota")
            .or_else(|| quota.get("extra_fast_request_limit"))
            .and_then(value_as_f64)
            .unwrap_or(0.0);

        if credits_limit > 0.0 {
            saw_any = true;
            let used = usage
                .and_then(|u| u.get("credits_amount"))
                .and_then(value_as_f64)
                .unwrap_or(0.0);
            let rem = (credits_limit - used).max(0.0);
            total_rem += rem;
            total_limit += credits_limit;
            let label = base
                .get("display_desc")
                .and_then(Value::as_str)
                .or_else(|| item.get("display_desc").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("积分包");
            breakdown.push(format!("{label} {}", format_compact_num(rem)));
        } else if fast_limit > 0.0 || extra_limit > 0.0 {
            saw_any = true;
            let fast_used = usage
                .and_then(|u| {
                    u.get("premium_model_fast_amount")
                        .or_else(|| u.get("fast_request_used"))
                })
                .and_then(value_as_f64)
                .unwrap_or(0.0);
            let extra_used = usage
                .and_then(|u| u.get("extra_used").or_else(|| u.get("extra_fast_amount")))
                .and_then(value_as_f64)
                .unwrap_or(0.0);
            let rem = (fast_limit - fast_used).max(0.0) + (extra_limit - extra_used).max(0.0);
            total_rem += rem;
            total_limit += fast_limit + extra_limit;
            if fast_limit > 0.0 {
                breakdown.push(format!(
                    "Fast {}/{}",
                    format_compact_num((fast_limit - fast_used).max(0.0)),
                    format_compact_num(fast_limit)
                ));
            }
            if extra_limit > 0.0 {
                breakdown.push(format!(
                    "Extra {}",
                    format_compact_num((extra_limit - extra_used).max(0.0))
                ));
            }
        }
    }

    if !saw_any {
        return None;
    }
    if total_rem <= 0.0 {
        Some(format!(
            "0 / {} 积分（已耗尽）",
            format_compact_num(total_limit)
        ))
    } else if breakdown.len() > 1 {
        Some(format!(
            "剩余 {} / {} 积分（{}）",
            format_compact_num(total_rem),
            format_compact_num(total_limit),
            breakdown.join(" / ")
        ))
    } else {
        Some(format!(
            "剩余 {} / {} 积分",
            format_compact_num(total_rem),
            format_compact_num(total_limit)
        ))
    }
}

// ── 6. 豆包 Doubao（只读额度同步 / 双层安全每日签到）──────────────────────────

/// 构造与 `doubao.rs` 统一指纹体系完全一致的豆包浏览器查询串（含可选 `msToken` 与固定机器码）。
pub fn doubao_browser_query(scope: &str, cookie: &str) -> String {
    doubao::build_browser_query(Some(scope), cookie)
}

async fn execute_doubao_action(
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
    secrets: Option<&dyn SecretStore>,
) -> ActionExecutionOutcome {
    if raw_key.trim().is_empty() {
        return ActionExecutionOutcome::auth_expired("豆包 Cookie 为空");
    }
    let origin = origin_from_base_url(&provider.base_url, doubao::DEFAULT_ORIGIN);
    let scope = format!("doubao:{}", provider.id);
    let client = outbound::http_client_for_account(&scope);
    let mut current_cookie = raw_key.to_string();

    let absorb_headers = |cookie_buf: &mut String, hdrs: &reqwest::header::HeaderMap| {
        if let Some(sec) = secrets {
            if crate::provider::absorb_and_persist_set_cookies(sec, &provider.id, cookie_buf, hdrs)
            {
                if let Ok(Some(fresh)) =
                    sec.get(&aetherhub_store::keys::key_provider_secret(&provider.id))
                {
                    let fresh_str = fresh.expose().trim();
                    if !fresh_str.is_empty() {
                        *cookie_buf = fresh_str.to_string();
                        return;
                    }
                }
            }
        }
        let mut set_cookies: Vec<String> = hdrs
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|hv| hv.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if let Some(ms_token) = hdrs
            .get("x-ms-token")
            .and_then(|hv| hv.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('\r') && !s.contains('\n'))
        {
            set_cookies.push(format!("msToken={ms_token}"));
        }
        if let Some(merged) = crate::provider::merge_cookie_header(cookie_buf, &set_cookies) {
            *cookie_buf = merged;
        }
    };

    let build_post = |url: &str, cookie: &str| {
        let base_hdrs = doubao::build_headers(cookie);
        let mut req = client
            .post(url)
            .timeout(DAILY_HTTP_TIMEOUT)
            .header("Content-Type", "application/json")
            .header("Accept-Language", "zh-CN,zh;q=0.9");
        for (k, v) in &base_hdrs {
            if k.eq_ignore_ascii_case("accept") {
                req = req.header("Accept", "application/json");
            } else if !k.eq_ignore_ascii_case("accept-language") {
                req = req.header(k.as_str(), v.as_str());
            }
        }
        req
    };

    let build_get = |url: &str, cookie: &str| {
        let base_hdrs = doubao::build_headers(cookie);
        let mut req = client
            .get(url)
            .timeout(DAILY_HTTP_TIMEOUT)
            .header("Accept", "text/html,application/xhtml+xml,*/*;q=0.8")
            .header("Accept-Language", "zh-CN,zh;q=0.9");
        for (k, v) in &base_hdrs {
            if !k.eq_ignore_ascii_case("accept")
                && !k.eq_ignore_ascii_case("accept-language")
                && !k.eq_ignore_ascii_case("content-type")
            {
                req = req.header(k.as_str(), v.as_str());
            }
        }
        req
    };

    match action_id {
        "credits_sync" | "quota_sync" => {
            let attempts = [
                (
                    0usize,
                    "/alice/commerce/sale/subscription/quota/summary/",
                    json!({ "product_line": "membership" }),
                ),
                (
                    0usize,
                    "/alice/commerce/sale/subscription/quota/summary/",
                    json!({}),
                ),
                (
                    1usize,
                    "/alice/membership/get_user_quota_summary",
                    json!({ "product_line": "membership" }),
                ),
                (
                    1usize,
                    "/alice/membership/get_user_quota_summary",
                    json!({}),
                ),
            ];

            let mut last_http = 0u16;
            let mut last_err: Option<String> = None;
            let mut skip_endpoint: Option<usize> = None;
            for (ep_idx, path, body) in attempts {
                if skip_endpoint == Some(ep_idx) {
                    continue;
                }
                let qs = doubao::build_browser_query(Some(&scope), &current_cookie);
                let url = format!("{origin}{path}?{qs}");
                let resp = match build_post(&url, &current_cookie).json(&body).send().await {
                    Ok(r) => r,
                    Err(e) => {
                        last_err = Some(format!("豆包额度同步网络异常：{e}"));
                        skip_endpoint = Some(ep_idx);
                        continue;
                    }
                };
                absorb_headers(&mut current_cookie, resp.headers());
                let code = resp.status().as_u16();
                last_http = code;
                let text = resp.text().await.unwrap_or_default();
                if code == 401 || code == 403 {
                    return ActionExecutionOutcome::auth_expired(format!(
                        "豆包登录态失效（HTTP {code}）"
                    ));
                }
                if code == 404 {
                    skip_endpoint = Some(ep_idx);
                    continue;
                }
                if !(200..300).contains(&code) {
                    last_err = Some(format!("豆包额度接口返回 HTTP {code}"));
                    skip_endpoint = Some(ep_idx);
                    continue;
                }
                if let Some(err) = doubao::classify_doubao_error(&provider.name, code, &text) {
                    if err.kind == crate::error::UpstreamKind::Auth {
                        return ActionExecutionOutcome::auth_expired(err.message);
                    }
                    last_err = Some(err.message);
                    continue;
                }
                let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                if let Some(bal) = parse_doubao_quota_summary(&val) {
                    return ActionExecutionOutcome::done(
                        format!("豆包额度已同步（{bal}）"),
                        None,
                        Some(bal),
                    );
                }
                // 首次 `{"product_line":"membership"}` 窗口为空时自动用 `{}` 或回退端点重试
            }
            if let Some(err) = last_err {
                ActionExecutionOutcome::error(err)
            } else if last_http == 404 {
                ActionExecutionOutcome::error("豆包额度接口返回 HTTP 404")
            } else {
                ActionExecutionOutcome::skipped("豆包额度接口未返回可解析的窗口余额")
            }
        }
        "daily_checkin" | "checkin_status" => {
            // ── Layer 1：安全每日登录活跃刷新（GET /chat/ + POST /samantha/user/preference/get）──
            let home_url = format!("{origin}/chat/");
            if let Ok(home_resp) = build_get(&home_url, &current_cookie).send().await {
                absorb_headers(&mut current_cookie, home_resp.headers());
            }

            let pref_qs = doubao::build_browser_query(Some(&scope), &current_cookie);
            let pref_url = format!("{origin}/samantha/user/preference/get?{pref_qs}");
            let pref_resp = match build_post(&pref_url, &current_cookie)
                .json(&json!({}))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    return ActionExecutionOutcome::error(format!("豆包登录活跃探针网络异常：{e}"))
                }
            };
            absorb_headers(&mut current_cookie, pref_resp.headers());
            let p_code = pref_resp.status().as_u16();
            let p_text = pref_resp.text().await.unwrap_or_default();
            if p_code == 401 || p_code == 403 {
                return ActionExecutionOutcome::auth_expired("登录态已失效，请重新扫码");
            }
            if !(200..300).contains(&p_code) {
                return ActionExecutionOutcome::error(format!(
                    "豆包登录活跃接口返回 HTTP {p_code}"
                ));
            }
            let p_val: Value = match serde_json::from_str::<Value>(&p_text) {
                Ok(v) if v.is_object() => v,
                _ => {
                    return ActionExecutionOutcome::error(
                        "豆包登录活跃接口返回非 JSON 响应（可能被网关/WAF 拦截）",
                    );
                }
            };
            let p_biz = pick_i64_any(&p_val, &["code", "errCode", "status_code"]);
            if p_biz == Some(710012001) {
                return ActionExecutionOutcome::auth_expired("登录态已失效，请重新扫码");
            }
            if let Some(err) = doubao::classify_doubao_error(&provider.name, p_code, &p_text) {
                if err.kind == crate::error::UpstreamKind::Auth {
                    return ActionExecutionOutcome::auth_expired("登录态已失效，请重新扫码");
                }
                return ActionExecutionOutcome::error(err.message);
            }
            if let Some(err) = check_biz_envelope_error(&p_val, "豆包登录活跃接口") {
                return err;
            }
            if let Some(c) = pick_i64_any(&p_val, &["status_code"]) {
                if c != 0 && c != 200 {
                    let msg = pick_str_any(&p_val, &["message", "msg"]).unwrap_or_default();
                    return ActionExecutionOutcome::error(format!(
                        "豆包登录活跃接口返回业务码 {c}{}",
                        if msg.is_empty() {
                            String::new()
                        } else {
                            format!(": {msg}")
                        }
                    ));
                }
            }

            // ── Layer 2：活动签到状态只读巡检（严禁网页端 POST /alice/ug/campaign/landing/checkin！）──
            let launch_qs = doubao::build_browser_query(Some(&scope), &current_cookie);
            let launch_url = format!("{origin}/alice/user/launch?{launch_qs}");
            let mut group_code = "pc_incentive_task_mvp_v3".to_string();
            if let Ok(launch_resp) = build_post(&launch_url, &current_cookie)
                .json(&json!({}))
                .send()
                .await
            {
                absorb_headers(&mut current_cookie, launch_resp.headers());
                if launch_resp.status().is_success() {
                    let l_text = launch_resp.text().await.unwrap_or_default();
                    let l_val: Value = serde_json::from_str(&l_text).unwrap_or(Value::Null);
                    if let Some(found) = l_val
                        .pointer("/data/ug_campaign_info/campaign_group_code")
                        .or_else(|| l_val.pointer("/data/ug_campaign/campaign_group_code"))
                        .or_else(|| l_val.pointer("/data/ug_campaign"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        group_code = found.to_string();
                    }
                }
            }

            let detail_paths = [
                "/alice/ug/campaign/landing/v3/detail",
                "/alice/ug/campaign/v3/detail/",
                "/alice/ug/campaign/list/",
            ];
            let mut parsed_status: Option<ParsedDoubaoCheckinStatus> = None;
            for d_path in detail_paths {
                let d_qs = doubao::build_browser_query(Some(&scope), &current_cookie);
                let d_url = format!("{origin}{d_path}?{d_qs}");
                let Ok(resp) = build_post(&d_url, &current_cookie)
                    .json(&json!({ "campaign_group_code": group_code }))
                    .send()
                    .await
                else {
                    continue;
                };
                absorb_headers(&mut current_cookie, resp.headers());
                let code = resp.status().as_u16();
                if code == 404 || !(200..300).contains(&code) {
                    continue;
                }
                let text = resp.text().await.unwrap_or_default();
                let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                if let Some(st) = parse_doubao_checkin_status(&val) {
                    parsed_status = Some(st);
                    break;
                }
            }

            if let Some(st) = parsed_status {
                if st.checked_in_today {
                    let mut extra_parts: Vec<String> = Vec::new();
                    if let Some(d) = st.continuous_days.filter(|&d| d > 0) {
                        extra_parts.push(format!("连签 {d} 天"));
                    }
                    if let Some(r) = st.reward_amount.filter(|&r| r > 0.0) {
                        extra_parts.push(format!("+{} 积分", format_compact_num(r)));
                    }
                    let summary = if extra_parts.is_empty() {
                        "今日已签到（登录活跃已刷新，活动奖励已领取）".to_string()
                    } else {
                        format!(
                            "今日已签到（登录活跃已刷新，活动奖励已领取 · {}）",
                            extra_parts.join(" · ")
                        )
                    };
                    // 严禁在未返回新余额时覆盖账本里的 credits_after
                    return ActionExecutionOutcome::already_done(summary, None);
                }
            }

            // Layer-1 登录活跃刷新已成功；明确告知活动打卡需在豆包桌面端完成，绝不触发 710010702 烧资格
            ActionExecutionOutcome::done(
                "已完成每日登录活跃刷新；活动页打卡需在豆包桌面端完成（网页端直调会触发 710010702 锁资格）",
                None,
                None,
            )
        }
        _ => ActionExecutionOutcome::skipped("未知豆包每日动作"),
    }
}

fn parse_formatted_amount(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let lower = trimmed.to_ascii_lowercase();
            let mult = if trimmed.contains('万') || lower.ends_with('w') {
                10_000.0
            } else if lower.ends_with('k') {
                1_000.0
            } else {
                1.0
            };
            let cleaned: String = trimmed
                .chars()
                .filter(|c| c.is_ascii_digit() || matches!(c, '.' | '-'))
                .collect();
            cleaned
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())
                .map(|n| n * mult)
        }
        _ => None,
    }
}

fn doubao_window_label(
    window_type: Option<i64>,
    group_name: Option<&str>,
    section_key: &str,
) -> String {
    match window_type {
        Some(1) => "5h".to_string(),
        Some(2) => "周".to_string(),
        Some(3) => "活动".to_string(),
        Some(4) => "套餐".to_string(),
        _ => {
            if let Some(g) = group_name.filter(|s| !s.is_empty()) {
                g.to_string()
            } else if section_key.contains("incentive") {
                "活动".to_string()
            } else if section_key.contains("enterprise") {
                "企业".to_string()
            } else {
                "套餐".to_string()
            }
        }
    }
}

/// 解析豆包 `/alice/membership/get_user_quota_summary` 及 `/alice/commerce/sale/subscription/quota/summary/` 只读额度摘要。
pub fn parse_doubao_quota_summary(v: &Value) -> Option<String> {
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let mut is_unlimited = false;
    let mut saw_any_exhausted_flag = false;
    let mut all_exhausted_flags_true = true;

    let mut total_remaining = 0.0f64;
    let mut has_numeric_remaining = false;
    let mut single_total: Option<f64> = None;
    let mut breakdown: Vec<String> = Vec::new();
    let mut pct_parts: Vec<String> = Vec::new();
    // 去重 `membership_window_limit_section` 与 `window_limit_section` 之间的重复窗口，避免积分双计
    let mut seen_membership_wt: HashSet<(i64, String)> = HashSet::new();
    let mut seen_membership_exact: HashSet<(String, i64, i64)> = HashSet::new();

    for section_key in [
        "membership_window_limit_section",
        "window_limit_section",
        "incentive_quota_section",
        "enterprise_window_limit_section",
    ] {
        let Some(section) = data.get(section_key).filter(|s| s.is_object()) else {
            continue;
        };
        if section.get("unlimited").and_then(Value::as_bool) == Some(true) {
            is_unlimited = true;
        }
        if let Some(ex) = section.get("usage_exhausted").and_then(Value::as_bool) {
            saw_any_exhausted_flag = true;
            if !ex {
                all_exhausted_flags_true = false;
            }
        }
        let Some(groups) = section.get("window_limit_groups").and_then(Value::as_array) else {
            continue;
        };
        for grp in groups {
            let group_name = grp
                .get("feature_group_name")
                .or_else(|| grp.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(limits) = grp.get("window_limits").and_then(Value::as_array) else {
                continue;
            };
            for lim in limits {
                if lim.get("unlimited").and_then(Value::as_bool) == Some(true) {
                    is_unlimited = true;
                    continue;
                }
                let wt = pick_i64_any(lim, &["window_type", "windowType"]);
                let label = doubao_window_label(wt, group_name, section_key);
                let rem_direct = lim
                    .get("remaining_quota")
                    .or_else(|| lim.get("remaining_amount"))
                    .and_then(parse_formatted_amount);
                let total = lim
                    .get("total_quota")
                    .or_else(|| lim.get("total_amount"))
                    .and_then(parse_formatted_amount);
                let used = lim
                    .get("used_quota")
                    .or_else(|| lim.get("used_amount"))
                    .and_then(parse_formatted_amount);
                let used_pct = lim.get("used_percent").and_then(parse_formatted_amount);
                let lim_exhausted =
                    lim.get("usage_exhausted").and_then(Value::as_bool) == Some(true);

                let rem_opt = rem_direct.or_else(|| match (total, used) {
                    (Some(t), Some(u)) if t > 0.0 => Some((t - u).max(0.0)),
                    (Some(_), None) if lim_exhausted => Some(0.0),
                    (Some(t), None) if t > 0.0 => Some(t),
                    _ => None,
                });

                let rem_key = rem_opt.map(|r| (r * 100.0).round() as i64).unwrap_or(-1);
                let tot_key = total.map(|t| (t * 100.0).round() as i64).unwrap_or(-1);
                if section_key == "membership_window_limit_section" {
                    if let Some(wt_val) = wt {
                        seen_membership_wt.insert((wt_val, label.clone()));
                    }
                    seen_membership_exact.insert((label.clone(), rem_key, tot_key));
                } else if section_key == "window_limit_section" {
                    let dup_wt = wt.is_some_and(|wt_val| {
                        seen_membership_wt.contains(&(wt_val, label.clone()))
                    });
                    let dup_exact =
                        seen_membership_exact.contains(&(label.clone(), rem_key, tot_key));
                    if dup_wt || dup_exact {
                        continue;
                    }
                }

                if let Some(rem) = rem_opt {
                    has_numeric_remaining = true;
                    total_remaining += rem;
                    if breakdown.is_empty() && total.is_some() {
                        single_total = total;
                    } else {
                        single_total = None;
                    }
                    breakdown.push(format!("{label} {}", format_grouped_num(rem)));
                } else if lim_exhausted {
                    has_numeric_remaining = true;
                    breakdown.push(format!("{label} 0"));
                } else if let Some(p) = used_pct {
                    pct_parts.push(format!("{label} 已用 {p:.0}%"));
                }
            }
        }
    }

    // 解析 `data.quota_blance_usage[]`（上游实测拼写 `blance`）
    if let Some(rows) = data
        .get("quota_blance_usage")
        .or_else(|| data.get("quota_balance_usage"))
        .and_then(Value::as_array)
    {
        if !has_numeric_remaining {
            for row in rows {
                let title = pick_str_any(row, &["title", "name"]).unwrap_or_else(|| "额度".into());
                let rem_direct = row
                    .get("remaining_amount")
                    .or_else(|| row.get("remaining_quota"))
                    .and_then(parse_formatted_amount);
                let total = row
                    .get("total_amount")
                    .or_else(|| row.get("total_quota"))
                    .and_then(parse_formatted_amount);
                let used = row
                    .get("used_amount")
                    .or_else(|| row.get("used_quota"))
                    .and_then(parse_formatted_amount);
                let rem_opt = rem_direct.or_else(|| match (total, used) {
                    (Some(t), Some(u)) if t > 0.0 => Some((t - u).max(0.0)),
                    _ => None,
                });
                if let Some(rem) = rem_opt {
                    has_numeric_remaining = true;
                    total_remaining += rem;
                    breakdown.push(format!("{title} {}", format_grouped_num(rem)));
                }
            }
        }
    }

    // 回退顶层 `quota_remaining_amount` / `remaining_credits`
    if !has_numeric_remaining {
        if let Some(rem) = data
            .get("quota_remaining_amount")
            .or_else(|| data.get("remaining_credits"))
            .or_else(|| data.get("remaining_quota"))
            .and_then(parse_formatted_amount)
        {
            has_numeric_remaining = true;
            total_remaining = rem.max(0.0);
        }
    }

    if is_unlimited {
        return Some("无限额度".to_string());
    }
    if has_numeric_remaining {
        if total_remaining <= 0.0 {
            return Some("0 积分（已耗尽）".to_string());
        }
        if breakdown.len() > 1 {
            return Some(format!(
                "剩余 {} 积分（{}）",
                format_grouped_num(total_remaining),
                breakdown.join(" / ")
            ));
        }
        if let Some(tot) = single_total.filter(|&t| t > 0.0) {
            return Some(format!(
                "剩余 {} / {} 积分",
                format_grouped_num(total_remaining),
                format_grouped_num(tot)
            ));
        }
        return Some(format!("剩余 {} 积分", format_grouped_num(total_remaining)));
    }
    if saw_any_exhausted_flag && all_exhausted_flags_true {
        return Some("0 积分（已耗尽）".to_string());
    }
    if !pct_parts.is_empty() {
        return Some(pct_parts.join(" · "));
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedDoubaoCheckinStatus {
    pub checked_in_today: bool,
    pub continuous_days: Option<i64>,
    pub reward_amount: Option<f64>,
}

fn extract_doubao_checkin_node(
    obj: &serde_json::Map<String, Value>,
) -> Option<ParsedDoubaoCheckinStatus> {
    let sub = obj
        .get("campaign_task_data")
        .and_then(Value::as_object)
        .or_else(|| obj.get("daily_checkin").and_then(Value::as_object));
    if let Some(node) = sub {
        let checked = node
            .get("checked_in_today")
            .and_then(Value::as_bool)
            .or_else(|| obj.get("checked_in_today").and_then(Value::as_bool));
        if let Some(checked_in_today) = checked {
            let days = node
                .get("continuous_days")
                .or_else(|| node.get("streak_days"))
                .or_else(|| node.get("checkin_days"))
                .and_then(parse_formatted_amount)
                .map(|n| n.round() as i64);
            let reward_amount = node
                .get("reward")
                .and_then(|r| {
                    r.get("reward_amount")
                        .or_else(|| r.get("amount"))
                        .and_then(parse_formatted_amount)
                })
                .or_else(|| node.get("reward_amount").and_then(parse_formatted_amount));
            return Some(ParsedDoubaoCheckinStatus {
                checked_in_today,
                continuous_days: days,
                reward_amount,
            });
        }
    }
    None
}

fn find_doubao_daily_checkin(v: &Value, depth: usize) -> Option<ParsedDoubaoCheckinStatus> {
    if depth > 14 {
        return None;
    }
    match v {
        Value::Object(map) => {
            if let Some(found) = extract_doubao_checkin_node(map) {
                return Some(found);
            }
            for child in map.values() {
                if let Some(found) = find_doubao_daily_checkin(child, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr.iter().take(200) {
                if let Some(found) = find_doubao_daily_checkin(child, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

/// 解析豆包 `/alice/ug/campaign/landing/v3/detail` 与 `/alice/ug/campaign/v3/detail` 中的签到状态节点。
pub fn parse_doubao_checkin_status(v: &Value) -> Option<ParsedDoubaoCheckinStatus> {
    let data = v.get("data").unwrap_or(v);
    find_doubao_daily_checkin(data, 0)
}

// ── 7. 华为云 CodeArts（积分包余额同步 / 每日登录领积分）────────────────────────

fn build_codearts_snap_headers(
    method: &str,
    url: &str,
    raw_key: &str,
    body: &[u8],
) -> Vec<(String, String)> {
    let creds = codearts::CodeArtsCredentials::parse(raw_key);
    let mut base = vec![
        ("Agent-Type".into(), "PromptCenter".into()),
        ("X-Language".into(), "zh-cn".into()),
        ("Accept".into(), "application/json".into()),
    ];
    if !body.is_empty() {
        base.push(("Content-Type".into(), "application/json".into()));
    }
    if let Some(ref at) = creds.auth_token {
        base.push(("x-auth-token".into(), at.clone()));
    }
    if let (Some(ak), Some(sk)) = (creds.access_key.as_deref(), creds.secret_key.as_deref()) {
        let signed = codearts::sign_sdk_hmac_sha256(
            method,
            url,
            &base,
            body,
            ak,
            sk,
            creds.security_token.as_deref(),
            None,
        );
        base.extend(signed);
    } else if let Some(ref at) = creds.auth_token {
        base.push(("Authorization".into(), format!("Bearer {at}")));
    }
    base
}

async fn execute_codearts_action(
    provider: &KeyProvider,
    raw_key: &str,
    action_id: &str,
    secrets: Option<&dyn SecretStore>,
) -> ActionExecutionOutcome {
    let mut effective_key = raw_key.to_string();
    let initial_creds = codearts::CodeArtsCredentials::parse(&effective_key);
    if !initial_creds.has_usable_auth() && !initial_creds.can_refresh() {
        return ActionExecutionOutcome::auth_expired("CodeArts 缺少可用的 AK/SK/STS 或 auth_token");
    }

    // 预刷新临期 STS 令牌（如持有 DPoP / OAuth 刷新材料）
    if let Some(sec) = secrets {
        if initial_creds.can_refresh() {
            if let Ok(Some(fresh)) = codearts::refresh_if_due(
                &provider.id,
                &effective_key,
                &provider.base_url,
                sec,
                300,
                false,
            )
            .await
            {
                effective_key = fresh;
            }
        }
    }
    let creds = codearts::CodeArtsCredentials::parse(&effective_key);
    if !creds.has_usable_auth() {
        return ActionExecutionOutcome::auth_expired("CodeArts 缺少可用的 AK/SK/STS 或 auth_token");
    }

    let base = codearts::origin_root(&provider.base_url);
    let scope = format!("codearts:{}", provider.id);
    let client = outbound::http_client_for_account(&scope);

    let send_signed_with_retry = async |effective_key: &mut String,
                                        method: reqwest::Method,
                                        url: &str,
                                        body_str: Option<&str>|
           -> std::result::Result<(u16, String), String> {
        for attempt in 0..2 {
            let bytes = body_str.unwrap_or("").as_bytes();
            let headers = build_codearts_snap_headers(method.as_str(), url, effective_key, bytes);
            let mut req = client
                .request(method.clone(), url)
                .timeout(DAILY_HTTP_TIMEOUT);
            for (k, v) in headers {
                req = req.header(k, v);
            }
            if let Some(b) = body_str {
                req = req.body(b.to_string());
            }
            let resp = req.send().await.map_err(|e| e.to_string())?;
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let is_auth = codearts::classify_codearts_error(&provider.name, code, &text)
                .map_or(matches!(code, 401 | 403), |e| {
                    e.kind == crate::error::UpstreamKind::Auth
                });
            if is_auth && attempt == 0 {
                if let Some(sec) = secrets {
                    if codearts::CodeArtsCredentials::parse(effective_key).can_refresh() {
                        if let Ok(Some(fresh)) = codearts::refresh_if_due(
                            &provider.id,
                            effective_key,
                            &provider.base_url,
                            sec,
                            300,
                            true,
                        )
                        .await
                        {
                            *effective_key = fresh;
                            continue;
                        }
                    }
                }
            }
            return Ok((code, text));
        }
        Err("CodeArts 请求重试未完成".to_string())
    };

    match action_id {
        "credits_sync" | "quota_sync" => {
            let url = format!("{base}/snap-manager/v1/statistics/plugin");
            let (code, text) =
                match send_signed_with_retry(&mut effective_key, reqwest::Method::GET, &url, None)
                    .await
                {
                    Ok(pair) => pair,
                    Err(e) => {
                        return ActionExecutionOutcome::error(format!(
                            "CodeArts 积分同步网络异常：{e}"
                        ))
                    }
                };
            if code == 401
                || code == 403
                || codearts::classify_codearts_error(&provider.name, code, &text)
                    .is_some_and(|e| e.kind == crate::error::UpstreamKind::Auth)
            {
                return ActionExecutionOutcome::auth_expired(format!(
                    "CodeArts 鉴权失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("CodeArts 积分接口返回 HTTP {code}"));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            match parse_codearts_plugin_statistics(&val) {
                Some(bal) => ActionExecutionOutcome::done(
                    format!("CodeArts 积分已同步（{bal}）"),
                    None,
                    Some(bal),
                ),
                None => ActionExecutionOutcome::skipped(
                    "CodeArts /snap-manager/v1/statistics/plugin 未含积分包指标",
                ),
            }
        }
        "daily_checkin" => {
            // 先核查 package.is_credit_package：Token 计费账号跳过积分包签到，缺失字段时兼容放行
            let stats_url = format!("{base}/snap-manager/v1/statistics/plugin");
            if let Ok((s_code, s_text)) =
                send_signed_with_retry(&mut effective_key, reqwest::Method::GET, &stats_url, None)
                    .await
            {
                if (200..300).contains(&s_code) {
                    if let Ok(s_val) = serde_json::from_str::<Value>(&s_text) {
                        let is_credit_pkg = s_val
                            .pointer("/data/package/is_credit_package")
                            .or_else(|| s_val.pointer("/data/package/isCreditPackage"))
                            .or_else(|| s_val.pointer("/package/is_credit_package"))
                            .or_else(|| s_val.pointer("/package/isCreditPackage"))
                            .or_else(|| s_val.pointer("/data/is_credit_package"))
                            .or_else(|| s_val.pointer("/data/isCreditPackage"))
                            .or_else(|| s_val.get("is_credit_package"))
                            .or_else(|| s_val.get("isCreditPackage"))
                            .and_then(Value::as_bool);
                        if is_credit_pkg == Some(false) {
                            return ActionExecutionOutcome::skipped(
                                "CodeArts 当前为 Token 计费套餐，不适用积分包每日签到",
                            );
                        }
                    }
                }
            }

            let delivery_url = format!("{base}/v1/ops/delivery?channel=IDE");
            let (code, text) = match send_signed_with_retry(
                &mut effective_key,
                reqwest::Method::GET,
                &delivery_url,
                None,
            )
            .await
            {
                Ok(pair) => pair,
                Err(e) => {
                    return ActionExecutionOutcome::error(format!("CodeArts 活动列表网络异常：{e}"))
                }
            };
            if code == 401
                || code == 403
                || codearts::classify_codearts_error(&provider.name, code, &text)
                    .is_some_and(|e| e.kind == crate::error::UpstreamKind::Auth)
            {
                return ActionExecutionOutcome::auth_expired(format!(
                    "CodeArts 鉴权失效（HTTP {code}）"
                ));
            }
            if !(200..300).contains(&code) {
                return ActionExecutionOutcome::error(format!("CodeArts 活动接口返回 HTTP {code}"));
            }
            let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let activities = parse_codearts_ops_activities(&val);
            let Some(daily) = activities
                .iter()
                .find(|a| a.activity_type.eq_ignore_ascii_case("USER_LOGIN"))
            else {
                return ActionExecutionOutcome::skipped("未找到 CodeArts 每日登录积分活动");
            };

            if !daily.claimable {
                let st = daily.status.to_ascii_uppercase();
                if matches!(st.as_str(), "CLAIMED" | "CONFIRMED" | "CONSUMED") {
                    return ActionExecutionOutcome::already_done("CodeArts 今日已签到领取", None);
                }
                return ActionExecutionOutcome::skipped(format!(
                    "CodeArts 每日活动当前不可领取（status={}）",
                    daily.status
                ));
            }
            if daily.campaign_id.is_empty() {
                return ActionExecutionOutcome::error("CodeArts 每日活动缺少 campaignId");
            }

            let claim_url = format!("{base}/v1/ops/claim");
            let claim_body =
                json!({ "campaignId": daily.campaign_id, "channel": "IDE" }).to_string();
            let (c_code, c_text) = match send_signed_with_retry(
                &mut effective_key,
                reqwest::Method::POST,
                &claim_url,
                Some(&claim_body),
            )
            .await
            {
                Ok(pair) => pair,
                Err(e) => {
                    return ActionExecutionOutcome::error(format!("CodeArts 领奖请求网络异常：{e}"))
                }
            };
            if c_code == 401
                || c_code == 403
                || codearts::classify_codearts_error(&provider.name, c_code, &c_text)
                    .is_some_and(|e| e.kind == crate::error::UpstreamKind::Auth)
            {
                return ActionExecutionOutcome::auth_expired(format!(
                    "CodeArts 领奖鉴权失效（HTTP {c_code}）"
                ));
            }
            if !(200..300).contains(&c_code) {
                return ActionExecutionOutcome::error(format!(
                    "CodeArts 领奖接口返回 HTTP {c_code}"
                ));
            }
            let c_val: Value = match serde_json::from_str::<Value>(&c_text) {
                Ok(v) if v.is_object() => v,
                _ => {
                    return ActionExecutionOutcome::error(
                        "CodeArts 领奖接口返回非 JSON 响应（可能被网关/WAF 拦截）",
                    );
                }
            };
            if let Some(err) = check_biz_envelope_error(&c_val, "CodeArts 领奖") {
                return err;
            }

            let c_data = c_val
                .get("data")
                .filter(|d| d.is_object())
                .unwrap_or(&c_val);
            let claim_id = pick_id_any(
                c_data,
                &["id", "recordId", "record_id", "claimId", "claim_id"],
            )
            .or_else(|| {
                pick_id_any(
                    &c_val,
                    &["id", "recordId", "record_id", "claimId", "claim_id"],
                )
            });
            let got = pick_f64_any(
                c_data,
                &[
                    "benefitAmount",
                    "credit",
                    "credits",
                    "creditAmount",
                    "amount",
                ],
            )
            .filter(|&n| n > 0.0)
            .unwrap_or(daily.amount);

            // 仅在 claim 返回有效记录 id（或本地 mock 返回成功奖励）时触发两步流 `POST /v1/ops/confirm`
            let should_confirm =
                claim_id.is_some() || (is_local_mock_url(&provider.base_url) && got > 0.0);
            if should_confirm {
                let confirm_url = format!("{base}/v1/ops/confirm");
                let confirm_body = match claim_id {
                    Some(ref id) => {
                        json!({ "campaignId": daily.campaign_id, "id": id }).to_string()
                    }
                    None => json!({ "campaignId": daily.campaign_id }).to_string(),
                };
                let _ = send_signed_with_retry(
                    &mut effective_key,
                    reqwest::Method::POST,
                    &confirm_url,
                    Some(&confirm_body),
                )
                .await;
            }

            let reward = (got > 0.0).then(|| format!("+{} 积分", format_compact_num(got)));
            let summary = match &reward {
                Some(r) => format!("CodeArts 每日签到领奖成功（{r}）"),
                None => "CodeArts 每日签到领奖成功".to_string(),
            };
            ActionExecutionOutcome::done(summary, reward, None)
        }
        _ => ActionExecutionOutcome::skipped("未知 CodeArts 每日动作"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedCodeArtsActivity {
    pub campaign_id: String,
    pub activity_type: String,
    pub claimable: bool,
    pub status: String,
    pub amount: f64,
}

pub fn parse_codearts_ops_activities(v: &Value) -> Vec<ParsedCodeArtsActivity> {
    let items = v
        .pointer("/data/items")
        .and_then(Value::as_array)
        .or_else(|| v.get("items").and_then(Value::as_array))
        .or_else(|| v.get("data").and_then(Value::as_array));
    let Some(arr) = items else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let campaign_id =
            pick_id_any(item, &["campaignId", "campaign_id", "id"]).unwrap_or_default();
        let activity_type = pick_str_any(item, &["type"]).unwrap_or_default();
        let claimable = pick_bool_any(item, &["claimable"]).unwrap_or(false);
        let status = pick_str_any(item, &["status"]).unwrap_or_default();
        let amount = ["benefitAmount", "amount", "creditAmount"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(value_as_f64))
            .unwrap_or(0.0);
        out.push(ParsedCodeArtsActivity {
            campaign_id,
            activity_type,
            claimable,
            status,
            amount,
        });
    }
    out
}

/// 解析 CodeArts `GET /snap-manager/v1/statistics/plugin` 积分包指标。
pub fn parse_codearts_plugin_statistics(v: &Value) -> Option<String> {
    if let Some(code) = v.get("code").and_then(Value::as_i64) {
        if code != 0 && code != 200 {
            return None;
        }
    }
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let metrics = data.get("metrics").and_then(Value::as_array)?;

    let mut total_remain: Option<f64> = None;
    let mut total_amount: Option<f64> = None;
    let mut sum_remain = 0.0f64;
    let mut sum_amount = 0.0f64;
    let mut saw_metric = false;

    for item in metrics {
        let Some(name) = pick_str_any(item, &["name"]) else {
            continue;
        };
        if !matches!(
            name.as_str(),
            "usageTotalPackageCredit"
                | "usageBasicPackageCredit"
                | "usageOnDemandPackageCredit"
                | "usageBonusPackageCredit"
        ) {
            continue;
        }
        saw_metric = true;
        let amount = pick_f64_any(item, &["package_credit_amount"]).unwrap_or(0.0);
        let used = pick_f64_any(item, &["package_credit_used"]).unwrap_or(0.0);
        let remain = pick_f64_any(item, &["package_credit_remain"])
            .unwrap_or_else(|| (amount - used).max(0.0));
        if name == "usageTotalPackageCredit" {
            total_remain = Some(remain.max(0.0));
            total_amount = Some(amount.max(0.0));
        } else {
            sum_remain += remain.max(0.0);
            sum_amount += amount.max(0.0);
        }
    }

    if !saw_metric {
        return None;
    }
    let rem = total_remain.unwrap_or(sum_remain);
    let tot = total_amount.unwrap_or(sum_amount);
    if rem <= 0.0 {
        if tot > 0.0 {
            Some(format!("0 / {} 积分（已耗尽）", format_compact_num(tot)))
        } else {
            Some("0 积分（已耗尽）".to_string())
        }
    } else if tot > 0.0 {
        Some(format!(
            "剩余 {} / {} 积分",
            format_compact_num(rem),
            format_compact_num(tot)
        ))
    } else {
        Some(format!("剩余 {} 积分", format_compact_num(rem)))
    }
}

// ── 通用 JSON 提取辅助函数 ────────────────────────────────────────────────────

fn value_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn is_ok_json_envelope(v: &Value) -> bool {
    if !v.is_object() {
        return false;
    }
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    if let Some(c) = pick_i64_any(v, &["code", "errCode", "error_code"]) {
        if c != 0 && c != 200 {
            return false;
        }
    } else if let Some(code_str) = pick_str_any(v, &["code", "errCode", "error_code"]) {
        if !matches!(code_str.to_ascii_lowercase().as_str(), "ok" | "success") {
            return false;
        }
    }
    true
}

fn check_biz_envelope_error(v: &Value, context: &str) -> Option<ActionExecutionOutcome> {
    if !v.is_object() {
        return Some(ActionExecutionOutcome::error(format!(
            "{context}返回非 JSON 响应（可能被网关/WAF 拦截）"
        )));
    }
    let msg = pick_str_any(v, &["message", "msg", "error"]).unwrap_or_default();
    if let Some(c) = pick_i64_any(v, &["code", "errCode", "error_code"]) {
        if c != 0 && c != 200 {
            let low = msg.to_ascii_lowercase();
            if c == 401 || c == 403 || low.contains("unauth") || low.contains("expired") {
                return Some(ActionExecutionOutcome::auth_expired(format!(
                    "{context}鉴权失效（code {c}）"
                )));
            }
            return Some(ActionExecutionOutcome::error(format!(
                "{context}返回业务码 {c}{}",
                if msg.is_empty() {
                    String::new()
                } else {
                    format!(": {msg}")
                }
            )));
        }
    } else if let Some(code_str) = pick_str_any(v, &["code", "errCode", "error_code"]) {
        if !matches!(code_str.to_ascii_lowercase().as_str(), "ok" | "success") {
            let low = msg.to_ascii_lowercase();
            if low.contains("unauth") || low.contains("expired") {
                return Some(ActionExecutionOutcome::auth_expired(format!(
                    "{context}鉴权失效（{code_str}）"
                )));
            }
            return Some(ActionExecutionOutcome::error(format!(
                "{context}返回业务码 {code_str}{}",
                if msg.is_empty() {
                    String::new()
                } else {
                    format!(": {msg}")
                }
            )));
        }
    }
    if v.get("success").and_then(Value::as_bool) == Some(false) {
        let low = msg.to_ascii_lowercase();
        if low.contains("unauth") || low.contains("expired") {
            return Some(ActionExecutionOutcome::auth_expired(format!(
                "{context}鉴权失效"
            )));
        }
        return Some(ActionExecutionOutcome::error(format!(
            "{context}返回失败（success=false{}）",
            if msg.is_empty() {
                String::new()
            } else {
                format!(": {msg}")
            }
        )));
    }
    None
}

fn pick_f64_any(v: &Value, keys: &[&str]) -> Option<f64> {
    for &k in keys {
        if let Some(n) = v.get(k).and_then(value_as_f64) {
            return Some(n);
        }
    }
    None
}

fn pick_i64_any(v: &Value, keys: &[&str]) -> Option<i64> {
    for &k in keys {
        match v.get(k) {
            Some(Value::Number(n)) => {
                if let Some(i) = n.as_i64() {
                    return Some(i);
                }
            }
            Some(Value::String(s)) => {
                if let Ok(i) = s.trim().parse::<i64>() {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn pick_bool_any(v: &Value, keys: &[&str]) -> Option<bool> {
    for &k in keys {
        match v.get(k) {
            Some(Value::Bool(b)) => return Some(*b),
            Some(Value::Number(n)) => {
                if let Some(i) = n.as_i64() {
                    return Some(i != 0);
                }
            }
            _ => {}
        }
    }
    None
}

fn pick_str_any(v: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(s) = v.get(k).and_then(Value::as_str).map(str::trim) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn pick_id_any(v: &Value, keys: &[&str]) -> Option<String> {
    for &k in keys {
        match v.get(k) {
            Some(Value::String(s)) => {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
            Some(Value::Number(n)) => return Some(n.to_string()),
            _ => {}
        }
    }
    None
}

fn extract_reward_text(v: &Value) -> Option<String> {
    let data = v
        .get("data")
        .or_else(|| v.get("Result"))
        .filter(|d| d.is_object())
        .unwrap_or(v);
    let num = pick_f64_any(
        data,
        &[
            "credit",
            "credit_granted",
            "creditGranted",
            "credit_num",
            "creditNum",
            "rewardCredits",
            "reward_credits",
            "addCredits",
            "add_credits",
            "rewardPoints",
            "reward_points",
            "addPoints",
            "add_points",
            "benefitAmount",
            "creditAmount",
            "reward",
            "points",
            "credits",
            "amount",
            "delta",
        ],
    )
    .or_else(|| {
        data.get("popup")
            .and_then(|p| pick_f64_any(p, &["points", "credit", "credits", "amount"]))
    })?;
    if num > 0.0 {
        Some(format!("+{} 积分", format_compact_num(num)))
    } else {
        None
    }
}

fn format_compact_num(n: f64) -> String {
    if (n - n.round()).abs() < 1e-6 {
        format!("{}", n.round() as i64)
    } else {
        format!("{n:.2}")
    }
}

fn format_grouped_num(n: f64) -> String {
    if !n.is_finite() {
        return "0".to_string();
    }
    let neg = n < 0.0;
    let abs = n.abs();
    let is_int = (abs - abs.round()).abs() < 1e-6;
    let (int_part, frac_part) = if is_int {
        (format!("{}", abs.round() as u64), String::new())
    } else {
        let s = format!("{abs:.2}");
        match s.split_once('.') {
            Some((a, b)) => (a.to_string(), format!(".{b}")),
            None => (s, String::new()),
        }
    };
    let mut grouped = String::with_capacity(int_part.len() + int_part.len() / 3);
    let bytes = int_part.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(b as char);
    }
    if neg {
        format!("-{grouped}{frac_part}")
    } else {
        format!("{grouped}{frac_part}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_covers_all_verified_channels_and_subscriptions() {
        assert_eq!(daily_actions_for_platform("workbuddy").len(), 5);
        assert_eq!(daily_actions_for_platform("loomy").len(), 3);
        assert_eq!(daily_actions_for_platform("raccoon").len(), 2);
        assert_eq!(daily_actions_for_platform("quwork").len(), 2);
        assert_eq!(daily_actions_for_platform("trae").len(), 2);
        assert_eq!(daily_actions_for_platform("doubao").len(), 2);
        assert_eq!(daily_actions_for_platform("doubao")[1].id, "daily_checkin");
        assert_eq!(daily_actions_for_platform("codearts").len(), 2);
        assert_eq!(daily_actions_for_platform("kimicode").len(), 1);
        assert_eq!(daily_actions_for_platform("kimicode")[0].id, "credits_sync");
        assert_eq!(
            daily_actions_for_platform("kimicode")[0].kind,
            DailyTaskKind::QuotaSync
        );
        for pool in ["qwen-code", "iflow", "bailian-coding", "opencode-zen"] {
            assert_eq!(daily_actions_for_platform(pool).len(), 1);
            assert_eq!(daily_actions_for_platform(pool)[0].id, "credits_sync");
            assert_eq!(
                daily_actions_for_platform(pool)[0].kind,
                DailyTaskKind::QuotaSync
            );
        }
        assert_eq!(daily_actions_for_platform("qoder").len(), 2);
        assert_eq!(daily_actions_for_platform("zcode").len(), 1);
        assert_eq!(daily_actions_for_platform("zcode")[0].id, "credits_sync");
        for sub in ["cursor", "chatgpt", "antigravity", "claude", "kiro"] {
            let acts = daily_actions_for_platform(sub);
            assert_eq!(acts.len(), 1, "platform {sub} should register quota_sync");
            assert_eq!(acts[0].id, "quota_sync");
            assert_eq!(acts[0].kind, DailyTaskKind::QuotaSync);
        }
        assert!(daily_actions_for_platform("unknown-platform").is_empty());
    }

    #[test]
    fn daily_ledger_persists_and_prunes_older_than_7_days() {
        let db = Db::open_in_memory().unwrap();
        let mut ledger = BTreeMap::new();
        let make = |date: &str, id: &str, status: &str| DailyActionLedgerEntry {
            platform: "workbuddy".into(),
            account_id: id.into(),
            account_label: format!("wb-{id}"),
            action_id: "daily_checkin".into(),
            action_label: "每日签到".into(),
            last_date: date.into(),
            last_at: format!("{date}T09:00:00Z"),
            status: status.into(),
            summary: "ok".into(),
            reward_delta: Some("+50 积分".into()),
            balance_text: Some("300 积分".into()),
        };

        ledger.insert(
            ledger_key("workbuddy", "old", "daily_checkin"),
            make("2026-05-01", "old", "done"),
        );
        ledger.insert(
            ledger_key("workbuddy", "edge", "daily_checkin"),
            make("2026-05-04", "edge", "done"),
        );
        ledger.insert(
            ledger_key("workbuddy", "today", "daily_checkin"),
            make("2026-05-10", "today", "done"),
        );

        prune_ledger(&mut ledger, "2026-05-10", DAILY_LEDGER_RETENTION_DAYS);
        assert!(!ledger.contains_key(&ledger_key("workbuddy", "old", "daily_checkin")));
        assert!(ledger.contains_key(&ledger_key("workbuddy", "edge", "daily_checkin")));
        assert!(ledger.contains_key(&ledger_key("workbuddy", "today", "daily_checkin")));

        save_daily_ledger(&db, &ledger).unwrap();
        let loaded = load_daily_ledger(&db);
        assert_eq!(loaded.len(), 2);
        assert!(is_completed_today(
            loaded.get(&ledger_key("workbuddy", "today", "daily_checkin")),
            "2026-05-10"
        ));
        assert!(!is_completed_today(
            loaded.get(&ledger_key("workbuddy", "edge", "daily_checkin")),
            "2026-05-10"
        ));
    }

    #[test]
    fn deterministic_jitter_spreads_accounts_within_window() {
        let mut slots = HashSet::new();
        for i in 0..30 {
            let acc = format!("acc_{i}");
            let m = deterministic_target_minute("2026-05-10", "workbuddy", &acc, 8, 22);
            assert!(
                (8 * 60..22 * 60).contains(&m),
                "slot {m} must fall inside 08:00..22:00"
            );
            // 确定性：同输入必同输出
            assert_eq!(
                m,
                deterministic_target_minute("2026-05-10", "workbuddy", &acc, 8, 22)
            );
            assert!(!is_account_due_today(
                "2026-05-10",
                "workbuddy",
                &acc,
                7 * 60,
                8,
                22
            ));
            assert!(is_account_due_today(
                "2026-05-10",
                "workbuddy",
                &acc,
                m,
                8,
                22
            ));
            if m > 8 * 60 {
                assert!(!is_account_due_today(
                    "2026-05-10",
                    "workbuddy",
                    &acc,
                    m - 1,
                    8,
                    22
                ));
            }
            slots.insert(m);
        }
        // 30 个账号在 840 分钟窗口内应自然散开，绝不挤在同一分钟
        assert!(
            slots.len() >= 20,
            "expected spread slots, got {}",
            slots.len()
        );
    }

    #[test]
    fn daily_circuit_breaker_opens_at_5_and_auto_resets_next_day() {
        let cb = DailyCircuitBreaker::new();
        for i in 1..5 {
            assert!(!cb.record_failure("workbuddy", "2026-05-10", format!("err {i}")));
            assert!(!cb.is_open("workbuddy", "2026-05-10"));
        }
        assert!(cb.record_failure("workbuddy", "2026-05-10", "err 5"));
        assert!(cb.is_open("workbuddy", "2026-05-10"));
        // 隔离：其他渠道不受影响
        assert!(!cb.is_open("loomy", "2026-05-10"));
        // 次日自动重置
        assert!(!cb.is_open("workbuddy", "2026-05-11"));
        assert_eq!(cb.consecutive_failures("workbuddy", "2026-05-11"), 0);
    }

    #[test]
    fn strict_proxy_isolation_blocks_unbound_accounts() {
        let _guard = outbound::TEST_PROXY_MAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = outbound::strict_proxy_isolation_enabled();
        outbound::set_strict_proxy_isolation(true);
        outbound::set_account_proxy_map(BTreeMap::from([(
            "workbuddy:bound_acc".to_string(),
            "http://127.0.0.1:7890".to_string(),
        )]));

        assert!(outbound::has_bound_proxy_for_scope("workbuddy:bound_acc"));
        assert!(!outbound::has_bound_proxy_for_scope(
            "workbuddy:unbound_acc"
        ));

        outbound::set_strict_proxy_isolation(prev);
        outbound::set_account_proxy_map(BTreeMap::new());
    }

    #[test]
    fn parses_workbuddy_checkin_travel_growth_and_credits() {
        let st = parse_workbuddy_checkin_status(&json!({
            "code": 0,
            "data": { "checkedIn": true, "streakDays": 6, "availableCredits": 1250 }
        }));
        assert!(st.checked_in);
        assert_eq!(st.streak_days, Some(6));
        assert_eq!(st.balance_text.as_deref(), Some("1250 积分"));

        let claim = parse_workbuddy_checkin_claim(&json!({
            "code": 0,
            "data": { "rewardCredits": 100, "totalCredits": 1350 }
        }));
        assert_eq!(claim.status, "done");
        assert_eq!(claim.reward_delta.as_deref(), Some("+100 积分"));
        assert_eq!(claim.balance_text.as_deref(), Some("1350 积分"));

        let arrived = parse_workbuddy_travel_status(&json!({
            "data": { "status": "arrived", "recordId": 98765, "availableLocations": [{ "locationId": 3 }] }
        }));
        assert_eq!(arrived.state, "arrived");
        assert_eq!(arrived.record_id.as_deref(), Some("98765"));
        assert_eq!(arrived.location_id, Some(3));

        let idle = parse_workbuddy_travel_status(&json!({
            "data": { "status": "idle", "defaultLocationId": 2 }
        }));
        assert_eq!(idle.state, "idle");
        assert_eq!(idle.location_id, Some(2));

        let tasks = parse_workbuddy_growth_tasks(&json!({
            "data": {
                "tasks": [
                    { "taskCode": "t_free", "status": "available", "isFree": true },
                    { "taskCode": "t_done", "status": "claimable", "isFree": true },
                    { "taskCode": "t_paid", "status": "available", "needPay": true }
                ]
            }
        }));
        assert_eq!(tasks.len(), 3);
        assert!(tasks[0].can_accept && tasks[0].is_free);
        assert!(tasks[1].can_claim);
        assert!(!tasks[2].is_free);
    }

    #[test]
    fn parses_loomy_raccoon_quwork_and_trae_payloads() {
        let loomy_ok = parse_loomy_first_login(&json!({
            "code": 0,
            "data": { "awarded": true, "addPoints": 30, "totalPoints": 430 }
        }));
        assert_eq!(loomy_ok.status, "done");
        assert_eq!(loomy_ok.reward_delta.as_deref(), Some("+30 积分"));
        assert_eq!(loomy_ok.balance_text.as_deref(), Some("430 积分"));

        let loomy_dup = parse_loomy_first_login(&json!({
            "code": 0,
            "data": { "alreadyClaimed": true, "totalPoints": 430 }
        }));
        assert_eq!(loomy_dup.status, "already_done");

        let loomy_auth = parse_loomy_first_login(&json!({ "code": 100002, "msg": "expired" }));
        assert_eq!(loomy_auth.status, "auth_expired");

        let loomy_already = parse_loomy_first_login(&json!({
            "code": 0,
            "data": { "alreadyProcessed": true, "dailyQuota": 500, "dailyBalance": 320 }
        }));
        assert_eq!(loomy_already.status, "already_done");
        assert_eq!(
            loomy_already.balance_text.as_deref(),
            Some("剩余 320 / 500 积分")
        );

        let qoder_camps = parse_qoder_campaigns(&json!({
            "campaigns": [
                { "campaignId": "c1", "actionType": "CLAIM_BENEFIT", "claimStatus": "CLAIMABLE", "benefit": { "amount": 100 } },
                { "campaignId": "c2", "actionType": "CLAIM_BENEFIT", "claimStatus": "CLAIMED", "benefit": { "amount": 100 } }
            ]
        }));
        assert_eq!(qoder_camps.len(), 2);
        assert_eq!(qoder_camps[0].campaign_id, "c1");
        assert_eq!(qoder_camps[0].claim_status, "CLAIMABLE");
        assert_eq!(qoder_camps[0].amount, 100.0);

        let qw = parse_quwork_self_points(&json!({
            "data": { "points_entitlement": { "total_points": 2400 } }
        }));
        assert_eq!(qw.as_deref(), Some("2400 积分"));

        let tr = parse_trae_checkin_status(&json!({
            "data": { "can_checkin": true, "continuous_days": 4, "total_credits": 520 }
        }));
        assert!(tr.can_checkin);
        assert_eq!(tr.streak_days, Some(4));
        assert_eq!(tr.balance_text.as_deref(), Some("520 积分"));

        // Loomy onboarding tasks: boolean object map
        let loomy_map_tasks = parse_loomy_onboarding_tasks(&json!({
            "code": 0,
            "data": {
                "tasks": {
                    "first_message": true,
                    "pick_skill": false,
                    "generate_ppt": false
                }
            }
        }));
        assert_eq!(loomy_map_tasks, vec!["generate_ppt", "pick_skill"]);

        // Legacy array fallback still works
        let loomy_tasks = parse_loomy_onboarding_tasks(&json!({
            "data": {
                "tasks": [
                    { "taskId": "daily_1", "canComplete": true, "claimed": false },
                    { "taskId": "daily_2", "canComplete": true, "claimed": true }
                ]
            }
        }));
        assert_eq!(loomy_tasks, vec!["daily_1"]);

        let qw_gifts = parse_quwork_monthly_gifts(
            &json!({
                "data": {
                    "gifts": [
                        { "id": "g1", "claimed": true },
                        { "id": "g2", "claimed": false }
                    ]
                }
            }),
            Some("2400 积分".into()),
        );
        assert_eq!(qw_gifts.status, "already_done");
        assert_eq!(qw_gifts.balance_text.as_deref(), Some("2400 积分"));
    }

    #[tokio::test]
    async fn workbuddy_expired_token_returns_auth_expired_without_refreshing() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;

        let expired_payload = URL_SAFE_NO_PAD.encode(r#"{"uid":"u_exp","exp":1000}"#);
        let expired_jwt = format!("hdr.{expired_payload}.sig");
        let raw_json = json!({
            "accessToken": expired_jwt,
            "refreshToken": "rt_do_not_call",
            "uid": "u_exp",
            "realm": "cn"
        })
        .to_string();

        let provider = KeyProvider {
            id: "wb-exp-1".into(),
            name: "WorkBuddy-Expired".into(),
            website: None,
            base_url: "http://127.0.0.1:1".into(),
            api_format: aetherhub_store::key_providers::ApiFormat::Workbuddy,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let out = execute_workbuddy_action(&provider, &raw_json, "daily_checkin").await;
        assert_eq!(out.status, "auth_expired");
        assert!(out.summary.contains("防吊销"));
    }

    #[test]
    fn parses_verified_doubao_workbuddy_resource_loomy_and_raccoon_endpoints() {
        // 1. Doubao quota summary + read-only checkin status
        let db_quota = parse_doubao_quota_summary(&json!({
            "code": 0,
            "data": {
                "current_subscription": { "display": { "short_name": "标准套餐" } },
                "window_limit_section": {
                    "window_limit_groups": [{
                        "feature_group_name": "套餐积分",
                        "window_limits": [{
                            "window_type": 4,
                            "total_amount": "9,000",
                            "used_amount": "449"
                        }]
                    }]
                },
                "incentive_quota_section": {
                    "window_limit_groups": [{
                        "feature_group_name": "活动赠送额度",
                        "window_limits": [{
                            "window_type": 3,
                            "total_amount": "1,000",
                            "used_amount": "200"
                        }]
                    }]
                }
            }
        }));
        assert_eq!(
            db_quota.as_deref(),
            Some("剩余 9,351 积分（套餐 8,551 / 活动 800）")
        );

        let db_unlimited = parse_doubao_quota_summary(&json!({
            "code": 0,
            "data": {
                "membership_window_limit_section": {
                    "window_limit_groups": [{
                        "window_limits": [{ "window_type": 4, "unlimited": true }]
                    }]
                }
            }
        }));
        assert_eq!(db_unlimited.as_deref(), Some("无限额度"));

        let db_exhausted = parse_doubao_quota_summary(&json!({
            "code": 0,
            "data": {
                "window_limit_section": { "usage_exhausted": true }
            }
        }));
        assert_eq!(db_exhausted.as_deref(), Some("0 积分（已耗尽）"));

        let db_blance = parse_doubao_quota_summary(&json!({
            "code": 0,
            "data": {
                "quota_blance_usage": [{
                    "title": "赠送额度",
                    "total_amount": "1.5万",
                    "used_amount": "2k"
                }]
            }
        }));
        assert_eq!(db_blance.as_deref(), Some("剩余 13,000 积分"));

        let db_checkin = parse_doubao_checkin_status(&json!({
            "code": 0,
            "data": {
                "campaign_list": [{
                    "campaign_code": "daily_sign",
                    "campaign_task_data": {
                        "checked_in_today": true,
                        "continuous_days": 7,
                        "reward": { "reward_amount": 120 }
                    }
                }]
            }
        }))
        .unwrap();
        assert!(db_checkin.checked_in_today);
        assert_eq!(db_checkin.continuous_days, Some(7));
        assert_eq!(db_checkin.reward_amount, Some(120.0));

        // 2. WorkBuddy get-user-resource filters out cloud `point`, `resource_points`, AND expired packages; reads *Precise
        let wb_res = parse_workbuddy_user_resource_credits(&json!({
            "code": 0,
            "data": {
                "Response": {
                    "Data": {
                        "Accounts": [
                            {
                                "CapacityUnit": "point",
                                "SubProductCode": "cloud_resource_points",
                                "CycleCapacityRemain": 15000
                            },
                            {
                                "CapacityUnit": "credit",
                                "CapacityType": 1,
                                "CapacityRemain": 500,
                                "ExpiredTime": "2020-01-01 00:00:00"
                            },
                            {
                                "CapacityUnit": "credits",
                                "CycleCapacityRemain": 96,
                                "CycleCapacityRemainPrecise": "96.61"
                            },
                            {
                                "CapacityUnit": "credit",
                                "CapacityRemain": 100,
                                "CapacityRemainPrecise": "100.39"
                            }
                        ]
                    }
                }
            }
        }));
        assert_eq!(wb_res.as_deref(), Some("197 积分"));

        // WorkBuddy enterprise usage: credit is USED, remain = limitNum - credit
        let wb_ent = parse_workbuddy_enterprise_usage(&json!({
            "code": 0,
            "data": { "credit": 1234, "limitNum": 5000 }
        }));
        assert_eq!(wb_ent.as_deref(), Some("企业积分 剩余 3766 / 5000 积分"));

        // WorkBuddy streak + available tiers + singular credit extraction
        let wb_streak = parse_workbuddy_streak_detail(&json!({
            "code": 0,
            "data": {
                "streak": { "days": 14 },
                "redemption_status": {
                    "tier_7d_status": "redeemed",
                    "tier_14d_status": "available",
                    "tier_28d_status": "locked"
                }
            }
        }));
        assert_eq!(wb_streak.days, Some(14));
        assert_eq!(wb_streak.available_tiers, vec!["14d"]);
        assert_eq!(
            extract_reward_text(&json!({ "code": 0, "data": { "credit": 50 } })).as_deref(),
            Some("+50 积分")
        );

        // 3. Loomy points/records
        let loomy_bal = parse_loomy_points_balance(&json!({
            "code": 0,
            "data": { "availableBalance": 520, "dailyBalance": 80 }
        }));
        assert_eq!(loomy_bal.as_deref(), Some("可用 520 积分（当日 80）"));

        // 4. Raccoon points/v1/balance + login/points/grant with data.popup.points
        let rac_pts = parse_raccoon_points_balance(&json!({
            "data": { "available_points": 320, "daily_points": 50 }
        }));
        assert_eq!(rac_pts.as_deref(), Some("可用 320 积分（每日 50）"));

        let rac_grant = parse_raccoon_login_points(&json!({
            "code": 0,
            "data": { "granted": true, "popup": { "points": 200 }, "available_points": 520 }
        }));
        assert_eq!(rac_grant.status, "done");
        assert_eq!(rac_grant.reward_delta.as_deref(), Some("+200 积分"));
        assert_eq!(rac_grant.balance_text.as_deref(), Some("520 积分"));

        let rac_dup = parse_raccoon_login_points(&json!({
            "code": 0,
            "data": { "already_granted": true, "available_points": 340 }
        }));
        assert_eq!(rac_dup.status, "already_done");

        // 5. Trae ent_usage + 16-digit deterministic device id
        let did0 = trae_checkin_device_id("dev_base", "uid_1", 0);
        let did1 = trae_checkin_device_id("dev_base", "uid_1", 1);
        assert_eq!(did0.len(), 16);
        assert!(did0.bytes().all(|b| b.is_ascii_digit()));
        assert_ne!(did0, did1);

        let trae_ent = parse_trae_ent_usage(&json!({
            "user_entitlement_pack_list": [{
                "entitlement_base_info": {
                    "display_desc": "免费包",
                    "quota": { "credits_limit": 600 }
                },
                "usage": { "credits_amount": 180 }
            }]
        }));
        assert_eq!(trae_ent.as_deref(), Some("剩余 420 / 600 积分"));

        // 6. CodeArts plugin statistics + ops delivery
        let ca_stats = parse_codearts_plugin_statistics(&json!({
            "code": 0,
            "data": {
                "metrics": [
                    { "name": "usageTotalPackageCredit", "package_credit_amount": 1000, "package_credit_used": 150, "package_credit_remain": 850 }
                ]
            }
        }));
        assert_eq!(ca_stats.as_deref(), Some("剩余 850 / 1000 积分"));
    }

    #[tokio::test]
    async fn workbuddy_enterprise_skips_checkin_and_queries_enterprise_usage_via_local_mock() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(
                    req.starts_with("POST /billing/meter/get-enterprise-user-usage "),
                    "must hit non-/v2 enterprise usage endpoint, got: {req}"
                );
                let body = r#"{"code":0,"data":{"credit":200,"limitNum":2000}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        let future_payload = URL_SAFE_NO_PAD.encode(r#"{"uid":"u_ent","exp":4102444800}"#);
        let jwt = format!("hdr.{future_payload}.sig");
        let raw_json = json!({
            "accessToken": jwt,
            "uid": "u_ent",
            "enterprise_id": "ent_99",
            "realm": "cn"
        })
        .to_string();

        let provider = KeyProvider {
            id: "wb-ent-1".into(),
            name: "WorkBuddy-Enterprise".into(),
            website: None,
            base_url: format!("http://{addr}"),
            api_format: aetherhub_store::key_providers::ApiFormat::Workbuddy,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let checkin_out = execute_workbuddy_action(&provider, &raw_json, "daily_checkin").await;
        assert_eq!(checkin_out.status, "skipped");
        assert!(checkin_out.summary.contains("企业号不适用个人签到/礼包"));

        let quota_out = execute_workbuddy_action(&provider, &raw_json, "credits_sync").await;
        assert_eq!(quota_out.status, "done");
        assert_eq!(
            quota_out.balance_text.as_deref(),
            Some("企业积分 剩余 1800 / 2000 积分")
        );
    }

    #[tokio::test]
    async fn trae_checkin_retries_once_with_gen1_device_id_on_9074() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex as StdMutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_dids = Arc::new(StdMutex::new(Vec::<String>::new()));
        let seen_dids_bg = seen_dids.clone();

        std::thread::spawn(move || {
            for step in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                for line in req.lines() {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("x-device-id") {
                            seen_dids_bg.lock().unwrap().push(v.trim().to_string());
                        }
                    }
                }
                let body = match step {
                    0 => r#"{"code":0,"enable":true,"checked_in":false,"credits":30}"#,
                    1 => r#"{"code":9074,"message":"busy"}"#,
                    _ => r#"{"code":0,"credits":30,"total_credits":330}"#,
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let raw_json = json!({
            "token": "trae_tok_1",
            "user_id": "uid_42",
            "device_id": "1234567890123456",
            "realm": "cn"
        })
        .to_string();
        let provider = KeyProvider {
            id: "trae-1".into(),
            name: "Trae-Test".into(),
            website: None,
            base_url: format!("http://{addr}"),
            api_format: aetherhub_store::key_providers::ApiFormat::Trae,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let out = execute_trae_action(&provider, &raw_json, "checkin_credits", None).await;
        assert_eq!(out.status, "done");
        assert_eq!(out.reward_delta.as_deref(), Some("+30 积分"));
        let dids = seen_dids.lock().unwrap().clone();
        assert_eq!(dids.len(), 3);
        assert_eq!(dids[0], dids[1]);
        assert_ne!(dids[1], dids[2]);
    }

    #[tokio::test]
    async fn doubao_daily_checkin_runs_safe_two_layer_flow_without_calling_landing_checkin() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex as StdMutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_paths = Arc::new(StdMutex::new(Vec::<String>::new()));
        let seen_bg = seen_paths.clone();

        std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                seen_bg.lock().unwrap().push(path.clone());
                let body = if path.starts_with("/chat/") {
                    "<html>ok</html>".to_string()
                } else if path.starts_with("/samantha/user/preference/get") {
                    r#"{"code":0,"data":{}}"#.to_string()
                } else if path.starts_with("/alice/user/launch") {
                    r#"{"code":0,"data":{"ug_campaign_info":{"campaign_group_code":"pc_incentive_task_mvp_v3"}}}"#.to_string()
                } else {
                    r#"{"code":0,"data":{"campaign_task_data":{"checked_in_today":false,"continuous_days":3}}}"#.to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let provider = KeyProvider {
            id: "db-safe-1".into(),
            name: "Doubao-Safe".into(),
            website: None,
            base_url: format!("http://{addr}"),
            api_format: aetherhub_store::key_providers::ApiFormat::Doubao,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        let out = execute_doubao_action(
            &provider,
            "sessionid=s123; s_v_web_id=verify_abc; msToken=ms_xyz",
            "daily_checkin",
            None,
        )
        .await;
        assert_eq!(out.status, "done");
        assert!(out.summary.contains("710010702"));
        assert!(out.balance_text.is_none());

        let paths = seen_paths.lock().unwrap().clone();
        assert_eq!(paths.len(), 4);
        assert!(paths[0].starts_with("/chat/"));
        assert!(paths[1].starts_with("/samantha/user/preference/get?"));
        assert!(paths[1].contains("aid=497858"));
        assert!(paths[1].contains("msToken=ms_xyz"));
        assert!(paths[2].starts_with("/alice/user/launch?"));
        assert!(paths[3].starts_with("/alice/ug/campaign/landing/v3/detail?"));
        assert!(
            paths.iter().all(|p| !p.contains("/landing/checkin")),
            "must NEVER POST /alice/ug/campaign/landing/checkin on web cookies!"
        );
    }

    #[tokio::test]
    async fn codearts_daily_checkin_and_qoder_campaigns_claim_via_local_mock() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex as StdMutex};

        // 1) CodeArts: GET /snap-manager/v1/statistics/plugin -> GET /v1/ops/delivery?channel=IDE -> POST /v1/ops/claim -> POST /v1/ops/confirm
        let ca_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ca_addr = ca_listener.local_addr().unwrap();
        let ca_paths = Arc::new(StdMutex::new(Vec::<String>::new()));
        let ca_bg = ca_paths.clone();
        std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = ca_listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("").to_string();
                ca_bg.lock().unwrap().push(first.clone());
                let body = if first.starts_with("GET /snap-manager/v1/statistics/plugin") {
                    r#"{"code":0,"data":{"package":{"is_credit_package":true},"metrics":[]}}"#
                } else if first.starts_with("GET /v1/ops/delivery") {
                    r#"{"code":0,"data":{"items":[{"campaignId":"camp_9","type":"USER_LOGIN","claimable":true,"status":"READY","benefitAmount":80}]}}"#
                } else if first.starts_with("POST /v1/ops/claim") {
                    r#"{"code":0,"data":{"id":"ben_1","benefitAmount":80}}"#
                } else {
                    r#"{"code":0,"data":{"confirmed":true}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let ca_provider = KeyProvider {
            id: "ca-1".into(),
            name: "CodeArts-Mock".into(),
            website: None,
            base_url: format!("http://{ca_addr}"),
            api_format: aetherhub_store::key_providers::ApiFormat::Codearts,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let ca_cred = json!({ "access_key": "AK123", "secret_key": "SK456" }).to_string();
        let ca_out = execute_codearts_action(&ca_provider, &ca_cred, "daily_checkin", None).await;
        assert_eq!(ca_out.status, "done");
        assert_eq!(ca_out.reward_delta.as_deref(), Some("+80 积分"));
        let ca_seen = ca_paths.lock().unwrap().clone();
        assert_eq!(ca_seen.len(), 4);
        assert!(ca_seen[0].starts_with("GET /snap-manager/v1/statistics/plugin"));
        assert!(ca_seen[1].starts_with("GET /v1/ops/delivery?channel=IDE"));
        assert!(ca_seen[2].starts_with("POST /v1/ops/claim"));
        assert!(ca_seen[3].starts_with("POST /v1/ops/confirm"));

        // 2) Qoder: GET /sash/api/v1/me/campaigns -> POST /sash/api/v1/me/campaigns/c1/claim
        let q_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let q_addr = q_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = q_listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let body = if first.starts_with("GET /sash/api/v1/me/campaigns ") {
                    r#"{"campaigns":[{"campaignId":"c1","actionType":"CLAIM_BENEFIT","claimStatus":"CLAIMABLE","benefit":{"amount":100}}]}"#
                } else {
                    r#"{"status":"CLAIMED","benefit":{"amount":100}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let q_out = execute_qoder_campaigns_at(&client, &format!("http://{q_addr}"), "tok_q").await;
        assert_eq!(q_out.status, "done");
        assert_eq!(q_out.reward_delta.as_deref(), Some("+100 积分"));
    }

    #[tokio::test]
    async fn wave2_daily_tasks_dedup_doubao_skip_intl_wb_trae_1005_raccoon_captcha_and_codearts_token_pkg(
    ) {
        // 1. Doubao quota deduplicates identical window across membership_window_limit_section & window_limit_section
        let deduped = parse_doubao_quota_summary(&json!({
            "code": 0,
            "data": {
                "membership_window_limit_section": {
                    "window_limit_groups": [{
                        "feature_group_name": "套餐",
                        "window_limits": [{ "window_type": 4, "total_quota": 2000, "used_quota": 500, "remaining_quota": 1500 }]
                    }]
                },
                "window_limit_section": {
                    "window_limit_groups": [{
                        "feature_group_name": "套餐积分",
                        "window_limits": [{ "window_type": 4, "total_amount": "2,000", "used_amount": "500" }]
                    }]
                }
            }
        }));
        assert_eq!(deduped.as_deref(), Some("剩余 1,500 / 2,000 积分"));

        // 2. WorkBuddy reads SlicePeriodCapacityRemainPrecise & gates INTL CN-only activities
        let wb_slice = parse_workbuddy_resource_summary(&json!({
            "code": 0,
            "data": { "SlicePeriodCapacityRemainPrecise": "123.5" }
        }));
        assert_eq!(wb_slice.as_deref(), Some("123.50 积分"));

        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine as _;
        let future_jwt = format!(
            "hdr.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"uid":"u_intl","exp":4102444800}"#)
        );
        let intl_provider = KeyProvider {
            id: "wb-intl-1".into(),
            name: "WB-Global".into(),
            website: None,
            base_url: "https://www.codebuddy.ai/v2".into(),
            api_format: aetherhub_store::key_providers::ApiFormat::Workbuddy,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        for act in ["buddy_travel", "growth_tasks", "benefits_claim"] {
            let out = execute_workbuddy_action(&intl_provider, &future_jwt, act).await;
            assert_eq!(out.status, "skipped");
            assert_eq!(out.summary, WORKBUDDY_INTL_SKIP_MSG);
        }

        // 3. Raccoon daily_checkin with claimable daily_point_claim & already-granted desktop reward returns skipped
        use std::io::{Read, Write};
        let rac_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let rac_addr = rac_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = rac_listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let body = if first.contains("/setting_info") {
                    r#"{"code":0,"data":{"daily_point_claim":{"status":"claimable","points":300}}}"#
                } else {
                    r#"{"code":0,"data":{"granted":false,"already_granted":true}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let rac_provider = KeyProvider {
            id: "rac-captcha-1".into(),
            name: "Raccoon-Captcha".into(),
            website: None,
            base_url: format!("http://{rac_addr}/api/web/llm/v2"),
            api_format: aetherhub_store::key_providers::ApiFormat::Raccoon,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let rac_key = json!({ "access_token": "rac_tok_captcha" }).to_string();
        let rac_out = execute_raccoon_action(&rac_provider, &rac_key, "daily_checkin", None).await;
        assert_eq!(rac_out.status, "skipped");
        assert!(rac_out.summary.contains("滑动验证码"));

        // 4. Trae biz_code 1005 maps to skipped (cycle limit reached)
        let trae_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let trae_addr = trae_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for step in 0..2 {
                let Ok((mut stream, _)) = trae_listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = if step == 0 {
                    r#"{"code":0,"enable":true,"checked_in":false,"credits":30}"#
                } else {
                    r#"{"code":1005,"message":"limit reached"}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let trae_provider = KeyProvider {
            id: "trae-1005".into(),
            name: "Trae-1005".into(),
            website: None,
            base_url: format!("http://{trae_addr}"),
            api_format: aetherhub_store::key_providers::ApiFormat::Trae,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let trae_key =
            json!({ "token": "trae_tok_1005", "user_id": "u1005", "realm": "cn" }).to_string();
        let trae_out =
            execute_trae_action(&trae_provider, &trae_key, "checkin_credits", None).await;
        assert_eq!(trae_out.status, "skipped");
        assert!(trae_out.summary.contains("1005"));

        // 5. CodeArts token-billed account (is_credit_package == false) skips USER_LOGIN cleanly
        let ca_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ca_addr = ca_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = ca_listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body =
                    r#"{"code":0,"data":{"package":{"is_credit_package":false},"metrics":[]}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let ca_provider = KeyProvider {
            id: "ca-token-1".into(),
            name: "CodeArts-TokenPkg".into(),
            website: None,
            base_url: format!("http://{ca_addr}"),
            api_format: aetherhub_store::key_providers::ApiFormat::Codearts,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let ca_key = json!({ "access_key": "AK1", "secret_key": "SK1" }).to_string();
        let ca_out = execute_codearts_action(&ca_provider, &ca_key, "daily_checkin", None).await;
        assert_eq!(ca_out.status, "skipped");
        assert!(ca_out.summary.contains("Token"));
    }

    #[test]
    fn trae_1001_and_loomy_errors_and_quwork_html_not_false_already_done() {
        // 1. Trae code=1001 (expired JWT) must NEVER be reported as already_done
        let trae_1001_payload = json!({ "code": 1001, "message": "token expired" });
        let trae_parsed = parse_trae_checkin_status(&trae_1001_payload);
        assert_eq!(trae_parsed.biz_code, Some(1001));
        assert_eq!(trae_parsed.checked_in, None);
        assert!(!trae_parsed.can_checkin);
        let trae_eval = evaluate_trae_checkin_status(&trae_1001_payload).unwrap_err();
        assert_eq!(trae_eval.status, "auth_expired");

        // Missing checked_in / data object must also NOT default to already_done
        let trae_empty = json!({ "code": 0 });
        assert_eq!(parse_trae_checkin_status(&trae_empty).checked_in, None);
        let trae_empty_eval = evaluate_trae_checkin_status(&trae_empty).unwrap_err();
        assert_eq!(trae_empty_eval.status, "skipped");

        // 2. Loomy onboarding_tasks business error code & non-numeric error code detection
        let loomy_err = evaluate_loomy_onboarding_list(&json!({
            "code": "ERR_TASK_DISABLED",
            "message": "disabled"
        }))
        .unwrap_err();
        assert_eq!(loomy_err.status, "error");
        assert!(loomy_err.summary.contains("ERR_TASK_DISABLED"));

        let loomy_ok_000000 = evaluate_loomy_onboarding_list(&json!({
            "code": "000000",
            "data": { "tasks": { "t1": false, "t2": true } }
        }))
        .unwrap();
        assert_eq!(loomy_ok_000000, vec!["t1"]);

        let loomy_first_str_err = parse_loomy_first_login(&json!({
            "code": "BIZ_ERR_99",
            "msg": "service busy"
        }));
        assert_eq!(loomy_first_str_err.status, "error");
        assert!(loomy_first_str_err.summary.contains("BIZ_ERR_99"));

        // Loomy points balance sums balance + dailyBalance when availableBalance is absent
        let loomy_sum = parse_loomy_points_balance(&json!({
            "data": { "balance": 100, "dailyBalance": 25 }
        }));
        assert_eq!(loomy_sum.as_deref(), Some("可用 125 积分（当日 25）"));

        // 3. QuWork non-JSON / Value::Null / JSON error envelopes must return skipped, NOT already_done
        let qw_null = parse_quwork_monthly_gifts(&Value::Null, Some("500 积分".into()));
        assert_eq!(qw_null.status, "skipped");

        let qw_err_code = parse_quwork_monthly_gifts(
            &json!({ "code": 500, "message": "internal error" }),
            Some("500 积分".into()),
        );
        assert_eq!(qw_err_code.status, "skipped");

        let qw_success_false = parse_quwork_monthly_gifts(
            &json!({ "success": false, "message": "unauthorized" }),
            None,
        );
        assert_eq!(qw_success_false.status, "skipped");
    }

    #[tokio::test]
    async fn waf_html_and_biz_errors_rejected_and_doubao_cookie_mutates_across_calls() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex as StdMutex};

        // 1. Value::Null / success:false on WorkBuddy & Raccoon parsers must return error
        assert_eq!(parse_workbuddy_checkin_claim(&Value::Null).status, "error");
        assert_eq!(
            parse_workbuddy_checkin_claim(&json!({"success": false, "message": "busy"})).status,
            "error"
        );
        assert_eq!(parse_raccoon_login_points(&Value::Null).status, "error");
        assert_eq!(
            parse_raccoon_login_points(&json!({"success": false, "message": "denied"})).status,
            "error"
        );

        // 2. Qoder HTTP 200 HTML/WAF returns error (not already_done)
        let q_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let q_addr = q_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = q_listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = "<html><body>WAF challenge</body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let q_waf = execute_qoder_campaigns_at(&client, &format!("http://{q_addr}"), "tok_q").await;
        assert_eq!(q_waf.status, "error");

        // 3. WorkBuddy buddy_travel depart returning HTTP 200 HTML/WAF returns error (not done)
        let wb_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let wb_addr = wb_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = wb_listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let body = if first.contains("/travel/status") {
                    r#"{"code":0,"data":{"status":"idle","locationId":1}}"#
                } else {
                    "<html><body>WAF blocked depart</body></html>"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let wb_provider = KeyProvider {
            id: "wb-waf-1".into(),
            name: "WB-WAF".into(),
            website: None,
            base_url: format!("http://{wb_addr}"),
            api_format: aetherhub_store::key_providers::ApiFormat::Workbuddy,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let wb_out = execute_workbuddy_action(&wb_provider, "tok_wb::uid_1", "buddy_travel").await;
        assert_eq!(wb_out.status, "error");

        // 4. build_channel_daily_views filters deleted/disabled accounts & caps today_done
        let mut ledger = BTreeMap::new();
        for id in ["acc_live", "acc_deleted", "acc_disabled"] {
            ledger.insert(
                ledger_key("workbuddy", id, "daily_checkin"),
                DailyActionLedgerEntry {
                    platform: "workbuddy".into(),
                    account_id: id.into(),
                    account_label: id.into(),
                    action_id: "daily_checkin".into(),
                    action_label: "每日签到".into(),
                    last_date: "2026-12-25".into(),
                    last_at: "2026-12-25T10:00:00Z".into(),
                    status: "done".into(),
                    summary: "ok".into(),
                    reward_delta: None,
                    balance_text: None,
                },
            );
        }
        let live_ids: HashSet<String> = ["acc_live".to_string()].into_iter().collect();
        let (views, chan_done, chan_total) = build_channel_daily_views(
            "workbuddy",
            true,
            &[],
            1,
            Some(&live_ids),
            &ledger,
            "2026-12-25",
        );
        let checkin_view = views.iter().find(|v| v.id == "daily_checkin").unwrap();
        assert_eq!(checkin_view.today_done, 1);
        assert_eq!(checkin_view.today_total, 1);
        assert_eq!(chan_done, 1);
        assert!(chan_total >= 1);

        let (capped_views, _, _) =
            build_channel_daily_views("workbuddy", true, &[], 1, None, &ledger, "2026-12-25");
        let capped_view = capped_views
            .iter()
            .find(|v| v.id == "daily_checkin")
            .unwrap();
        assert_eq!(capped_view.today_done, 1);

        // 5. Doubao propagates Set-Cookie + x-ms-token across sequential calls in one action
        let db_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let db_addr = db_listener.local_addr().unwrap();
        let seen_reqs = Arc::new(StdMutex::new(Vec::<String>::new()));
        let seen_bg = seen_reqs.clone();
        std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = db_listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("").to_string();
                seen_bg.lock().unwrap().push(req.clone());
                let resp = if first_line.starts_with("GET /chat/") {
                    let body = "<html>ok</html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nSet-Cookie: sessionid=s_refreshed_999; Path=/\r\nx-ms-token: ms_fresh_888\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if first_line.contains("/samantha/user/preference/get") {
                    let body = r#"{"code":0,"data":{}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else if first_line.contains("/alice/user/launch") {
                    let body = r#"{"code":0,"data":{"ug_campaign_info":{"campaign_group_code":"pc_incentive_task_mvp_v3"}}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    let body =
                        r#"{"code":0,"data":{"campaign_task_data":{"checked_in_today":false}}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        let db_provider = KeyProvider {
            id: "db-cookie-mut-1".into(),
            name: "Doubao-Mut".into(),
            website: None,
            base_url: format!("http://{db_addr}"),
            api_format: aetherhub_store::key_providers::ApiFormat::Doubao,
            auth_field: aetherhub_store::key_providers::AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };
        let db_out = execute_doubao_action(
            &db_provider,
            "sessionid=s_old_111; s_v_web_id=verify_1",
            "daily_checkin",
            None,
        )
        .await;
        assert_eq!(db_out.status, "done");
        let reqs = seen_reqs.lock().unwrap().clone();
        assert!(reqs.len() >= 2);
        assert!(
            reqs[1].contains("sessionid=s_refreshed_999"),
            "second request should carry updated sessionid cookie: {}",
            reqs[1]
        );
        assert!(
            reqs[1].contains("msToken=ms_fresh_888"),
            "second request should carry refreshed msToken query/cookie: {}",
            reqs[1]
        );
    }
}
