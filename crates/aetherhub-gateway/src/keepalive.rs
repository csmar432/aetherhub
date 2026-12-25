//! 全渠道个性化定期保活守护引擎（Keepalive Engine — 21 Channels）。
//!
//! 统一覆盖全部 7 大主力订阅 + 14 大内置号池，提供**表驱动、零冗余、防风控优先**的保活能力：
//! 1. **21 渠道声明式注册表**：每条渠道独立定义协议策略（`jwt_refresh` / `pat_exchange` /
//!    `session_heartbeat` / `health_probe`）、安全窗口上下界（WorkBuddy 硬锁 `60..=180s` 防吊销）、
//!    是否支持本机热同步与推荐提示；
//! 2. **个性化策略与预设**：支持全局与单渠道独立开关、`conservative` / `balanced` / `active` /
//!    `custom` 预设、自定义临期提前窗口、心跳周期、本机热同步开关、以及免打扰时段（Quiet Hours）；
//! 3. **防风控硬红线**：
//!    - 仅巡检已启用账号（若开启 `auto_resync_local`，允许对 `NeedsLogin` 号尝试匹配本机最新登录态恢复）；
//!    - **Cursor IDE 防抢号**：自动排除当前本机 Cursor IDE 正在登录的邮箱，绝不烧毁 IDE 单次 RT；
//!    - **强代理隔离门禁**：开启 `strict_proxy_isolation` 时，未绑定专属代理的账号一律拦截跳过，绝不泄露本机 IP；
//!    - **通道熔断器 + 账号级指数退避**：连续失败达到阈值自动打开熔断进入冷却（半开探测），防机械死循环刷上游；
//!    - **恢复即清冷却**：续期或热同步成功后立即调用 `platform_forget` 解除路由冷却，立刻回归接流；
//!    - **随机错峰抖动**：相邻网络操作自动加入 250–900ms 伪随机抖动。

use crate::channel::PROVIDER;
use crate::daily_tasks::{
    self, DailyActionLedgerEntry, DailyActionView, DailyCircuitBreaker, DailySweepContext,
    DailyTaskSweepReport, DEFAULT_DAILY_END_HOUR, DEFAULT_DAILY_START_HOUR,
};
use crate::outbound;
use crate::provider::{
    amazon_quick, bailian_coding, catpaw, codearts, doubao, iflow, kimicode, loomy, opencode_zen,
    quwork, qwen_code, raccoon, trae, workbuddy, PoolKeepaliveOutcome,
};
use crate::service::GatewayService;
use aetherhub_core::{now_iso, Result};
use aetherhub_store::key_providers::{self, ApiFormat, KeyProvider};
use aetherhub_store::{settings, Db};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;

const SETTING_KEEPALIVE_CONFIG: &str = "gateway.keepalive.config";
const DEFAULT_INTERVAL_SECS: u64 = 300;
const MIN_INTERVAL_SECS: u64 = 60;
const MAX_INTERVAL_SECS: u64 = 3600;
const MAX_RECENT_EVENTS: usize = 50;
const DEFAULT_FAILURE_THRESHOLD: u32 = 3;
const DEFAULT_COOLDOWN_SECS: u64 = 1800;

/// 渠道保活策略类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepaliveStrategy {
    JwtRefresh,
    PatExchange,
    SessionHeartbeat,
    HealthProbe,
}

impl KeepaliveStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::JwtRefresh => "jwt_refresh",
            Self::PatExchange => "pat_exchange",
            Self::SessionHeartbeat => "session_heartbeat",
            Self::HealthProbe => "health_probe",
        }
    }
}

/// 策略预设档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KeepalivePreset {
    Conservative,
    #[default]
    Balanced,
    Active,
    Custom,
}

/// 免打扰时段配置（本地时钟小时 0..=23）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QuietHoursConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_quiet_start")]
    pub start_hour: u8,
    #[serde(default = "default_quiet_end")]
    pub end_hour: u8,
}

fn default_quiet_start() -> u8 {
    2
}
fn default_quiet_end() -> u8 {
    7
}

impl Default for QuietHoursConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            start_hour: 2,
            end_hour: 7,
        }
    }
}

impl QuietHoursConfig {
    pub fn normalized(mut self) -> Self {
        self.start_hour %= 24;
        self.end_hour %= 24;
        self
    }

    pub fn is_quiet_at(&self, hour: u8) -> bool {
        if !self.enabled || self.start_hour == self.end_hour {
            return false;
        }
        let h = hour % 24;
        if self.start_hour < self.end_hour {
            h >= self.start_hour && h < self.end_hour
        } else {
            h >= self.start_hour || h < self.end_hour
        }
    }
}

/// 18 渠道声明式保活规格（零重复 SSOT）。
#[derive(Debug, Clone, Copy)]
pub struct ChannelKeepaliveSpec {
    pub platform: &'static str,
    pub label: &'static str,
    pub group: &'static str, // "subscriptions" | "pools"
    pub strategy: KeepaliveStrategy,
    pub default_margin_secs: Option<i64>,
    pub min_margin_secs: Option<i64>,
    pub max_margin_secs: Option<i64>,
    pub default_cadence_secs: Option<u64>,
    pub min_cadence_secs: Option<u64>,
    pub max_cadence_secs: Option<u64>,
    pub supports_local_resync: bool,
    pub recommended_hint: &'static str,
}

pub const CHANNEL_SPECS: &[ChannelKeepaliveSpec] = &[
    // ── 7 主力订阅 ──
    ChannelKeepaliveSpec {
        platform: "cursor",
        label: "Cursor",
        group: "subscriptions",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(3600),
        min_margin_secs: Some(600),
        max_margin_secs: Some(21600),
        default_cadence_secs: Some(24 * 3600),
        min_cadence_secs: Some(3600),
        max_cadence_secs: Some(72 * 3600),
        supports_local_resync: false,
        recommended_hint:
            "60天长效会话；自动排除当前 Cursor IDE 登录邮箱防抢号，crsr_ 仅号每日探活一次",
    },
    ChannelKeepaliveSpec {
        platform: "chatgpt",
        label: "ChatGPT",
        group: "subscriptions",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(900),
        min_margin_secs: Some(300),
        max_margin_secs: Some(3600),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: true,
        recommended_hint:
            "单次轮换 RT：严格临期刷新并立刻落库；开启热同步后掉线可自动回读 ~/.codex/auth.json",
    },
    ChannelKeepaliveSpec {
        platform: "antigravity",
        label: "Antigravity",
        group: "subscriptions",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(600),
        min_margin_secs: Some(180),
        max_margin_secs: Some(1800),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: true,
        recommended_hint: "Google OAuth 约 1 小时 TTL，推荐提前 10 分钟静默续期并走专属代理",
    },
    ChannelKeepaliveSpec {
        platform: "claude",
        label: "Claude",
        group: "subscriptions",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(900),
        min_margin_secs: Some(300),
        max_margin_secs: Some(3600),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: true,
        recommended_hint: "OAuth 约 8 小时单次轮换 RT；SetupToken / API Key 自动跳过不发多余请求",
    },
    ChannelKeepaliveSpec {
        platform: "kiro",
        label: "Kiro",
        group: "subscriptions",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(600),
        min_margin_secs: Some(180),
        max_margin_secs: Some(1800),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: true,
        recommended_hint:
            "AWS OIDC / Social 约 1 小时 TTL；自动补全 clientIdHash 并支持本机缓存热合并",
    },
    ChannelKeepaliveSpec {
        platform: "qoder",
        label: "Qoder",
        group: "subscriptions",
        strategy: KeepaliveStrategy::PatExchange,
        default_margin_secs: Some(900),
        min_margin_secs: Some(300),
        max_margin_secs: Some(7200),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: false,
        recommended_hint: "24 小时 job_token 临期自动用长期 PAT 静默换新，网络抖动不误杀账号",
    },
    ChannelKeepaliveSpec {
        platform: "zcode",
        label: "ZCode",
        group: "subscriptions",
        strategy: KeepaliveStrategy::HealthProbe,
        default_margin_secs: None,
        min_margin_secs: None,
        max_margin_secs: None,
        default_cadence_secs: Some(3600),
        min_cadence_secs: Some(1800),
        max_cadence_secs: Some(24 * 3600),
        supports_local_resync: true,
        recommended_hint:
            "仅对 CodingPlan 发轻量只读模型探活（默认 60 分钟一次）；自动跳过带验证码的 StartPlan",
    },
    // ── 14 内置号池 ──
    ChannelKeepaliveSpec {
        platform: "amazon-quick",
        label: "Amazon Quick",
        group: "pools",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(600),
        min_margin_secs: Some(180),
        max_margin_secs: Some(1800),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: true,
        recommended_hint: "AWS SSO OIDC 单次轮换 RT：锁内重读 SQLite 并原子写回，彻底告别重启烧号",
    },
    ChannelKeepaliveSpec {
        platform: "trae",
        label: "Trae IDE",
        group: "pools",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(600),
        min_margin_secs: Some(180),
        max_margin_secs: Some(1800),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: true,
        recommended_hint:
            "ExchangeToken 轮换后立刻落库；开启热同步后按 user_id 匹配本机 storage.json",
    },
    ChannelKeepaliveSpec {
        platform: "loomy",
        label: "Loomy",
        group: "pools",
        strategy: KeepaliveStrategy::SessionHeartbeat,
        default_margin_secs: None,
        min_margin_secs: None,
        max_margin_secs: None,
        default_cadence_secs: Some(25 * 60),
        min_cadence_secs: Some(10 * 60),
        max_cadence_secs: Some(120 * 60),
        supports_local_resync: true,
        recommended_hint:
            "每 25 分钟轻量心跳并吸收 Set-Cookie 写回；热同步仅按本机名/userid 匹配绝不串号",
    },
    ChannelKeepaliveSpec {
        platform: "quwork",
        label: "QuWork",
        group: "pools",
        strategy: KeepaliveStrategy::SessionHeartbeat,
        default_margin_secs: None,
        min_margin_secs: None,
        max_margin_secs: None,
        default_cadence_secs: Some(25 * 60),
        min_cadence_secs: Some(10 * 60),
        max_cadence_secs: Some(120 * 60),
        supports_local_resync: true,
        recommended_hint:
            "先心跳验证，仅 401/403 且匹配本机身份时通过 WAL 快照热同步桌面端新 llmToken",
    },
    ChannelKeepaliveSpec {
        platform: "raccoon",
        label: "商汤小浣熊",
        group: "pools",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(600),
        min_margin_secs: Some(180),
        max_margin_secs: Some(1800),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: true,
        recommended_hint: "以真实 JWT exp 为准临期刷新落库；触发 200109 自动遵守 3.5 小时风控冷却",
    },
    ChannelKeepaliveSpec {
        platform: "codearts",
        label: "华为 CodeArts",
        group: "pools",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(600),
        min_margin_secs: Some(180),
        max_margin_secs: Some(1800),
        default_cadence_secs: Some(30 * 60),
        min_cadence_secs: Some(15 * 60),
        max_cadence_secs: Some(180 * 60),
        supports_local_resync: true,
        recommended_hint:
            "含 refresh_token 走临期续期；纯 STS/AK-SK 号走只读模型目录探活并支持本机热同步",
    },
    ChannelKeepaliveSpec {
        platform: "kimicode",
        label: "Kimi Code",
        group: "pools",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(600),
        min_margin_secs: Some(180),
        max_margin_secs: Some(1800),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: true,
        recommended_hint: "OAuth2 临期续期落库 + 每号独立设备名；掉线可按 device_id 热同步 ~/.kimi",
    },
    ChannelKeepaliveSpec {
        platform: "catpaw",
        label: "美团 CatPaw",
        group: "pools",
        strategy: KeepaliveStrategy::SessionHeartbeat,
        default_margin_secs: None,
        min_margin_secs: None,
        max_margin_secs: None,
        default_cadence_secs: Some(25 * 60),
        min_cadence_secs: Some(10 * 60),
        max_cadence_secs: Some(120 * 60),
        supports_local_resync: true,
        recommended_hint:
            "轻量 /model-types 心跳并回写最新 X-Passport-Token / Set-Cookie；仅按 uid 热同步",
    },
    ChannelKeepaliveSpec {
        platform: "workbuddy",
        label: "WorkBuddy",
        group: "pools",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(120),
        min_margin_secs: Some(60),
        max_margin_secs: Some(180),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: true,
        recommended_hint:
            "严守防吊销红线：临期窗口硬锁 60–180s（默认 120s），附带 X-Refresh-Token 与设备指纹",
    },
    ChannelKeepaliveSpec {
        platform: "doubao",
        label: "豆包",
        group: "pools",
        strategy: KeepaliveStrategy::SessionHeartbeat,
        default_margin_secs: None,
        min_margin_secs: None,
        max_margin_secs: None,
        default_cadence_secs: Some(25 * 60),
        min_cadence_secs: Some(10 * 60),
        max_cadence_secs: Some(120 * 60),
        supports_local_resync: true,
        recommended_hint:
            "Passport 账户信息轻量心跳并持久化 Set-Cookie；热同步仅作用于本机桌面端，绝不覆盖扫码号",
    },
    ChannelKeepaliveSpec {
        platform: "qwen-code",
        label: "通义 Qwen Code",
        group: "pools",
        strategy: KeepaliveStrategy::JwtRefresh,
        default_margin_secs: Some(600),
        min_margin_secs: Some(180),
        max_margin_secs: Some(1800),
        default_cadence_secs: None,
        min_cadence_secs: None,
        max_cadence_secs: None,
        supports_local_resync: true,
        recommended_hint:
            "OAuth2 设备码临期自动续期并原子写回；掉线可热同步 ~/.qwen/oauth_creds.json",
    },
    ChannelKeepaliveSpec {
        platform: "iflow",
        label: "心流 iFlow",
        group: "pools",
        strategy: KeepaliveStrategy::SessionHeartbeat,
        default_margin_secs: None,
        min_margin_secs: None,
        max_margin_secs: None,
        default_cadence_secs: Some(25 * 60),
        min_cadence_secs: Some(10 * 60),
        max_cadence_secs: Some(120 * 60),
        supports_local_resync: true,
        recommended_hint:
            "BXAuth 会话定时换取/续期 API Key 并探测可用性；支持热同步 ~/.iflow 本地凭证",
    },
    ChannelKeepaliveSpec {
        platform: "bailian-coding",
        label: "百炼 Coding Plan",
        group: "pools",
        strategy: KeepaliveStrategy::HealthProbe,
        default_margin_secs: None,
        min_margin_secs: None,
        max_margin_secs: None,
        default_cadence_secs: Some(3600),
        min_cadence_secs: Some(1800),
        max_cadence_secs: Some(24 * 3600),
        supports_local_resync: true,
        recommended_hint:
            "定时只读探测阿里云百炼 Coding Plan API Key 可用性与模型目录；支持热同步本机配置",
    },
    ChannelKeepaliveSpec {
        platform: "opencode-zen",
        label: "OpenCode Zen",
        group: "pools",
        strategy: KeepaliveStrategy::HealthProbe,
        default_margin_secs: None,
        min_margin_secs: None,
        max_margin_secs: None,
        default_cadence_secs: Some(3600),
        min_cadence_secs: Some(1800),
        max_cadence_secs: Some(24 * 3600),
        supports_local_resync: true,
        recommended_hint:
            "定时只读探测 OpenCode Zen 端点可用性与免费/付费模型目录；支持热同步 auth.json",
    },
];

pub fn channel_spec(platform: &str) -> Option<&'static ChannelKeepaliveSpec> {
    let norm = platform.trim().to_ascii_lowercase();
    CHANNEL_SPECS.iter().find(|s| s.platform == norm)
}

/// 单渠道用户个性化覆盖（仅存偏离默认值的渠道，配置紧凑零冗余）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ChannelKeepaliveOverride {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub preset: Option<KeepalivePreset>,
    #[serde(default)]
    pub refresh_margin_secs: Option<i64>,
    #[serde(default)]
    pub heartbeat_cadence_secs: Option<u64>,
    #[serde(default)]
    pub auto_resync_local: Option<bool>,
    /// `"global"` | `"off"` | `"custom"`
    #[serde(default)]
    pub quiet_hours_mode: Option<String>,
    #[serde(default)]
    pub quiet_start_hour: Option<u8>,
    #[serde(default)]
    pub quiet_end_hour: Option<u8>,
    #[serde(default)]
    pub failure_threshold: Option<u32>,
    #[serde(default)]
    pub cooldown_secs: Option<u64>,
    #[serde(default)]
    pub daily_enabled: Option<bool>,
    #[serde(default)]
    pub disabled_daily_actions: Option<Vec<String>>,
}

/// 保活守护总配置（落盘于 SQLite `settings`，完全向后兼容旧版 3 字段 JSON）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KeepaliveConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub auto_resync_local: bool,
    #[serde(default = "default_interval")]
    pub interval_secs: u64,
    #[serde(default)]
    pub preset: KeepalivePreset,
    #[serde(default)]
    pub quiet_hours: QuietHoursConfig,
    #[serde(default)]
    pub channels: HashMap<String, ChannelKeepaliveOverride>,
    #[serde(default)]
    pub daily_tasks_enabled: bool,
    #[serde(default = "default_daily_start_hour")]
    pub daily_start_hour: u8,
    #[serde(default = "default_daily_end_hour")]
    pub daily_end_hour: u8,
}

fn default_true() -> bool {
    true
}
fn default_interval() -> u64 {
    DEFAULT_INTERVAL_SECS
}
fn default_daily_start_hour() -> u8 {
    DEFAULT_DAILY_START_HOUR
}
fn default_daily_end_hour() -> u8 {
    DEFAULT_DAILY_END_HOUR
}

impl Default for KeepaliveConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_resync_local: true,
            interval_secs: DEFAULT_INTERVAL_SECS,
            preset: KeepalivePreset::Balanced,
            quiet_hours: QuietHoursConfig::default(),
            channels: HashMap::new(),
            daily_tasks_enabled: false,
            daily_start_hour: DEFAULT_DAILY_START_HOUR,
            daily_end_hour: DEFAULT_DAILY_END_HOUR,
        }
    }
}

impl KeepaliveConfig {
    pub fn normalized(mut self) -> Self {
        self.interval_secs = self
            .interval_secs
            .clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS);
        self.quiet_hours = self.quiet_hours.normalized();
        self.daily_start_hour %= 24;
        self.daily_end_hour = if self.daily_end_hour == 24 {
            24
        } else {
            self.daily_end_hour % 24
        };
        self.channels.retain(|k, _| channel_spec(k).is_some());
        self
    }

    pub fn load(db: &Db) -> Self {
        settings::get_or(db, SETTING_KEEPALIVE_CONFIG, Self::default()).normalized()
    }

    pub fn save(&self, db: &Db) -> Result<()> {
        settings::set(db, SETTING_KEEPALIVE_CONFIG, &self.clone().normalized())
    }

    /// 解析某个渠道的最终生效策略（合并全局预设 + 渠道覆盖 + 协议安全上下界）。
    pub fn resolve_channel(&self, spec: &ChannelKeepaliveSpec) -> ResolvedChannelPolicy {
        let ov = self.channels.get(spec.platform);
        let preset = ov.and_then(|o| o.preset).unwrap_or(self.preset);
        let enabled = ov.and_then(|o| o.enabled).unwrap_or(true);

        let base_margin = spec.default_margin_secs.map(|d| match preset {
            KeepalivePreset::Conservative => (d * 2 / 3).max(60),
            KeepalivePreset::Balanced | KeepalivePreset::Custom => d,
            KeepalivePreset::Active => d * 3 / 2,
        });
        let refresh_margin_secs = spec.default_margin_secs.map(|_| {
            let raw = ov
                .and_then(|o| o.refresh_margin_secs)
                .or(base_margin)
                .unwrap_or(600);
            let lo = spec.min_margin_secs.unwrap_or(60);
            let hi = spec.max_margin_secs.unwrap_or(21600);
            raw.clamp(lo, hi)
        });

        let base_cadence = spec.default_cadence_secs.map(|d| match preset {
            KeepalivePreset::Conservative => d * 3 / 2,
            KeepalivePreset::Balanced | KeepalivePreset::Custom => d,
            KeepalivePreset::Active => d * 2 / 3,
        });
        let heartbeat_cadence_secs = spec.default_cadence_secs.map(|_| {
            let raw = ov
                .and_then(|o| o.heartbeat_cadence_secs)
                .or(base_cadence)
                .unwrap_or(1500);
            let lo = spec.min_cadence_secs.unwrap_or(600);
            let hi = spec.max_cadence_secs.unwrap_or(72 * 3600);
            raw.clamp(lo, hi)
        });

        let auto_resync_local = if spec.supports_local_resync {
            ov.and_then(|o| o.auto_resync_local).unwrap_or_else(|| {
                if preset == KeepalivePreset::Conservative {
                    false
                } else {
                    self.auto_resync_local
                }
            })
        } else {
            false
        };

        let quiet_hours_mode = ov
            .and_then(|o| o.quiet_hours_mode.as_deref())
            .filter(|m| matches!(*m, "global" | "off" | "custom"))
            .unwrap_or("global")
            .to_string();
        let quiet_start_hour = ov.and_then(|o| o.quiet_start_hour).map(|h| h % 24);
        let quiet_end_hour = ov.and_then(|o| o.quiet_end_hour).map(|h| h % 24);

        let failure_threshold = ov
            .and_then(|o| o.failure_threshold)
            .unwrap_or(DEFAULT_FAILURE_THRESHOLD)
            .clamp(1, 10);
        let cooldown_secs = ov
            .and_then(|o| o.cooldown_secs)
            .unwrap_or(DEFAULT_COOLDOWN_SECS)
            .clamp(300, 24 * 3600);
        let has_daily = !daily_tasks::daily_actions_for_platform(spec.platform).is_empty();
        let daily_enabled = if has_daily {
            ov.and_then(|o| o.daily_enabled).unwrap_or(true)
        } else {
            false
        };
        let disabled_daily_actions = ov
            .and_then(|o| o.disabled_daily_actions.clone())
            .unwrap_or_default();

        ResolvedChannelPolicy {
            enabled,
            preset,
            refresh_margin_secs,
            heartbeat_cadence_secs,
            auto_resync_local,
            quiet_hours_mode,
            quiet_start_hour,
            quiet_end_hour,
            failure_threshold,
            cooldown_secs,
            daily_enabled,
            disabled_daily_actions,
        }
    }

    pub fn is_channel_in_quiet_hours(&self, policy: &ResolvedChannelPolicy, hour: u8) -> bool {
        match policy.quiet_hours_mode.as_str() {
            "off" => false,
            "custom" => {
                let q = QuietHoursConfig {
                    enabled: true,
                    start_hour: policy
                        .quiet_start_hour
                        .unwrap_or(self.quiet_hours.start_hour),
                    end_hour: policy.quiet_end_hour.unwrap_or(self.quiet_hours.end_hour),
                };
                q.is_quiet_at(hour)
            }
            _ => self.quiet_hours.is_quiet_at(hour),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedChannelPolicy {
    pub enabled: bool,
    pub preset: KeepalivePreset,
    pub refresh_margin_secs: Option<i64>,
    pub heartbeat_cadence_secs: Option<u64>,
    pub auto_resync_local: bool,
    pub quiet_hours_mode: String,
    pub quiet_start_hour: Option<u8>,
    pub quiet_end_hour: Option<u8>,
    pub failure_threshold: u32,
    pub cooldown_secs: u64,
    pub daily_enabled: bool,
    pub disabled_daily_actions: Vec<String>,
}

/// 单渠道配置修改入参。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelKeepalivePatch {
    pub platform: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub preset: Option<KeepalivePreset>,
    #[serde(default)]
    pub refresh_margin_secs: Option<i64>,
    #[serde(default)]
    pub heartbeat_cadence_secs: Option<u64>,
    #[serde(default)]
    pub auto_resync_local: Option<bool>,
    #[serde(default)]
    pub quiet_hours_mode: Option<String>,
    #[serde(default)]
    pub quiet_start_hour: Option<u8>,
    #[serde(default)]
    pub quiet_end_hour: Option<u8>,
    #[serde(default)]
    pub failure_threshold: Option<u32>,
    #[serde(default)]
    pub cooldown_secs: Option<u64>,
    #[serde(default)]
    pub daily_enabled: Option<bool>,
    #[serde(default)]
    pub disabled_daily_actions: Option<Vec<String>>,
    #[serde(default)]
    pub reset_to_default: Option<bool>,
}

/// 通道级熔断器实时状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelCircuitView {
    /// `"closed"` | `"open"` | `"half_open"`
    pub state: String,
    pub consecutive_failures: u32,
    pub threshold: u32,
    pub cooldown_secs: u64,
    pub open_until: Option<String>,
    pub last_error: Option<String>,
}

/// 面向前端的单渠道个性化保活视图。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelKeepalivePolicyView {
    pub platform: String,
    pub label: String,
    pub group: String,
    pub strategy: String,
    pub enabled: bool,
    pub preset: KeepalivePreset,
    pub refresh_margin_secs: Option<i64>,
    pub min_margin_secs: Option<i64>,
    pub max_margin_secs: Option<i64>,
    pub heartbeat_cadence_secs: Option<u64>,
    pub min_cadence_secs: Option<u64>,
    pub max_cadence_secs: Option<u64>,
    pub supports_local_resync: bool,
    pub auto_resync_local: bool,
    pub quiet_hours_mode: String,
    pub quiet_start_hour: Option<u8>,
    pub quiet_end_hour: Option<u8>,
    pub failure_threshold: u32,
    pub cooldown_secs: u64,
    pub enabled_accounts: usize,
    pub total_accounts: usize,
    pub recommended_hint: String,
    pub circuit_breaker: ChannelCircuitView,
    pub last_run_at: Option<String>,
    pub total_refreshed: u64,
    pub total_heartbeats: u64,
    pub total_resynced: u64,
    pub total_errors: u64,
    pub daily_enabled: bool,
    pub daily_actions: Vec<DailyActionView>,
    pub today_daily_done: usize,
    pub today_daily_total: usize,
    pub daily_circuit_open: bool,
}

/// 单条保活事件（不含任何敏感明文令牌/Cookie）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeepaliveEvent {
    pub at: String,
    pub platform: String,
    pub label: String,
    /// `"refreshed"` | `"heartbeat"` | `"resynced"` | `"checkin"` | `"reward"` | `"quota"` | `"error"` | `"circuit"`
    pub action: String,
    pub detail: String,
}

/// 面向前端展示的实时保活状态快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeepaliveStatus {
    pub enabled: bool,
    pub auto_resync_local: bool,
    pub interval_secs: u64,
    pub preset: KeepalivePreset,
    pub quiet_hours: QuietHoursConfig,
    pub daily_tasks_enabled: bool,
    pub daily_start_hour: u8,
    pub daily_end_hour: u8,
    pub today_checkins_done: usize,
    pub today_checkins_total: usize,
    pub daemon_started: bool,
    pub sweeping: bool,
    pub last_sweep_at: Option<String>,
    pub total_refreshed: u64,
    pub total_heartbeats: u64,
    pub total_resynced: u64,
    pub total_errors: u64,
    pub open_circuit_count: usize,
    pub channels: Vec<ChannelKeepalivePolicyView>,
    pub recent_events: Vec<KeepaliveEvent>,
    pub daily_ledger: Vec<DailyActionLedgerEntry>,
}

/// 单次巡检结果摘要。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeepaliveSweepReport {
    pub checked: usize,
    pub refreshed: usize,
    pub heartbeats: usize,
    pub resynced: usize,
    pub errors: usize,
    pub skipped: usize,
}

#[derive(Default)]
struct ChannelTelemetry {
    last_run_at: Option<String>,
    total_refreshed: u64,
    total_heartbeats: u64,
    total_resynced: u64,
    total_errors: u64,
    consecutive_failures: u32,
    circuit_open_until: Option<Instant>,
    circuit_open_until_iso: Option<String>,
    last_error: Option<String>,
}

#[derive(Default)]
struct AccountBackoff {
    consecutive_failures: u32,
    next_retry_at: Option<Instant>,
}

#[derive(Default)]
struct KeepaliveMetrics {
    last_sweep_at: Option<String>,
    total_refreshed: u64,
    total_heartbeats: u64,
    total_resynced: u64,
    total_errors: u64,
    recent_events: VecDeque<KeepaliveEvent>,
    channels: HashMap<String, ChannelTelemetry>,
    last_cadence_hit: HashMap<String, Instant>,
    account_backoff: HashMap<String, AccountBackoff>,
}

impl KeepaliveMetrics {
    fn push_event(&mut self, platform: &str, label: &str, action: &str, detail: impl Into<String>) {
        self.recent_events.push_front(KeepaliveEvent {
            at: now_iso(),
            platform: platform.to_string(),
            label: label.to_string(),
            action: action.to_string(),
            detail: detail.into(),
        });
        while self.recent_events.len() > MAX_RECENT_EVENTS {
            self.recent_events.pop_back();
        }
    }
}

/// 挂在 `GatewayService` 内的保活运行态。
pub struct KeepaliveRuntime {
    daemon_started: AtomicBool,
    sweeping: AtomicBool,
    metrics: Mutex<KeepaliveMetrics>,
    pub(crate) daily_breaker: DailyCircuitBreaker,
    pub(crate) daily_ledger_lock: Mutex<()>,
}

impl Default for KeepaliveRuntime {
    fn default() -> Self {
        Self {
            daemon_started: AtomicBool::new(false),
            sweeping: AtomicBool::new(false),
            metrics: Mutex::new(KeepaliveMetrics::default()),
            daily_breaker: DailyCircuitBreaker::new(),
            daily_ledger_lock: Mutex::new(()),
        }
    }
}

/// 统一内部执行结果（消除 18 个分支的重复统计代码）。
enum SweepItemOutcome {
    NotDue,
    Refreshed(String),
    HeartbeatOk(String),
    ResyncedLocal(String),
    Error(String),
    IsolatedSkip(String),
}

impl From<PoolKeepaliveOutcome> for SweepItemOutcome {
    fn from(o: PoolKeepaliveOutcome) -> Self {
        match o {
            PoolKeepaliveOutcome::NotDue => Self::NotDue,
            PoolKeepaliveOutcome::Refreshed => Self::Refreshed("临期续期成功并写回 SQLite".into()),
            PoolKeepaliveOutcome::HeartbeatOk => {
                Self::HeartbeatOk("轻量心跳保活通过并同步最新会话".into())
            }
            PoolKeepaliveOutcome::ResyncedLocal => {
                Self::ResyncedLocal("已从本机桌面客户端自动热同步新凭证".into())
            }
            PoolKeepaliveOutcome::Skipped(msg) => Self::Error(msg),
        }
    }
}

impl GatewayService {
    /// 读取当前全渠道保活守护状态（含全部 18 渠道个性化策略、熔断器、每日签到账本与最近事件）。
    pub fn keepalive_status(&self) -> KeepaliveStatus {
        let cfg = KeepaliveConfig::load(&self.db);
        let inventory = self.channel_account_inventory();
        let today = daily_tasks::current_local_date(&self.db);
        let ledger = daily_tasks::load_daily_ledger(&self.db);
        let now = Instant::now();
        let m = self
            .keepalive
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let mut open_circuit_count = 0usize;
        let mut today_checkins_done = 0usize;
        let mut today_checkins_total = 0usize;
        let empty_ids: HashSet<String> = HashSet::new();

        let channels = CHANNEL_SPECS
            .iter()
            .map(|spec| {
                let pol = cfg.resolve_channel(spec);
                let (live_enabled_ids, enabled_accounts, total_accounts) =
                    match inventory.get(spec.platform) {
                        Some((ids, total)) => (ids, ids.len(), *total),
                        None => (&empty_ids, 0, 0),
                    };
                let tel = m.channels.get(spec.platform);
                let (cb_state, open_until) = match tel.and_then(|t| t.circuit_open_until) {
                    Some(until) if until > now => {
                        open_circuit_count += 1;
                        ("open", tel.and_then(|t| t.circuit_open_until_iso.clone()))
                    }
                    Some(_) => ("half_open", None),
                    None => ("closed", None),
                };
                let (daily_actions, today_daily_done, today_daily_total) =
                    daily_tasks::build_channel_daily_views(
                        spec.platform,
                        pol.daily_enabled,
                        &pol.disabled_daily_actions,
                        enabled_accounts,
                        Some(live_enabled_ids),
                        &ledger,
                        &today,
                    );
                today_checkins_done += today_daily_done;
                today_checkins_total += today_daily_total;
                let daily_circuit_open =
                    self.keepalive.daily_breaker.is_open(spec.platform, &today);

                ChannelKeepalivePolicyView {
                    platform: spec.platform.to_string(),
                    label: spec.label.to_string(),
                    group: spec.group.to_string(),
                    strategy: spec.strategy.as_str().to_string(),
                    enabled: pol.enabled,
                    preset: pol.preset,
                    refresh_margin_secs: pol.refresh_margin_secs,
                    min_margin_secs: spec.min_margin_secs,
                    max_margin_secs: spec.max_margin_secs,
                    heartbeat_cadence_secs: pol.heartbeat_cadence_secs,
                    min_cadence_secs: spec.min_cadence_secs,
                    max_cadence_secs: spec.max_cadence_secs,
                    supports_local_resync: spec.supports_local_resync,
                    auto_resync_local: pol.auto_resync_local,
                    quiet_hours_mode: pol.quiet_hours_mode,
                    quiet_start_hour: pol.quiet_start_hour,
                    quiet_end_hour: pol.quiet_end_hour,
                    failure_threshold: pol.failure_threshold,
                    cooldown_secs: pol.cooldown_secs,
                    enabled_accounts,
                    total_accounts,
                    recommended_hint: spec.recommended_hint.to_string(),
                    circuit_breaker: ChannelCircuitView {
                        state: cb_state.to_string(),
                        consecutive_failures: tel.map(|t| t.consecutive_failures).unwrap_or(0),
                        threshold: pol.failure_threshold,
                        cooldown_secs: pol.cooldown_secs,
                        open_until,
                        last_error: tel.and_then(|t| t.last_error.clone()),
                    },
                    last_run_at: tel.and_then(|t| t.last_run_at.clone()),
                    total_refreshed: tel.map(|t| t.total_refreshed).unwrap_or(0),
                    total_heartbeats: tel.map(|t| t.total_heartbeats).unwrap_or(0),
                    total_resynced: tel.map(|t| t.total_resynced).unwrap_or(0),
                    total_errors: tel.map(|t| t.total_errors).unwrap_or(0),
                    daily_enabled: pol.daily_enabled,
                    daily_actions,
                    today_daily_done,
                    today_daily_total,
                    daily_circuit_open,
                }
            })
            .collect();

        let mut daily_ledger: Vec<DailyActionLedgerEntry> = ledger.into_values().collect();
        daily_ledger.sort_by(|a, b| b.last_at.cmp(&a.last_at));
        daily_ledger.truncate(200);

        KeepaliveStatus {
            enabled: cfg.enabled,
            auto_resync_local: cfg.auto_resync_local,
            interval_secs: cfg.interval_secs,
            preset: cfg.preset,
            quiet_hours: cfg.quiet_hours,
            daily_tasks_enabled: cfg.daily_tasks_enabled,
            daily_start_hour: cfg.daily_start_hour,
            daily_end_hour: cfg.daily_end_hour,
            today_checkins_done,
            today_checkins_total,
            daemon_started: self.keepalive.daemon_started.load(Ordering::Relaxed),
            sweeping: self.keepalive.sweeping.load(Ordering::Relaxed),
            last_sweep_at: m.last_sweep_at.clone(),
            total_refreshed: m.total_refreshed,
            total_heartbeats: m.total_heartbeats,
            total_resynced: m.total_resynced,
            total_errors: m.total_errors,
            open_circuit_count,
            channels,
            recent_events: m.recent_events.iter().cloned().collect(),
            daily_ledger,
        }
    }

    /// 更新每日任务（签到/活动/额度同步）的全局开关与自然错峰执行时间窗。
    pub fn keepalive_set_daily_config(
        &self,
        daily_tasks_enabled: Option<bool>,
        daily_start_hour: Option<u8>,
        daily_end_hour: Option<u8>,
    ) -> Result<KeepaliveStatus> {
        let mut cfg = KeepaliveConfig::load(&self.db);
        if let Some(v) = daily_tasks_enabled {
            cfg.daily_tasks_enabled = v;
        }
        if let Some(h) = daily_start_hour {
            cfg.daily_start_hour = h;
        }
        if let Some(h) = daily_end_hour {
            cfg.daily_end_hour = h;
        }
        cfg = cfg.normalized();
        cfg.save(&self.db)?;
        Ok(self.keepalive_status())
    }

    /// 更新全局保活守护配置（支持全局预设、免打扰时段与一键重置全部渠道覆盖）。
    pub fn keepalive_set_config(
        &self,
        enabled: Option<bool>,
        auto_resync_local: Option<bool>,
        interval_secs: Option<u64>,
        preset: Option<KeepalivePreset>,
        quiet_hours: Option<QuietHoursConfig>,
        reset_channels: Option<bool>,
    ) -> Result<KeepaliveStatus> {
        let mut cfg = KeepaliveConfig::load(&self.db);
        if let Some(v) = enabled {
            cfg.enabled = v;
        }
        if let Some(v) = auto_resync_local {
            cfg.auto_resync_local = v;
        }
        if let Some(v) = interval_secs {
            cfg.interval_secs = v;
        }
        if let Some(p) = preset {
            cfg.preset = p;
        }
        if let Some(q) = quiet_hours {
            cfg.quiet_hours = q.normalized();
        }
        if reset_channels.unwrap_or(false) {
            cfg.channels.clear();
        }
        cfg = cfg.normalized();
        cfg.save(&self.db)?;
        Ok(self.keepalive_status())
    }

    /// 更新单个渠道的个性化保活策略（自动钳位到协议防风控安全上下界）。
    pub fn keepalive_set_channel_config(
        &self,
        patch: ChannelKeepalivePatch,
    ) -> Result<KeepaliveStatus> {
        let Some(spec) = channel_spec(&patch.platform) else {
            return Err(aetherhub_core::AppError::invalid(format!(
                "未知的保活渠道：{}",
                patch.platform
            )));
        };
        let mut cfg = KeepaliveConfig::load(&self.db);
        if patch.reset_to_default.unwrap_or(false) {
            cfg.channels.remove(spec.platform);
        } else {
            let entry = cfg.channels.entry(spec.platform.to_string()).or_default();
            if let Some(v) = patch.enabled {
                entry.enabled = Some(v);
            }
            if let Some(p) = patch.preset {
                entry.preset = Some(p);
                // 切换非 custom 预设时清空手工数字覆盖，让预设参数生效
                if p != KeepalivePreset::Custom {
                    entry.refresh_margin_secs = None;
                    entry.heartbeat_cadence_secs = None;
                }
            }
            if let Some(m) = patch.refresh_margin_secs {
                let lo = spec.min_margin_secs.unwrap_or(60);
                let hi = spec.max_margin_secs.unwrap_or(21600);
                entry.refresh_margin_secs = Some(m.clamp(lo, hi));
                if patch.preset.is_none() {
                    entry.preset = Some(KeepalivePreset::Custom);
                }
            }
            if let Some(c) = patch.heartbeat_cadence_secs {
                let lo = spec.min_cadence_secs.unwrap_or(600);
                let hi = spec.max_cadence_secs.unwrap_or(72 * 3600);
                entry.heartbeat_cadence_secs = Some(c.clamp(lo, hi));
                if patch.preset.is_none() {
                    entry.preset = Some(KeepalivePreset::Custom);
                }
            }
            if let Some(v) = patch.auto_resync_local {
                entry.auto_resync_local = Some(v);
            }
            if let Some(mode) = patch.quiet_hours_mode {
                if matches!(mode.as_str(), "global" | "off" | "custom") {
                    entry.quiet_hours_mode = Some(mode);
                }
            }
            if let Some(h) = patch.quiet_start_hour {
                entry.quiet_start_hour = Some(h % 24);
            }
            if let Some(h) = patch.quiet_end_hour {
                entry.quiet_end_hour = Some(h % 24);
            }
            if let Some(t) = patch.failure_threshold {
                entry.failure_threshold = Some(t.clamp(1, 10));
            }
            if let Some(cd) = patch.cooldown_secs {
                entry.cooldown_secs = Some(cd.clamp(300, 24 * 3600));
            }
            if let Some(v) = patch.daily_enabled {
                entry.daily_enabled = Some(v);
            }
            if let Some(disabled) = patch.disabled_daily_actions {
                let mut cleaned: Vec<String> = disabled
                    .into_iter()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                cleaned.sort();
                cleaned.dedup();
                entry.disabled_daily_actions = Some(cleaned);
            }
        }
        cfg = cfg.normalized();
        cfg.save(&self.db)?;
        Ok(self.keepalive_status())
    }

    /// 手动重置某渠道（或全部渠道）的熔断器与账号指数退避。
    pub fn keepalive_reset_circuit(&self, platform: Option<&str>) -> KeepaliveStatus {
        let target_plat = match platform.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match channel_spec(raw) {
                Some(spec) => Some(spec.platform),
                None => return self.keepalive_status(),
            },
            None => None,
        };
        let mut m = self
            .keepalive
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(raw) = target_plat {
            if let Some(t) = m.channels.get_mut(raw) {
                t.consecutive_failures = 0;
                t.circuit_open_until = None;
                t.circuit_open_until_iso = None;
                t.last_error = None;
            }
            let prefix = format!("{raw}:");
            m.account_backoff.retain(|k, _| !k.starts_with(&prefix));
            self.keepalive.daily_breaker.reset(Some(raw));
        } else {
            for t in m.channels.values_mut() {
                t.consecutive_failures = 0;
                t.circuit_open_until = None;
                t.circuit_open_until_iso = None;
                t.last_error = None;
            }
            m.account_backoff.clear();
            self.keepalive.daily_breaker.reset(None);
        }
        drop(m);
        self.keepalive_status()
    }

    /// 启动后台定时保活守护（幂等：同一进程只拉起一个后台循环）。
    pub fn start_keepalive_daemon(self: &Arc<Self>) {
        if self
            .keepalive
            .daemon_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let svc = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(25)).await;
            loop {
                let cfg = KeepaliveConfig::load(&svc.db);
                if cfg.enabled || cfg.daily_tasks_enabled {
                    let report = svc.run_keepalive_sweep(false, None).await;
                    if report.refreshed > 0
                        || report.heartbeats > 0
                        || report.resynced > 0
                        || report.errors > 0
                    {
                        tracing::info!(
                            checked = report.checked,
                            refreshed = report.refreshed,
                            heartbeats = report.heartbeats,
                            resynced = report.resynced,
                            errors = report.errors,
                            "全渠道保活巡检完成"
                        );
                    }
                }
                let sleep_secs = KeepaliveConfig::load(&svc.db).interval_secs;
                tokio::time::sleep(Duration::from_secs(sleep_secs)).await;
            }
        });
    }

    /// 立即执行一轮保活巡检（`platform = None` 扫全部 18 渠道；`Some(p)` 仅立即扫指定单渠道并重置其熔断）。
    pub async fn keepalive_run_now(&self, platform: Option<&str>) -> KeepaliveSweepReport {
        if let Some(p) = platform {
            let _ = self.keepalive_reset_circuit(Some(p));
        }
        self.run_keepalive_sweep(true, platform).await
    }

    /// 立即执行每日签到 / 活动领奖 / 额度同步（支持按渠道、动作与单个账号筛选，仍严格遵守代理强隔离与防吊销红线）。
    pub async fn keepalive_run_daily_now(
        &self,
        platform: Option<&str>,
        action: Option<&str>,
        account_id: Option<&str>,
    ) -> DailyTaskSweepReport {
        self.sync_account_proxies();
        let cfg = KeepaliveConfig::load(&self.db);
        let strict_isolation = outbound::strict_proxy_isolation_enabled();
        let all_providers = key_providers::list(&self.db).unwrap_or_default();
        let ide_cursor_email = self
            .cursor_login
            .current_email()
            .map(|e| e.trim().to_ascii_lowercase());
        let trimmed_plat = platform.map(str::trim).filter(|s| !s.is_empty());
        let filter_plat = match trimmed_plat {
            Some(raw) => match channel_spec(raw) {
                Some(spec) => Some(spec.platform),
                None => return DailyTaskSweepReport::default(),
            },
            None => None,
        };
        let only_action = action.map(str::trim).filter(|s| !s.is_empty());
        let only_account_id = account_id.map(str::trim).filter(|s| !s.is_empty());

        let mut total = DailyTaskSweepReport::default();
        for spec in CHANNEL_SPECS {
            if let Some(target) = filter_plat {
                if spec.platform != target {
                    continue;
                }
            }
            if daily_tasks::daily_actions_for_platform(spec.platform).is_empty() {
                continue;
            }
            let policy = cfg.resolve_channel(spec);
            if filter_plat.is_none() && only_account_id.is_none() && !policy.daily_enabled {
                continue;
            }
            let sub = daily_tasks::sweep_channel_daily_tasks(
                self,
                &all_providers,
                DailySweepContext {
                    platform: spec.platform,
                    disabled_actions: &policy.disabled_daily_actions,
                    only_action,
                    only_account_id,
                    manual_force: true,
                    strict_isolation,
                    start_hour: cfg.daily_start_hour,
                    end_hour: cfg.daily_end_hour,
                    ide_cursor_email: ide_cursor_email.as_deref(),
                },
            )
            .await;

            self.record_daily_events(spec.platform, &sub.entries);
            total.checked += sub.checked;
            total.done += sub.done;
            total.already_done += sub.already_done;
            total.skipped += sub.skipped;
            total.failed += sub.failed;
            total.entries.extend(sub.entries);
        }
        total
    }

    /// 读取持久化每日任务账本（可按平台筛选，按最新执行时间倒序）。
    pub fn keepalive_daily_ledger(&self, platform: Option<&str>) -> Vec<DailyActionLedgerEntry> {
        daily_tasks::list_ledger_entries(&self.db, platform)
    }

    fn record_daily_events(&self, platform: &str, entries: &[DailyActionLedgerEntry]) {
        if entries.is_empty() {
            return;
        }
        let specs = daily_tasks::daily_actions_for_platform(platform);
        let mut m = self
            .keepalive
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for entry in entries {
            let kind_event = specs
                .iter()
                .find(|s| s.id == entry.action_id)
                .map(|s| s.kind.event_action())
                .unwrap_or("checkin");
            let event_action = match entry.status.as_str() {
                "done" | "already_done" => kind_event,
                "error" | "auth_expired" => "error",
                _ => continue,
            };
            let mut detail = format!("{}：{}", entry.action_label, entry.summary);
            if let Some(ref bal) = entry.balance_text {
                if !detail.contains(bal) {
                    detail.push_str(&format!("（{bal}）"));
                }
            }
            m.push_event(platform, &entry.account_label, event_action, detail);
        }
    }

    async fn run_keepalive_sweep(
        &self,
        manual_force: bool,
        only_platform: Option<&str>,
    ) -> KeepaliveSweepReport {
        let filter_plat = match only_platform.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match channel_spec(raw) {
                Some(spec) => Some(spec.platform),
                None => return KeepaliveSweepReport::default(),
            },
            None => None,
        };
        if self
            .keepalive
            .sweeping
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return KeepaliveSweepReport::default();
        }
        struct SweepGuard<'a>(&'a AtomicBool);
        impl Drop for SweepGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _guard = SweepGuard(&self.keepalive.sweeping);

        self.sync_account_proxies();
        let cfg = KeepaliveConfig::load(&self.db);
        let strict_isolation = outbound::strict_proxy_isolation_enabled();
        let local_hour = current_local_hour(&self.db);
        let mut report = KeepaliveSweepReport::default();

        // 预先查一次全部 key_providers，避免 10 个内置号池重复查 SQLite。
        let all_providers = key_providers::list(&self.db).unwrap_or_default();
        // 获取当前 Cursor IDE 正在登录的邮箱，严防后台刷新烧毁 IDE 单次 RT。
        let ide_cursor_email = self
            .cursor_login
            .current_email()
            .map(|e| e.trim().to_ascii_lowercase());

        for spec in CHANNEL_SPECS {
            if let Some(target) = filter_plat {
                if spec.platform != target {
                    continue;
                }
            }
            let policy = cfg.resolve_channel(spec);
            let in_quiet_skip = !manual_force
                && cfg.is_channel_in_quiet_hours(&policy, local_hour)
                && matches!(
                    spec.strategy,
                    KeepaliveStrategy::SessionHeartbeat | KeepaliveStrategy::HealthProbe
                );
            let run_keepalive = manual_force
                || (cfg.enabled
                    && policy.enabled
                    && !self.is_channel_circuit_open(spec.platform)
                    && !in_quiet_skip);

            if run_keepalive {
                if spec.group == "subscriptions" {
                    self.sweep_subscription_channel(
                        spec,
                        &policy,
                        manual_force,
                        strict_isolation,
                        ide_cursor_email.as_deref(),
                        &mut report,
                    )
                    .await;
                } else {
                    self.sweep_builtin_pool_channel(
                        spec,
                        &policy,
                        &all_providers,
                        manual_force,
                        strict_isolation,
                        &mut report,
                    )
                    .await;
                }
            }

            // 后台自动巡检融合每日签到/活动/额度同步（独立熔断器、独立错峰窗口，绝不影响令牌保活）
            if !manual_force
                && cfg.daily_tasks_enabled
                && policy.daily_enabled
                && !daily_tasks::daily_actions_for_platform(spec.platform).is_empty()
            {
                let daily_report = daily_tasks::sweep_channel_daily_tasks(
                    self,
                    &all_providers,
                    DailySweepContext {
                        platform: spec.platform,
                        disabled_actions: &policy.disabled_daily_actions,
                        only_action: None,
                        only_account_id: None,
                        manual_force: false,
                        strict_isolation,
                        start_hour: cfg.daily_start_hour,
                        end_hour: cfg.daily_end_hour,
                        ide_cursor_email: ide_cursor_email.as_deref(),
                    },
                )
                .await;
                self.record_daily_events(spec.platform, &daily_report.entries);
            }
        }

        {
            let mut m = self
                .keepalive
                .metrics
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            m.last_sweep_at = Some(now_iso());
            m.total_refreshed += report.refreshed as u64;
            m.total_heartbeats += report.heartbeats as u64;
            m.total_resynced += report.resynced as u64;
            m.total_errors += report.errors as u64;
        }
        report
    }

    async fn sweep_subscription_channel(
        &self,
        spec: &ChannelKeepaliveSpec,
        policy: &ResolvedChannelPolicy,
        manual_force: bool,
        strict_isolation: bool,
        ide_cursor_email: Option<&str>,
        report: &mut KeepaliveSweepReport,
    ) {
        let margin = policy.refresh_margin_secs.unwrap_or(600);
        let cadence = policy.heartbeat_cadence_secs.unwrap_or(3600);
        let plat = spec.platform;
        let half_open_probe = !manual_force && self.is_channel_half_open(plat);

        match plat {
            "cursor" => {
                for a in self
                    .accounts
                    .repo
                    .list()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.archived_at.is_none())
                {
                    if !manual_force && self.is_channel_circuit_open(plat) {
                        break;
                    }
                    if ide_cursor_email.is_some_and(|em| em.eq_ignore_ascii_case(a.email.trim())) {
                        report.skipped += 1;
                        continue;
                    }
                    let id_str = a.id.to_string();
                    if !self.begin_account_check(plat, &id_str, manual_force, report) {
                        continue;
                    }
                    let outcome = if strict_isolation
                        && !outbound::has_bound_proxy_for_scope(&format!("cursor:{id_str}"))
                    {
                        SweepItemOutcome::IsolatedSkip("强隔离已拦：未绑定专属代理".into())
                    } else if a.has_refresh {
                        match self.accounts.keepalive_refresh_if_due(&a.id, margin).await {
                            Ok(true) => {
                                SweepItemOutcome::Refreshed("托管号临期静默续期成功".into())
                            }
                            Ok(false) => SweepItemOutcome::NotDue,
                            Err(e) => SweepItemOutcome::Error(format!("续期失败：{e}")),
                        }
                    } else if a.has_api_key
                        && (manual_force || self.cadence_due(&format!("cursor:{id_str}"), cadence))
                    {
                        match self.accounts.keepalive_probe_api_key(&a.id).await {
                            Ok(true) => {
                                self.mark_cadence_hit(&format!("cursor:{id_str}"));
                                SweepItemOutcome::HeartbeatOk("crsr_ 长期密钥探活健康".into())
                            }
                            Ok(false) => SweepItemOutcome::NotDue,
                            Err(e) => SweepItemOutcome::Error(format!("crsr_ 探活异常：{e}")),
                        }
                    } else {
                        SweepItemOutcome::NotDue
                    };
                    let did_probe = !matches!(
                        outcome,
                        SweepItemOutcome::NotDue | SweepItemOutcome::IsolatedSkip(_)
                    );
                    self.finish_account_outcome(plat, &id_str, &a.email, policy, outcome, report)
                        .await;
                    if half_open_probe && did_probe {
                        break;
                    }
                }
            }
            "chatgpt" => {
                for a in self
                    .chatgpt
                    .list()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.enabled)
                {
                    if !manual_force && self.is_channel_circuit_open(plat) {
                        break;
                    }
                    let id = a.id.to_string();
                    let label = a.email.clone().unwrap_or_else(|| a.account_ref.clone());
                    if !self.begin_account_check(plat, &id, manual_force, report) {
                        continue;
                    }
                    let outcome = if strict_isolation
                        && !outbound::has_bound_proxy_for_scope(&format!("chatgpt:{id}"))
                        && !outbound::has_bound_proxy_for_scope(&format!("codex:{label}"))
                    {
                        SweepItemOutcome::IsolatedSkip("强隔离已拦：未绑定专属代理".into())
                    } else if a.status == aetherhub_chatgpt::ChatGptStatus::NeedsLogin {
                        if policy.auto_resync_local {
                            match self.chatgpt.keepalive_resync_local_if_needed(&id).await {
                                Ok(true) => SweepItemOutcome::ResyncedLocal(
                                    "已从 ~/.codex/auth.json 热同步恢复".into(),
                                ),
                                Ok(false) => SweepItemOutcome::NotDue,
                                Err(e) => SweepItemOutcome::Error(format!("热同步失败：{e}")),
                            }
                        } else {
                            SweepItemOutcome::NotDue
                        }
                    } else {
                        match self.chatgpt.keepalive_refresh_if_due(&id, margin).await {
                            Ok(true) => {
                                SweepItemOutcome::Refreshed("OAuth 临期续期成功并落库".into())
                            }
                            Ok(false) => SweepItemOutcome::NotDue,
                            Err(e) => SweepItemOutcome::Error(format!("续期失败：{e}")),
                        }
                    };
                    let did_probe = !matches!(
                        outcome,
                        SweepItemOutcome::NotDue | SweepItemOutcome::IsolatedSkip(_)
                    );
                    self.finish_account_outcome(plat, &id, &label, policy, outcome, report)
                        .await;
                    if half_open_probe && did_probe {
                        break;
                    }
                }
            }
            "antigravity" => {
                for a in self
                    .antigravity
                    .list()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.enabled)
                {
                    if !manual_force && self.is_channel_circuit_open(plat) {
                        break;
                    }
                    let id = a.id.to_string();
                    let label = a.email.clone().unwrap_or_else(|| a.label.clone());
                    if !self.begin_account_check(plat, &id, manual_force, report) {
                        continue;
                    }
                    let outcome = if strict_isolation
                        && !outbound::has_bound_proxy_for_scope(&format!("antigravity:{id}"))
                    {
                        SweepItemOutcome::IsolatedSkip("强隔离已拦：未绑定专属代理".into())
                    } else if a.status == aetherhub_antigravity::AntigravityStatus::NeedsLogin {
                        if policy.auto_resync_local {
                            match self.antigravity.keepalive_resync_local_if_needed(&id).await {
                                Ok(true) => {
                                    SweepItemOutcome::ResyncedLocal("已从本机状态热同步恢复".into())
                                }
                                Ok(false) => SweepItemOutcome::NotDue,
                                Err(e) => SweepItemOutcome::Error(format!("热同步失败：{e}")),
                            }
                        } else {
                            SweepItemOutcome::NotDue
                        }
                    } else {
                        match self.antigravity.keepalive_refresh_if_due(&id, margin).await {
                            Ok(true) => {
                                SweepItemOutcome::Refreshed("Google OAuth 临期续期成功".into())
                            }
                            Ok(false) => SweepItemOutcome::NotDue,
                            Err(e) => SweepItemOutcome::Error(format!("续期失败：{e}")),
                        }
                    };
                    let did_probe = !matches!(
                        outcome,
                        SweepItemOutcome::NotDue | SweepItemOutcome::IsolatedSkip(_)
                    );
                    self.finish_account_outcome(plat, &id, &label, policy, outcome, report)
                        .await;
                    if half_open_probe && did_probe {
                        break;
                    }
                }
            }
            "claude" => {
                for a in self
                    .claude
                    .list()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.enabled)
                {
                    if !manual_force && self.is_channel_circuit_open(plat) {
                        break;
                    }
                    let id = a.id.to_string();
                    let label = a.email.clone().unwrap_or_else(|| a.label.clone());
                    if !self.begin_account_check(plat, &id, manual_force, report) {
                        continue;
                    }
                    let outcome = if strict_isolation
                        && !outbound::has_bound_proxy_for_scope(&format!("claude:{id}"))
                    {
                        SweepItemOutcome::IsolatedSkip("强隔离已拦：未绑定专属代理".into())
                    } else if a.status == aetherhub_claude::ClaudeStatus::NeedsLogin {
                        if policy.auto_resync_local {
                            match self.claude.keepalive_resync_local_if_needed(&id).await {
                                Ok(true) => SweepItemOutcome::ResyncedLocal(
                                    "已从本机 Claude CLI 凭证热同步恢复".into(),
                                ),
                                Ok(false) => SweepItemOutcome::NotDue,
                                Err(e) => SweepItemOutcome::Error(format!("热同步失败：{e}")),
                            }
                        } else {
                            SweepItemOutcome::NotDue
                        }
                    } else {
                        match self.claude.keepalive_refresh_if_due(&id, margin).await {
                            Ok(true) => {
                                SweepItemOutcome::Refreshed("OAuth 临期续期成功并落库".into())
                            }
                            Ok(false) => SweepItemOutcome::NotDue,
                            Err(e) => SweepItemOutcome::Error(format!("续期失败：{e}")),
                        }
                    };
                    let did_probe = !matches!(
                        outcome,
                        SweepItemOutcome::NotDue | SweepItemOutcome::IsolatedSkip(_)
                    );
                    self.finish_account_outcome(plat, &id, &label, policy, outcome, report)
                        .await;
                    if half_open_probe && did_probe {
                        break;
                    }
                }
            }
            "kiro" => {
                for a in self
                    .kiro
                    .list()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.enabled)
                {
                    if !manual_force && self.is_channel_circuit_open(plat) {
                        break;
                    }
                    let id = a.id.to_string();
                    let label = a.email.clone().unwrap_or_else(|| a.label());
                    if !self.begin_account_check(plat, &id, manual_force, report) {
                        continue;
                    }
                    let outcome = if strict_isolation
                        && !outbound::has_bound_proxy_for_scope(&format!("kiro:{id}"))
                    {
                        SweepItemOutcome::IsolatedSkip("强隔离已拦：未绑定专属代理".into())
                    } else if a.status == aetherhub_kiro::KiroStatus::NeedsLogin {
                        if policy.auto_resync_local {
                            match self.kiro.keepalive_resync_local_if_needed(&id).await {
                                Ok(true) => SweepItemOutcome::ResyncedLocal(
                                    "已从本机 AWS SSO 缓存热同步恢复".into(),
                                ),
                                Ok(false) => SweepItemOutcome::NotDue,
                                Err(e) => SweepItemOutcome::Error(format!("热同步失败：{e}")),
                            }
                        } else {
                            SweepItemOutcome::NotDue
                        }
                    } else {
                        match self.kiro.keepalive_refresh_if_due(&id, margin).await {
                            Ok(true) => {
                                SweepItemOutcome::Refreshed("OIDC/Social 临期续期成功".into())
                            }
                            Ok(false) => SweepItemOutcome::NotDue,
                            Err(e) => SweepItemOutcome::Error(format!("续期失败：{e}")),
                        }
                    };
                    let did_probe = !matches!(
                        outcome,
                        SweepItemOutcome::NotDue | SweepItemOutcome::IsolatedSkip(_)
                    );
                    self.finish_account_outcome(plat, &id, &label, policy, outcome, report)
                        .await;
                    if half_open_probe && did_probe {
                        break;
                    }
                }
            }
            "qoder" => {
                for a in self
                    .qoder
                    .list()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.enabled && a.has_credential())
                {
                    if !manual_force && self.is_channel_circuit_open(plat) {
                        break;
                    }
                    let id = a.id.to_string();
                    let label = a.email.clone().unwrap_or_else(|| a.label.clone());
                    if !self.begin_account_check(plat, &id, manual_force, report) {
                        continue;
                    }
                    let outcome = if strict_isolation
                        && !outbound::has_bound_proxy_for_scope(&format!("qoder:{id}"))
                    {
                        SweepItemOutcome::IsolatedSkip("强隔离已拦：未绑定专属代理".into())
                    } else {
                        match self.qoder.keepalive_refresh_if_due(&id, margin).await {
                            Ok(true) => {
                                SweepItemOutcome::Refreshed("PAT 静默换新 job_token 成功".into())
                            }
                            Ok(false) => SweepItemOutcome::NotDue,
                            Err(e) => SweepItemOutcome::Error(format!("换新失败：{e}")),
                        }
                    };
                    let did_probe = !matches!(
                        outcome,
                        SweepItemOutcome::NotDue | SweepItemOutcome::IsolatedSkip(_)
                    );
                    self.finish_account_outcome(plat, &id, &label, policy, outcome, report)
                        .await;
                    if half_open_probe && did_probe {
                        break;
                    }
                }
            }
            "zcode" => {
                for a in self
                    .zcode
                    .list()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|a| a.enabled)
                {
                    if !manual_force && self.is_channel_circuit_open(plat) {
                        break;
                    }
                    let id = a.id.to_string();
                    let label = a.label();
                    if !self.begin_account_check(plat, &id, manual_force, report) {
                        continue;
                    }
                    let cadence_key = format!("zcode:{id}");
                    let outcome = if strict_isolation
                        && !outbound::has_bound_proxy_for_scope(&format!("zcode:{id}"))
                        && !outbound::has_bound_proxy_for_scope(&format!("zcode:{label}"))
                    {
                        SweepItemOutcome::IsolatedSkip("强隔离已拦：未绑定专属代理".into())
                    } else if !manual_force && !self.cadence_due(&cadence_key, cadence) {
                        SweepItemOutcome::NotDue
                    } else {
                        match self
                            .zcode
                            .keepalive_probe_coding_plan(&id, policy.auto_resync_local)
                            .await
                        {
                            Ok(true) => {
                                self.mark_cadence_hit(&cadence_key);
                                SweepItemOutcome::HeartbeatOk("CodingPlan 探活通过".into())
                            }
                            Ok(false) => SweepItemOutcome::NotDue,
                            Err(e) => SweepItemOutcome::Error(format!("CodingPlan 探活异常：{e}")),
                        }
                    };
                    let did_probe = !matches!(
                        outcome,
                        SweepItemOutcome::NotDue | SweepItemOutcome::IsolatedSkip(_)
                    );
                    self.finish_account_outcome(plat, &id, &label, policy, outcome, report)
                        .await;
                    if half_open_probe && did_probe {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    async fn sweep_builtin_pool_channel(
        &self,
        spec: &ChannelKeepaliveSpec,
        policy: &ResolvedChannelPolicy,
        all_providers: &[KeyProvider],
        manual_force: bool,
        strict_isolation: bool,
        report: &mut KeepaliveSweepReport,
    ) {
        let plat = spec.platform;
        let margin = policy.refresh_margin_secs.unwrap_or(600);
        let cadence = policy.heartbeat_cadence_secs.unwrap_or(1500);
        let auto_resync = policy.auto_resync_local;
        let half_open_probe = !manual_force && self.is_channel_half_open(plat);

        for p in all_providers
            .iter()
            .filter(|p| p.enabled && p.api_format.builtin_pool_id() == Some(plat))
        {
            if !manual_force && self.is_channel_circuit_open(plat) {
                break;
            }
            if !self.begin_account_check(plat, &p.id, manual_force, report) {
                continue;
            }
            let scope = format!("{plat}:{}", p.id);
            let prov_scope = format!("provider:{}", p.id);
            if strict_isolation
                && !outbound::has_bound_proxy_for_scope(&scope)
                && !outbound::has_bound_proxy_for_scope(&prov_scope)
            {
                self.finish_account_outcome(
                    plat,
                    &p.id,
                    &p.name,
                    policy,
                    SweepItemOutcome::IsolatedSkip("强隔离已拦：未绑定专属代理".into()),
                    report,
                )
                .await;
                continue;
            }

            let cadence_key = format!("{plat}:{}", p.id);
            let is_codearts_pure_sts = p.api_format == ApiFormat::Codearts
                && self
                    .secrets
                    .get(&aetherhub_store::keys::key_provider_secret(&p.id))
                    .ok()
                    .flatten()
                    .is_some_and(|s| {
                        !codearts::CodeArtsCredentials::parse(s.expose()).can_refresh()
                    });
            let is_heartbeat_channel = is_codearts_pure_sts
                || matches!(
                    p.api_format,
                    ApiFormat::Doubao
                        | ApiFormat::Loomy
                        | ApiFormat::Catpaw
                        | ApiFormat::Quwork
                        | ApiFormat::Iflow
                        | ApiFormat::BailianCoding
                        | ApiFormat::OpencodeZen
                );
            if is_heartbeat_channel && !manual_force && !self.cadence_due(&cadence_key, cadence) {
                report.skipped += 1;
                continue;
            }

            let pool_out = match p.api_format {
                ApiFormat::Workbuddy => {
                    workbuddy::keepalive_workbuddy(
                        &self.db,
                        self.secrets.as_ref(),
                        p,
                        margin,
                        auto_resync,
                    )
                    .await
                }
                ApiFormat::AmazonQuick => {
                    amazon_quick::keepalive_amazon_quick(
                        &self.db,
                        self.secrets.as_ref(),
                        p,
                        margin,
                        auto_resync,
                    )
                    .await
                }
                ApiFormat::Trae => {
                    trae::keepalive_trae(&self.db, self.secrets.as_ref(), p, margin, auto_resync)
                        .await
                }
                ApiFormat::Raccoon => {
                    raccoon::keepalive_raccoon(
                        &self.db,
                        self.secrets.as_ref(),
                        p,
                        margin,
                        auto_resync,
                    )
                    .await
                }
                ApiFormat::Kimicode => {
                    kimicode::keepalive_kimicode(
                        &self.db,
                        self.secrets.as_ref(),
                        p,
                        margin,
                        auto_resync,
                    )
                    .await
                }
                ApiFormat::Codearts => {
                    // 纯 STS 号也遵循心跳周期节流；含 RT 号由内部临期窗口决定
                    codearts::keepalive_codearts(
                        &self.db,
                        self.secrets.as_ref(),
                        p,
                        margin,
                        auto_resync,
                    )
                    .await
                }
                ApiFormat::Doubao => {
                    doubao::keepalive_doubao(&self.db, self.secrets.as_ref(), p, auto_resync).await
                }
                ApiFormat::Loomy => {
                    let (out, live_models) = loomy::keepalive_loomy_with_models(
                        &self.db,
                        self.secrets.as_ref(),
                        p,
                        auto_resync,
                    )
                    .await;
                    if let Some(models) = live_models.filter(|m| !m.is_empty()) {
                        if models != p.models {
                            match aetherhub_store::key_providers::update_models(
                                &self.db, &p.id, models,
                            ) {
                                Ok(updated) => {
                                    tracing::info!(
                                        provider = %updated.name,
                                        count = updated.models.len(),
                                        "Loomy 保活顺带同步最新模型目录"
                                    );
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        provider = %p.name,
                                        %err,
                                        "Loomy 保活写回最新模型目录失败"
                                    );
                                }
                            }
                        }
                    }
                    out
                }
                ApiFormat::Catpaw => {
                    catpaw::keepalive_catpaw(&self.db, self.secrets.as_ref(), p, auto_resync).await
                }
                ApiFormat::Quwork => {
                    quwork::keepalive_quwork(&self.db, self.secrets.as_ref(), p, auto_resync).await
                }
                ApiFormat::QwenCode => {
                    qwen_code::keepalive_qwen_code(
                        &self.db,
                        self.secrets.as_ref(),
                        p,
                        margin,
                        auto_resync,
                    )
                    .await
                }
                ApiFormat::Iflow => {
                    iflow::keepalive_iflow(&self.db, self.secrets.as_ref(), p, margin, auto_resync)
                        .await
                }
                ApiFormat::BailianCoding => {
                    bailian_coding::keepalive_bailian_coding(
                        &self.db,
                        self.secrets.as_ref(),
                        p,
                        margin,
                        auto_resync,
                    )
                    .await
                }
                ApiFormat::OpencodeZen => {
                    opencode_zen::keepalive_opencode_zen(
                        &self.db,
                        self.secrets.as_ref(),
                        p,
                        margin,
                        auto_resync,
                    )
                    .await
                }
                _ => PoolKeepaliveOutcome::NotDue,
            };

            // 仅在真正成功（心跳/刷新/热同步）时才记录心跳时间戳，瞬态失败由指数退避接管而非死等 25 分钟！
            if matches!(
                pool_out,
                PoolKeepaliveOutcome::HeartbeatOk
                    | PoolKeepaliveOutcome::Refreshed
                    | PoolKeepaliveOutcome::ResyncedLocal
            ) {
                self.mark_cadence_hit(&cadence_key);
            }

            let outcome: SweepItemOutcome = pool_out.into();
            let did_probe = !matches!(
                outcome,
                SweepItemOutcome::NotDue | SweepItemOutcome::IsolatedSkip(_)
            );
            self.finish_account_outcome(plat, &p.id, &p.name, policy, outcome, report)
                .await;
            if half_open_probe && did_probe {
                break;
            }
        }
    }

    fn begin_account_check(
        &self,
        platform: &str,
        account_id: &str,
        manual_force: bool,
        report: &mut KeepaliveSweepReport,
    ) -> bool {
        report.checked += 1;
        if manual_force {
            return true;
        }
        let key = format!("{platform}:{account_id}");
        let m = self
            .keepalive
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(bo) = m.account_backoff.get(&key) {
            if bo.next_retry_at.is_some_and(|t| t > Instant::now()) {
                report.skipped += 1;
                return false;
            }
        }
        true
    }

    async fn finish_account_outcome(
        &self,
        platform: &str,
        account_id: &str,
        label: &str,
        policy: &ResolvedChannelPolicy,
        outcome: SweepItemOutcome,
        report: &mut KeepaliveSweepReport,
    ) {
        let acct_key = format!("{platform}:{account_id}");
        let mut need_stagger = false;
        let mut recovered = false;

        match outcome {
            SweepItemOutcome::NotDue => {
                report.skipped += 1;
            }
            SweepItemOutcome::IsolatedSkip(msg) => {
                report.skipped += 1;
                let mut m = self
                    .keepalive
                    .metrics
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                m.channels
                    .entry(platform.to_string())
                    .or_default()
                    .last_run_at = Some(now_iso());
                m.push_event(platform, label, "error", msg);
            }
            SweepItemOutcome::Refreshed(msg) => {
                report.refreshed += 1;
                need_stagger = true;
                recovered = true;
                self.record_success(platform, &acct_key, label, "refreshed", msg);
            }
            SweepItemOutcome::HeartbeatOk(msg) => {
                report.heartbeats += 1;
                need_stagger = true;
                self.record_success(platform, &acct_key, label, "heartbeat", msg);
            }
            SweepItemOutcome::ResyncedLocal(msg) => {
                report.resynced += 1;
                need_stagger = true;
                recovered = true;
                self.record_success(platform, &acct_key, label, "resynced", msg);
            }
            SweepItemOutcome::Error(msg) => {
                report.errors += 1;
                self.record_failure(platform, &acct_key, label, policy, msg);
            }
        }

        // 恢复即立刻清除路由冷却，让刚续期/热同步好的号马上恢复接流！
        if recovered {
            self.platform_forget(platform, label);
            if channel_spec(platform).is_some_and(|s| s.group == "pools") {
                self.platform_forget(PROVIDER, label);
            }
        }

        if need_stagger {
            stagger_jittered().await;
        }
    }

    fn record_success(
        &self,
        platform: &str,
        acct_key: &str,
        label: &str,
        action: &str,
        detail: String,
    ) {
        let mut m = self
            .keepalive
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        m.account_backoff.remove(acct_key);
        let tel = m.channels.entry(platform.to_string()).or_default();
        tel.last_run_at = Some(now_iso());
        tel.consecutive_failures = 0;
        tel.circuit_open_until = None;
        tel.circuit_open_until_iso = None;
        tel.last_error = None;
        match action {
            "refreshed" => tel.total_refreshed += 1,
            "heartbeat" => tel.total_heartbeats += 1,
            "resynced" => tel.total_resynced += 1,
            _ => {}
        }
        m.push_event(platform, label, action, detail);
    }

    fn record_failure(
        &self,
        platform: &str,
        acct_key: &str,
        label: &str,
        policy: &ResolvedChannelPolicy,
        detail: String,
    ) {
        let mut m = self
            .keepalive
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 账号级指数退避：15m → 30m → 60m → 120m → 240m 上限
        let bo = m.account_backoff.entry(acct_key.to_string()).or_default();
        bo.consecutive_failures = bo.consecutive_failures.saturating_add(1);
        let exp_shift = bo.consecutive_failures.saturating_sub(1).min(4);
        let backoff_secs = (900u64 << exp_shift).min(4 * 3600);
        bo.next_retry_at = Some(Instant::now() + Duration::from_secs(backoff_secs));

        // 通道级熔断器
        let now = Instant::now();
        let tel = m.channels.entry(platform.to_string()).or_default();
        let was_open = tel.circuit_open_until.is_some_and(|until| until > now);
        tel.last_run_at = Some(now_iso());
        tel.total_errors += 1;
        tel.consecutive_failures = tel.consecutive_failures.saturating_add(1);
        tel.last_error = Some(detail.clone());
        let tripped = tel.consecutive_failures >= policy.failure_threshold && !was_open;
        if tripped {
            tel.circuit_open_until = Some(now + Duration::from_secs(policy.cooldown_secs));
            tel.circuit_open_until_iso = Some(future_iso(policy.cooldown_secs));
        }

        m.push_event(platform, label, "error", detail);
        if tripped {
            m.push_event(
                platform,
                label,
                "circuit",
                format!(
                    "连续失败 {} 次，已自动熔断冷却 {} 分钟（可随时手动重置）",
                    policy.failure_threshold,
                    policy.cooldown_secs / 60
                ),
            );
        }
    }

    fn is_channel_circuit_open(&self, platform: &str) -> bool {
        let m = self
            .keepalive
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        m.channels
            .get(platform)
            .and_then(|t| t.circuit_open_until)
            .is_some_and(|until| until > Instant::now())
    }

    fn is_channel_half_open(&self, platform: &str) -> bool {
        let now = Instant::now();
        let m = self
            .keepalive
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        m.channels
            .get(platform)
            .and_then(|t| t.circuit_open_until)
            .is_some_and(|until| until <= now)
    }

    fn cadence_due(&self, key: &str, cadence_secs: u64) -> bool {
        let m = self
            .keepalive
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match m.last_cadence_hit.get(key) {
            None => true,
            Some(prev) => prev.elapsed() >= Duration::from_secs(cadence_secs),
        }
    }

    fn mark_cadence_hit(&self, key: &str) {
        let mut m = self
            .keepalive
            .metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        m.last_cadence_hit.insert(key.to_string(), Instant::now());
    }

    /// 统计各渠道的 `(live_enabled_ids, total_count)`（供视图统计与账本过滤已删除/停用账号）。
    fn channel_account_inventory(&self) -> HashMap<&'static str, (HashSet<String>, usize)> {
        let mut out: HashMap<&'static str, (HashSet<String>, usize)> = HashMap::new();
        if let Ok(list) = self.accounts.repo.list() {
            let live: Vec<_> = list
                .into_iter()
                .filter(|a| a.archived_at.is_none())
                .collect();
            let total = live.len();
            let enabled: HashSet<String> = live
                .into_iter()
                .filter(|a| a.has_refresh || a.has_api_key)
                .map(|a| a.id.to_string())
                .collect();
            out.insert("cursor", (enabled, total));
        }
        if let Ok(list) = self.chatgpt.list() {
            let total = list.len();
            let enabled: HashSet<String> = list
                .into_iter()
                .filter(|a| a.enabled)
                .map(|a| a.id.to_string())
                .collect();
            out.insert("chatgpt", (enabled, total));
        }
        if let Ok(list) = self.antigravity.list() {
            let total = list.len();
            let enabled: HashSet<String> = list
                .into_iter()
                .filter(|a| a.enabled)
                .map(|a| a.id.to_string())
                .collect();
            out.insert("antigravity", (enabled, total));
        }
        if let Ok(list) = self.claude.list() {
            let total = list.len();
            let enabled: HashSet<String> = list
                .into_iter()
                .filter(|a| a.enabled)
                .map(|a| a.id.to_string())
                .collect();
            out.insert("claude", (enabled, total));
        }
        if let Ok(list) = self.kiro.list() {
            let total = list.len();
            let enabled: HashSet<String> = list
                .into_iter()
                .filter(|a| a.enabled)
                .map(|a| a.id.to_string())
                .collect();
            out.insert("kiro", (enabled, total));
        }
        if let Ok(list) = self.qoder.list() {
            let total = list.len();
            let enabled: HashSet<String> = list
                .into_iter()
                .filter(|a| a.enabled)
                .map(|a| a.id.to_string())
                .collect();
            out.insert("qoder", (enabled, total));
        }
        if let Ok(list) = self.zcode.list() {
            let total = list.len();
            let enabled: HashSet<String> = list
                .into_iter()
                .filter(|a| a.enabled)
                .map(|a| a.id.to_string())
                .collect();
            out.insert("zcode", (enabled, total));
        }
        if let Ok(providers) = key_providers::list(&self.db) {
            for p in providers {
                if let Some(plat) = p.api_format.builtin_pool_id() {
                    let e = out.entry(plat).or_insert_with(|| (HashSet::new(), 0));
                    e.1 += 1;
                    if p.enabled {
                        e.0.insert(p.id);
                    }
                }
            }
        }
        out
    }
}

fn current_local_hour(db: &Db) -> u8 {
    db.read(|conn| {
        conn.query_row(
            "SELECT CAST(strftime('%H', 'now', 'localtime') AS INTEGER)",
            [],
            |r| r.get::<_, i64>(0),
        )
    })
    .ok()
    .map(|h| (h.rem_euclid(24)) as u8)
    .unwrap_or_else(|| OffsetDateTime::now_utc().hour())
}

fn future_iso(add_secs: u64) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().saturating_add(add_secs))
        .unwrap_or(0) as i64;
    OffsetDateTime::from_unix_timestamp(ts)
        .ok()
        .and_then(|dt| {
            dt.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(now_iso)
}

async fn stagger_jittered() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let ms = 250 + (nanos % 651);
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_21_channels_registered_and_workbuddy_margin_hard_clamped() {
        assert_eq!(CHANNEL_SPECS.len(), 21);
        assert!(channel_spec("qwen-code").is_some());
        assert!(channel_spec("iflow").is_some());
        assert!(channel_spec("bailian-coding").is_some());
        assert!(channel_spec("opencode-zen").is_some());
        let db = Db::open_in_memory().unwrap();
        let mut cfg = KeepaliveConfig::load(&db);
        cfg.channels.insert(
            "workbuddy".into(),
            ChannelKeepaliveOverride {
                refresh_margin_secs: Some(3600), // 试图配成 1 小时提前刷
                ..Default::default()
            },
        );
        cfg.save(&db).unwrap();
        let loaded = KeepaliveConfig::load(&db);
        let wb = channel_spec("workbuddy").unwrap();
        let pol = loaded.resolve_channel(wb);
        // 严守防吊销红线：WorkBuddy 必须被硬钳位到 <= 180s
        assert_eq!(pol.refresh_margin_secs, Some(180));
    }

    #[test]
    fn quiet_hours_handles_overnight_and_daytime_ranges() {
        let overnight = QuietHoursConfig {
            enabled: true,
            start_hour: 23,
            end_hour: 7,
        };
        assert!(overnight.is_quiet_at(23));
        assert!(overnight.is_quiet_at(3));
        assert!(!overnight.is_quiet_at(7));
        assert!(!overnight.is_quiet_at(15));

        let daytime = QuietHoursConfig {
            enabled: true,
            start_hour: 2,
            end_hour: 6,
        };
        assert!(daytime.is_quiet_at(2));
        assert!(daytime.is_quiet_at(5));
        assert!(!daytime.is_quiet_at(6));
        assert!(!daytime.is_quiet_at(1));
    }

    #[test]
    fn presets_adjust_channel_margins_and_cadences_within_safe_bounds() {
        let mut cfg = KeepaliveConfig::default();
        let ag = channel_spec("antigravity").unwrap();
        let db = channel_spec("doubao").unwrap();

        cfg.preset = KeepalivePreset::Conservative;
        assert_eq!(cfg.resolve_channel(ag).refresh_margin_secs, Some(400));
        assert_eq!(cfg.resolve_channel(db).heartbeat_cadence_secs, Some(2250));
        assert!(!cfg.resolve_channel(db).auto_resync_local);

        cfg.preset = KeepalivePreset::Active;
        assert_eq!(cfg.resolve_channel(ag).refresh_margin_secs, Some(900));
        assert_eq!(cfg.resolve_channel(db).heartbeat_cadence_secs, Some(1000));
        assert!(cfg.resolve_channel(db).auto_resync_local);
    }

    #[test]
    fn legacy_keepalive_config_defaults_daily_tasks_cleanly() {
        let legacy_json = r#"{"enabled":true,"autoResyncLocal":true,"intervalSecs":300}"#;
        let cfg: KeepaliveConfig = serde_json::from_str(legacy_json).unwrap();
        assert!(!cfg.daily_tasks_enabled);
        assert_eq!(cfg.daily_start_hour, 8);
        assert_eq!(cfg.daily_end_hour, 22);

        let wb = channel_spec("workbuddy").unwrap();
        let pol = cfg.resolve_channel(wb);
        assert!(pol.daily_enabled);
        assert!(pol.disabled_daily_actions.is_empty());

        let doubao = channel_spec("doubao").unwrap();
        assert!(cfg.resolve_channel(doubao).daily_enabled);

        let codearts = channel_spec("codearts").unwrap();
        assert!(cfg.resolve_channel(codearts).daily_enabled);

        let kimicode = channel_spec("kimicode").unwrap();
        assert!(cfg.resolve_channel(kimicode).daily_enabled);

        let qwen_code = channel_spec("qwen-code").unwrap();
        assert!(cfg.resolve_channel(qwen_code).daily_enabled);

        let iflow = channel_spec("iflow").unwrap();
        assert!(cfg.resolve_channel(iflow).daily_enabled);

        let bailian_coding = channel_spec("bailian-coding").unwrap();
        assert!(cfg.resolve_channel(bailian_coding).daily_enabled);

        let opencode_zen = channel_spec("opencode-zen").unwrap();
        assert!(cfg.resolve_channel(opencode_zen).daily_enabled);

        let catpaw = channel_spec("catpaw").unwrap();
        assert!(!cfg.resolve_channel(catpaw).daily_enabled);
    }

    fn test_gateway_for_keepalive() -> Arc<GatewayService> {
        use crate::service::SubscriptionServices;
        use aetherhub_accounts::AccountsService;
        use aetherhub_antigravity::AntigravityService;
        use aetherhub_chatgpt::ChatGptService;
        use aetherhub_claude::ClaudeService;
        use aetherhub_cursor::Cursor;
        use aetherhub_gemini_web::GeminiWebService;
        use aetherhub_kiro::KiroService;
        use aetherhub_mesh::{MeshConfig, MeshService};
        use aetherhub_qoder::QoderService;
        use aetherhub_store::{SecretStore, SqliteSecrets};
        use aetherhub_zcode::ZcodeService;

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(dir.path().join("keepalive.db")).unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let cursor = Arc::new(Cursor::at(dir.path().join("cursor")));
        let accounts = Arc::new(AccountsService::new(db.clone(), secrets.clone()));
        let subs = SubscriptionServices {
            chatgpt: Arc::new(ChatGptService::new(db.clone(), secrets.clone())),
            kiro: Arc::new(KiroService::new(db.clone(), secrets.clone())),
            zcode: Arc::new(ZcodeService::new(db.clone(), secrets.clone())),
            qoder: Arc::new(QoderService::new(db.clone(), secrets.clone())),
            claude: Arc::new(ClaudeService::new(db.clone(), secrets.clone())),
            antigravity: Arc::new(AntigravityService::new(db.clone(), secrets.clone())),
            gemini_web: Arc::new(GeminiWebService::new(db.clone(), secrets.clone())),
            mesh: Arc::new(MeshService::new(MeshConfig::default())),
        };
        std::mem::forget(dir);
        Arc::new(GatewayService::with_services(
            db, secrets, cursor, accounts, subs,
        ))
    }

    #[tokio::test]
    async fn unknown_platform_never_wipes_circuits_and_circuit_event_fires_once() {
        let svc = test_gateway_for_keepalive();
        let wb = channel_spec("workbuddy").unwrap();
        let mut pol = KeepaliveConfig::default().resolve_channel(wb);
        pol.failure_threshold = 2;
        pol.cooldown_secs = 600;

        // 1. Failure #1 -> closed; #2 -> opens and emits 1 "circuit" event; #3 -> already open, no duplicate "circuit"
        svc.record_failure("workbuddy", "workbuddy:a1", "WB-1", &pol, "err1".into());
        assert!(!svc.is_channel_circuit_open("workbuddy"));
        svc.record_failure("workbuddy", "workbuddy:a2", "WB-2", &pol, "err2".into());
        assert!(svc.is_channel_circuit_open("workbuddy"));
        svc.record_failure("workbuddy", "workbuddy:a3", "WB-3", &pol, "err3".into());
        assert!(svc.is_channel_circuit_open("workbuddy"));

        let st = svc.keepalive_status();
        let circuit_events = st
            .recent_events
            .iter()
            .filter(|e| e.platform == "workbuddy" && e.action == "circuit")
            .count();
        assert_eq!(
            circuit_events, 1,
            "circuit event must fire only on closed->open transition"
        );

        // 2. Unknown platform in reset/sweep must return early without wiping workbuddy's open circuit
        let _ = svc.keepalive_reset_circuit(Some("nonexistent_platform_xyz"));
        assert!(
            svc.is_channel_circuit_open("workbuddy"),
            "unknown platform must not wipe all channel circuits"
        );
        let sweep = svc
            .run_keepalive_sweep(true, Some("nonexistent_platform_xyz"))
            .await;
        assert_eq!(sweep.checked, 0);

        // 3. Valid platform resets cleanly
        let _ = svc.keepalive_reset_circuit(Some("workbuddy"));
        assert!(!svc.is_channel_circuit_open("workbuddy"));
    }
}
