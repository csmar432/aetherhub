//! 编排：起停 / 状态 / 设置 / 当前用哪个号。Tauri 层只跟它打交道。
//!
//! 网关**默认关闭**，由用户点开（ARCHITECTURE §3.4：可整体拆卸，坏了只影响网关）。开着的时候是一个
//! 常驻的 `127.0.0.1` 监听；关掉就是把监听收掉，所有在途请求随之结束。
//!
//! 本地口令（api key）是必填的：所有客户端都有对应的环境变量可以填；有它，本机别的进程就不能
//! 顺手用你的号。第一次起服务时随机生成，
//! 进 `SecretStore`，界面上显式点「显示」才给看——它不算上游凭证，但也没必要常驻在界面上。

use crate::channel::{self, Capability, Channel, ChannelId, ChannelRegistry, Channels};
use crate::channel_store::{default_multiplier_bps, ChannelStore, StoredChannel};
use crate::inference::StreamConfig;
use crate::lane::{
    ChannelMembers, CursorLoginSource, Lane, LaneSnapshot, LoginReader, Member, PlatformAccount,
    RelayLane, Roster, Source, StoredAccountsSource, SubscriptionAccounts,
};
use crate::ledger::{Ledger, RecentRequest, UsageSummary};
use crate::media::{MediaJob, MediaJobs};
use crate::platform::{self, PLATFORMS};
use crate::priority::{build_routing_matrix, ModelRoutingRow, RoutingPolicy};
use crate::provider::{self, ProviderLane};
use crate::reqlog::{LogEntry, RequestLog};
use crate::routes::{self, ClientRoute, ClientRoutes};
use crate::server::{self, Gateway};
use crate::sub_keys::{
    KeyRing, SubKeyCreated, SubKeyInput, SubKeyPatch, SubKeyStatement, SubKeyStore, SubKeyView,
};
use crate::subscriptions::{self, MemberGate};
use crate::upstream::CursorUpstream;
use aetherhub_accounts::AccountsService;
use aetherhub_antigravity::AntigravityService;
use aetherhub_chatgpt::ChatGptService;
use aetherhub_claude::ClaudeService;
use aetherhub_core::{AppError, ErrorCode, Result, Secret};
use aetherhub_gemini_web::GeminiWebService;
use aetherhub_kiro::KiroService;
use aetherhub_qoder::QoderService;
use aetherhub_store::keys::SecretRef;
use aetherhub_store::{settings, Db, SecretStore};
use aetherhub_zcode::ZcodeService;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::SystemTime;
use tokio::sync::oneshot;

pub const SETTING_PORT: &str = "gateway.port";
pub const SETTING_BIND_HOST: &str = "gateway.bind_host";
pub const SETTING_AUTOSTART: &str = "gateway.autostart";
pub const SETTING_FORCE_MODEL: &str = "gateway.force_model";
pub const SETTING_DEFAULT_CHANNEL: &str = "gateway.default_channel";
pub const SETTING_PROXY_URL: &str = "gateway.proxy_url";
pub const SETTING_PUBLIC_URL: &str = "gateway.public_url";
/// 按客户端的路由（`routes::ClientRoutes` 的 JSON）。
pub const SETTING_CLIENT_ROUTES: &str = "gateway.client_routes";
/// 多厂商模型路由与优先级策略（`priority::RoutingPolicy` 的 JSON）。
pub const SETTING_ROUTING_POLICY: &str = "gateway.routing_policy";
const SECRET_API_KEY: &str = "gateway/api_key";
pub const DEFAULT_PORT: u16 = 8787;
pub const DEFAULT_BIND_HOST: &str = "127.0.0.1";
/// 端口被占时往后最多试这么多个。端口不是用户该操心的事：占了就自动换一个，换到的那个
/// **落库**成新设置——地址稳定下来，客户端里抄过的配置才不会每次开机都失效。
const PORT_PROBE_SPAN: u16 = 40;

fn default_bind_host() -> String {
    DEFAULT_BIND_HOST.to_string()
}

/// 校验并规范化监听地址。空串回到默认 `127.0.0.1`；兼容 `[::1]` / `[::]` 方括号写法。
pub fn normalize_bind_host(raw: &str) -> std::result::Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_BIND_HOST.to_string());
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let ip: std::net::IpAddr = unbracketed.parse().map_err(|_| {
        format!(
            "监听地址「{trimmed}」不是合法 IP（例如 127.0.0.1 仅本机、0.0.0.0 所有网卡或内网 IP）"
        )
    })?;
    Ok(ip.to_string())
}

/// 把实际绑定的 `SocketAddr` 转成本机客户端（游乐场、测一下、一键接入）可直接连接的 HTTP 基地址。
/// 当监听 `0.0.0.0` 或 `::` 时，客户端连接目标收敛到 `127.0.0.1` / `[::1]`。
pub fn client_base_url(addr: SocketAddr) -> String {
    let ip = match addr.ip() {
        std::net::IpAddr::V4(v4) if v4.is_unspecified() => {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        }
        std::net::IpAddr::V6(v6) if v6.is_unspecified() => {
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        }
        other => other,
    };
    format!("http://{}", SocketAddr::new(ip, addr.port()))
}

/// Cursor 通道打上游时贴的 `x-cursor-client-type`。**不是设置**：早先界面上有过 CLI / IDE / Sand
/// 三选一，其中 `sand` 那一档实际是「换成 Grok Bot 凭证、旁路整个号池」，和 Sand 补丁同名却不是
/// 一回事，用户分不清；`ide` 与 `cli` 之间也没有量过任何差别。现在钉死一个，网关只回答
/// 「拿号池的号、讲标准方言」这一件事。
pub const CLIENT_TYPE: &str = crate::inference::DEFAULT_CLIENT_TYPE;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GatewaySettings {
    pub port: u16,
    /// 网关监听 IP：桌面端默认 `127.0.0.1`（仅本机），服务端可设 `0.0.0.0` 或内网网卡 IP。
    /// 改动后重启网关生效。
    #[serde(default = "default_bind_host")]
    pub bind_host: String,
    /// 应用启动时自动开网关。
    pub autostart: bool,
    /// 强制所有请求发这个上游模型（空 = 不强制）。
    ///
    /// 给「账号只开得了某一档」的情形：便宜号常常只能跑 `auto`，而 Claude Code 会
    /// 客户端校验模型名、不认识 `auto`。让客户端继续报它认识的名字、由网关换成账号
    /// 真能跑的那个。改写用户要的模型是件该由他自己点头的事，所以默认关。
    pub force_model: Option<String>,
    /// 裸名 / 空模型走哪条通道。出厂 `cursor`。改了立刻生效，不用重启网关。
    pub default_channel: String,
    /// 可选的出站本地代理（`http://`、`https://`、`socks5://`、`socks5h://`）。留空则直连。
    /// 改了立刻对所有通道生效，不用重启网关。
    #[serde(default)]
    pub proxy_url: Option<String>,
    /// 可选的对外公网 / 反向代理基地址（如 `https://gw.example.com`）。留空则只用本机监听地址。
    #[serde(default)]
    pub public_url: Option<String>,
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            bind_host: default_bind_host(),
            autostart: false,
            force_model: None,
            default_channel: channel::CURSOR.to_string(),
            proxy_url: None,
            public_url: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsPatch {
    pub port: Option<u16>,
    /// `Some("")` = 恢复 `127.0.0.1`；`None` = 不动。
    pub bind_host: Option<String>,
    pub autostart: Option<bool>,
    /// `Some("")` / `Some("  ")` = 清空；`None` = 不动。
    pub force_model: Option<String>,
    pub default_channel: Option<String>,
    /// `Some("")` / `Some("  ")` = 清空回直连；`None` = 不动。
    pub proxy_url: Option<String>,
    /// `Some("")` / `Some("  ")` = 清空公网地址；`None` = 不动。
    #[serde(default)]
    pub public_url: Option<String>,
}

pub type GatewaySettingsPatch = SettingsPatch;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningInfo {
    pub addr: String,
    pub base_url: String,
    pub started_at: String,
}

/// 一条用户建的通道在状态快照里的样子：谁在队里、此刻能不能接、报哪些模型。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelSnapshot {
    pub id: ChannelId,
    /// 号和后端来自哪个平台：账号页的页签、通道卡上的图标都按它。
    pub platform: &'static str,
    pub label: &'static str,
    pub vendor: &'static str,
    /// 通道计费倍率基点（`10_000 = 1.0x`）。
    #[serde(default = "default_multiplier_bps")]
    pub multiplier_bps: u32,
    /// 用户挑进这条通道的号（按加进来的顺序）。`lane` 说的是它们此刻的状态。
    pub members: Vec<Member>,
    /// 有没有号能接聊天。
    pub ready: bool,
    /// 有没有号能接媒体（生图 / 生视频）。没有媒体能力的通道恒为 false。
    pub media_ready: bool,
    pub lane: LaneSnapshot,
    pub chat_models: Vec<String>,
    pub image_models: Vec<String>,
    pub video_models: Vec<String>,
    pub prefixes: Vec<&'static str>,
}

pub type ChannelView = ChannelSnapshot;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayStatus {
    pub running: Option<RunningInfo>,
    pub settings: GatewaySettings,
    /// 改了设置但还没重启网关，界面提示「重启生效」。
    pub restart_needed: bool,
    pub api_key_set: bool,
    /// Cursor 标准对话中转的平台级停用原因。号池仍原样保留；已有路由不会静默改投别家。
    pub cursor_inference_unavailable_reason: Option<&'static str>,
    /// Cursor 通道的接力队。
    pub lane: LaneSnapshot,
    /// 用户建的通道（订阅平台的、供应商的），按用户排的顺序。
    pub channels: Vec<ChannelSnapshot>,
    /// 最近的异步媒体任务（生视频），新的在前。
    pub media_jobs: Vec<MediaJob>,
    /// 按客户端的路由。接入页看它知道每个客户端此刻走哪条通道、哪个模型。
    pub routes: ClientRoutes,
}

struct Running {
    addr: SocketAddr,
    started_at: SystemTime,
    /// 起服务时用的设置；和当前设置比对得出 `restart_needed`。
    settings: GatewaySettings,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

/// 新建一条通道。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelInput {
    pub platform: String,
    /// 前缀（`{id}/{模型}` 里那一段）。空着就按平台名起一个没人用的。
    #[serde(default)]
    pub id: Option<String>,
    /// 给人看的名字。空着就用平台名。
    #[serde(default)]
    pub label: Option<String>,
    /// 挑进来的号（平台账号表里的主键；供应商是供应商 id）。可以一个都不挑，之后再加。
    #[serde(default)]
    pub members: Vec<String>,
    /// 通道计费倍率基点（`10_000 = 1.0x`）。
    #[serde(default = "default_multiplier_bps")]
    pub multiplier_bps: u32,
}

impl Default for ChannelInput {
    fn default() -> Self {
        Self {
            platform: String::new(),
            id: None,
            label: None,
            members: Vec::new(),
            multiplier_bps: default_multiplier_bps(),
        }
    }
}

/// 改一条通道。前缀建好之后不能改：客户端配置里写的就是它。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelPatch {
    #[serde(default)]
    pub label: Option<String>,
    /// 整份换掉成员。`None` = 不动。
    #[serde(default)]
    pub members: Option<Vec<String>>,
    /// 改通道计费倍率基点。`None` = 不动。
    #[serde(default)]
    pub multiplier_bps: Option<u32>,
}

/// 建通道、往通道里挑号时列的一个号。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PlatformAccountView {
    pub id: String,
    pub label: String,
    /// 账号自己的开关：关掉 = 暂停，它在哪条通道里都不接请求。
    pub enabled: bool,
    /// 此刻能不能出流量：开着、有凭证、没被判失效。
    pub usable: bool,
    /// 它已经在哪几条通道里。
    pub channels: Vec<String>,
}

/// 统一全平台聚合号池中的单个账号条目（供前端聚合号池面板一键勾选参战）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedPoolAccount {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub usable: bool,
    pub enrolled: bool,
    pub cooled: bool,
    pub cooling_secs: Option<u64>,
    pub tier: Option<String>,
    pub quota_pct: Option<f64>,
    pub bound_proxy_node_id: Option<String>,
    pub pinned_machine_id: Option<String>,
    pub grokbot_eligible: bool,
}

/// 统一全平台聚合号池中的单个平台分组。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedPlatformPool {
    pub platform: String,
    pub label: String,
    pub channel_id: String,
    pub ready: bool,
    pub enrolled_count: usize,
    pub total_count: usize,
    pub accounts: Vec<UnifiedPoolAccount>,
}

/// 一键批量锁定独立 64 位固定机器码结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoPinOutcome {
    pub pinned: usize,
    pub already_pinned: usize,
    pub total: usize,
}

/// 单个新导入/登录账号的风控隔离落地结果（专属代理绑定 + 64 位独立机器码）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountIsolationOutcome {
    pub bound_proxy_node_id: Option<String>,
    pub pinned_machine_id: Option<String>,
}

/// 全渠道模型目录批量同步结果（供启动后台刷新与手动「刷新全部目录」共用）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogRefreshOutcome {
    pub refreshed_pools: usize,
    pub refreshed_providers: usize,
    pub total_models: usize,
    pub errors: Vec<String>,
}

/// 号队表里的一格：号队本身，和造它时那条通道的平台、成员表（认出「同名但已经是另一条」用）。
struct LaneSlot {
    platform: String,
    members: Arc<ChannelMembers>,
    lane: ChannelLane,
}

/// 一条用户建的通道背后的号队。服务层要拿它出快照、指定当前号、清冷却。
#[derive(Clone)]
enum ChannelLane {
    Relay(Arc<RelayLane>),
    Provider(Arc<ProviderLane>),
}

impl ChannelLane {
    fn snapshot(&self) -> LaneSnapshot {
        match self {
            ChannelLane::Relay(l) => l.snapshot(),
            ChannelLane::Provider(l) => l.snapshot(),
        }
    }

    fn set_current(&self, label: &str) {
        match self {
            ChannelLane::Relay(l) => l.set_current(label),
            ChannelLane::Provider(l) => l.prefer(label),
        }
    }

    fn reset(&self) {
        match self {
            ChannelLane::Relay(l) => l.reset(),
            ChannelLane::Provider(l) => l.reset(),
        }
    }

    fn forget(&self, label: &str) {
        match self {
            ChannelLane::Relay(l) => l.forget(label),
            ChannelLane::Provider(l) => l.forget(label),
        }
    }

    fn as_lane(&self) -> Arc<dyn Lane> {
        match self {
            ChannelLane::Relay(l) => l.clone(),
            ChannelLane::Provider(l) => l.clone(),
        }
    }
}

/// 应用里那几份订阅号服务。
///
/// 收成一个结构体而不是继续往 [`GatewayService::with_services`] 上加参数：平台还会再加，
/// 八个位置参数的调用点已经没人看得懂谁是谁了。
pub struct SubscriptionServices {
    pub chatgpt: Arc<ChatGptService>,
    pub kiro: Arc<KiroService>,
    pub zcode: Arc<ZcodeService>,
    pub qoder: Arc<QoderService>,
    pub claude: Arc<ClaudeService>,
    pub antigravity: Arc<AntigravityService>,
    pub gemini_web: Arc<GeminiWebService>,
    pub mesh: Arc<aetherhub_mesh::MeshService>,
}

pub struct GatewayService {
    pub(crate) db: Arc<Db>,
    pub(crate) secrets: Arc<dyn SecretStore>,
    /// 订阅号服务。它们的号只有网关这一个用途，进不进队看账号自己的开关，不走 `roster`。
    pub(crate) chatgpt: Arc<ChatGptService>,
    pub(crate) kiro: Arc<KiroService>,
    pub(crate) zcode: Arc<ZcodeService>,
    pub(crate) qoder: Arc<QoderService>,
    pub(crate) claude: Arc<ClaudeService>,
    pub(crate) antigravity: Arc<AntigravityService>,
    pub(crate) gemini_web: Arc<GeminiWebService>,
    mesh: Arc<aetherhub_mesh::MeshService>,
    mesh_lane: Arc<dyn crate::lane::Lane>,
    /// 哪些号进接力队。跨启停都是同一份，落库。
    roster: Arc<Roster>,
    /// Cursor 正登着的号。设置页改目录时换读者，接力队还是这一份。
    pub(crate) cursor_login: Arc<CursorLoginSource>,
    /// 托管的 Cursor 号。号队已经通过 `StoredAccountsSource` 用着它；这里再留一份，
    /// 是因为出图门禁要问「有没有号带 Grok Bot 权限」。
    pub(crate) accounts: Arc<AccountsService>,
    /// Cursor 通道的接力队。接力状态（当前号、冷却）跨启停保留。
    lane: Arc<RelayLane>,
    /// Grok Bot（Cursor Sand）独立接力队：共享同一份 `roster`，但 `max_inflight = 1` 且用 `sand` 额度视图，
    /// 彻底杜绝同号多并发共用同一个 `legacyAgentId` 串话。
    grokbot_lane: Arc<RelayLane>,
    /// 所有内置独立号池接力队（WorkBuddy / 豆包 / Loomy / QuWork / 商汤小浣熊 / Kimi Code / CodeArts / Trae / CatPaw / Amazon Quick / Copilot），跨 rebuild 保留冷却与重置状态。
    builtin_lanes: HashMap<&'static str, Arc<ProviderLane>>,
    /// 用户建的通道（平台 + 前缀 + 挑进来的号）。
    pub(crate) store: Arc<ChannelStore>,
    /// 分发子密钥存储与 `KeyRing` 内存鉴权环（与在途 `Gateway` 共用同一把锁）。
    sub_keys: Arc<SubKeyStore>,
    keyring: Arc<RwLock<KeyRing>>,
    /// 每条用户建的通道自己的号队，按通道 id 记，和 Cursor 的互不混。
    lanes: Mutex<HashMap<String, LaneSlot>>,
    running: Mutex<Option<Running>>,
    /// 请求账本。跨启停同一份——它记的是历史，不是运行态。
    ledger: Arc<Ledger>,
    /// 异步媒体任务登记簿。
    media_jobs: Arc<MediaJobs>,
    /// 用户指定的默认通道。跟正在听的 `ChannelRegistry` 共用这一把锁。
    default_channel: Arc<RwLock<String>>,
    /// 可选的对外公网地址。跟正在听的 `Gateway` 共用这一把锁。
    public_url: Arc<RwLock<Option<String>>>,
    /// 按客户端的路由。跟正在听的网关共用这一把锁，改了不用重启。
    routes: Arc<RwLock<ClientRoutes>>,
    /// 多厂商模型路由与优先级策略。跟正在听的 `ChannelRegistry` 共用这一把锁，改了立刻生效。
    routing_policy: Arc<RwLock<RoutingPolicy>>,
    /// 最近请求的明细（只在内存里）。跨启停同一份。
    log: Arc<RequestLog>,
    /// 通道表：状态快照、模型目录、正在听的网关、Mesh 出借共用这一张，第一次要时才装。
    channels: Arc<OnceLock<Channels>>,
    /// 装 Cursor 通道用的配置：起网关时按当前设置更新。
    cursor_cfg: RwLock<StreamConfig>,
    /// 全渠道后台保活守护运行态。
    pub(crate) keepalive: crate::keepalive::KeepaliveRuntime,
    /// 串行化 `apply_account_isolation` 与 `auto_pin_missing_machine_ids`，
    /// 防止并发批量导入（如 `Promise.allSettled`）丢弃机器码写入或打偏 `"__auto__"` 节点均衡计数。
    isolation_lock: Mutex<()>,
}

impl GatewayService {
    /// 把出站代理同步给网关自己与全部 8 个上游账号/平台服务。
    fn propagate_proxy(&self, proxy: Option<String>) {
        let _ = crate::outbound::set_outbound_proxy(proxy.clone());
        self.chatgpt.set_proxy(proxy.clone());
        self.kiro.set_proxy(proxy.clone());
        self.antigravity.set_proxy(proxy.clone());
        self.qoder.set_proxy(proxy.clone());
        self.accounts.set_proxy(proxy.clone());
        self.claude.set_proxy(proxy.clone());
        self.zcode.set_proxy(proxy.clone());
        aetherhub_gemini_web::set_outbound_proxy(proxy);
        self.sync_account_proxies();
    }

    /// 将持久化在 `aetherhub_store::proxy_nodes` 里的「账号 → 代理节点」映射同步到出站客户端池。
    /// 除了按 `account.id` 索引外，同时把各平台账号的 `label` / `email` / `account_ref` 别名写入查找表，
    /// 以精确命中 `codex` / `antigravity` / `grok` 等通道传入 `http_client_for_account` 的 `scope_key`。
    pub fn sync_account_proxies(&self) {
        #[cfg(test)]
        let _test_guard = crate::outbound::TEST_PROXY_MAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // 只保留带 `platform:` 前缀的绑定键，丢弃 `resolved_proxy_map` 中的裸账号键，杜绝跨平台代理串流。
        let mut map: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
        for (raw_k, url) in aetherhub_store::proxy_nodes::resolved_proxy_map(&self.db) {
            let Some((raw_plat, raw_acc)) = raw_k.split_once(':') else {
                continue;
            };
            let plat = raw_plat.trim().to_ascii_lowercase();
            let acc = raw_acc.trim().to_ascii_lowercase();
            if plat.is_empty() || acc.is_empty() {
                continue;
            }
            map.insert(format!("{plat}:{acc}"), url.clone());
            if plat == "chatgpt" {
                map.entry(format!("codex:{acc}"))
                    .or_insert_with(|| url.clone());
            } else if plat == "codex" {
                map.entry(format!("chatgpt:{acc}"))
                    .or_insert_with(|| url.clone());
            }
        }
        let key_provs = aetherhub_store::key_providers::list(&self.db).unwrap_or_default();
        for p in &key_provs {
            let plat = p.api_format.builtin_pool_id().unwrap_or("provider");
            let id_lower = p.id.trim().to_ascii_lowercase();
            // 兼容既可能绑在 `provider:<id>` 也可能绑在 `<plat>:<id>` 的记录。
            if !map.contains_key(&format!("{plat}:{id_lower}")) {
                if let Some(url) = map.get(&format!("provider:{id_lower}")).cloned() {
                    map.insert(format!("{plat}:{id_lower}"), url);
                }
            } else if plat != "provider" && !map.contains_key(&format!("provider:{id_lower}")) {
                if let Some(url) = map.get(&format!("{plat}:{id_lower}")).cloned() {
                    map.insert(format!("provider:{id_lower}"), url);
                }
            }
        }
        let mut add_alias = |platform: &str, id: &str, alias: &str| {
            let plat = platform.trim().to_ascii_lowercase();
            let id_lower = id.trim().to_ascii_lowercase();
            let key = format!("{plat}:{id_lower}");
            let Some(url) = map.get(&key).cloned() else {
                return;
            };
            let a = alias.trim().to_ascii_lowercase();
            if a.is_empty() {
                return;
            }
            map.insert(format!("{plat}:{a}"), url.clone());
            if plat == "chatgpt" {
                map.insert(format!("codex:{a}"), url);
            } else if plat == "codex" {
                map.insert(format!("chatgpt:{a}"), url);
            }
        };
        if let Ok(list) = self.chatgpt.list() {
            for a in list {
                let id = a.id.to_string();
                add_alias("chatgpt", &id, &a.account_ref);
                if let Some(ref em) = a.email {
                    add_alias("chatgpt", &id, em);
                }
            }
        }
        if let Ok(list) = self.antigravity.list() {
            for a in list {
                let id = a.id.to_string();
                add_alias("antigravity", &id, &a.label);
                add_alias("antigravity", &id, &a.account_ref);
                if let Some(ref em) = a.email {
                    add_alias("antigravity", &id, em);
                }
            }
        }
        if let Ok(list) = self.claude.list() {
            for a in list {
                let id = a.id.to_string();
                add_alias("claude", &id, &a.label);
                add_alias("claude", &id, &a.account_ref);
                if let Some(ref em) = a.email {
                    add_alias("claude", &id, em);
                }
            }
        }
        if let Ok(list) = self.kiro.list() {
            for a in list {
                let id = a.id.to_string();
                add_alias("kiro", &id, &a.label);
                add_alias("kiro", &id, &a.account_ref);
                if let Some(ref em) = a.email {
                    add_alias("kiro", &id, em);
                }
            }
        }
        if let Ok(list) = self.accounts.repo.list() {
            for a in list {
                let id = a.id.to_string();
                add_alias("cursor", &id, &a.email);
            }
        }
        if let Ok(list) = self.zcode.list() {
            for a in list {
                let id = a.id.to_string();
                add_alias("zcode", &id, &a.label());
                add_alias("zcode", &id, &a.account_ref);
            }
        }
        if let Ok(list) = self.qoder.list() {
            for a in list {
                let id = a.id.to_string();
                add_alias("qoder", &id, &a.label());
                add_alias("qoder", &id, &a.account_ref);
                if let Some(ref em) = a.email {
                    add_alias("qoder", &id, em);
                }
            }
        }
        if let Ok(list) = self.gemini_web.list() {
            for a in list {
                let id = a.id.to_string();
                add_alias("gemini-web", &id, &a.label);
                add_alias("gemini-web", &id, &a.account_ref);
                if let Some(ref em) = a.email {
                    add_alias("gemini-web", &id, em);
                }
            }
        }
        for p in &key_provs {
            let plat = p.api_format.builtin_pool_id().unwrap_or("provider");
            add_alias(plat, &p.id, &p.name);
            add_alias("provider", &p.id, &p.name);
        }
        crate::outbound::set_account_proxy_map(map);

        // 同步全部 18 渠道的 64 位固定机器码到 outbound 运行态查找表（按 platform:alias 命名空间展开，不向裸键回灌）
        let pins = self
            .routing_policy
            .read()
            .map(|p| p.account_machine_pins.clone())
            .unwrap_or_default();
        let mut base_pins: HashMap<String, String> = HashMap::new();
        for (raw_k, pin) in &pins {
            let k = raw_k.trim().to_ascii_lowercase();
            let v = pin.trim().to_string();
            if !k.is_empty() && !v.is_empty() {
                base_pins.insert(k, v);
            }
        }
        let mut pin_map: HashMap<String, String> = base_pins.clone();
        let mut expand_pin = |platform: &str, id: &str, aliases: &[&str]| {
            let candidates = std::iter::once(id).chain(aliases.iter().copied());
            let mut found: Option<String> = None;
            // 先查带平台命名空间的精确键，避免跨平台误命中。
            for c in candidates.clone() {
                let norm = c.trim().to_ascii_lowercase();
                if norm.is_empty() {
                    continue;
                }
                let hit = base_pins
                    .get(&format!("{platform}:{norm}"))
                    .or_else(|| {
                        if platform == "chatgpt" {
                            base_pins.get(&format!("codex:{norm}"))
                        } else if platform == "codex" {
                            base_pins.get(&format!("chatgpt:{norm}"))
                        } else if provider::builtin_pool_spec(platform).is_some() {
                            base_pins.get(&format!("provider:{norm}"))
                        } else {
                            None
                        }
                    })
                    .cloned();
                if let Some(p) = hit {
                    found = Some(p);
                    break;
                }
            }
            // 再回退兼容旧库里的裸键（只查原始持久化表 `base_pins`，不受其他平台展开污染）。
            if found.is_none() {
                for c in candidates.clone() {
                    let norm = c.trim().to_ascii_lowercase();
                    if norm.is_empty() {
                        continue;
                    }
                    if let Some(p) = base_pins.get(&norm).cloned() {
                        found = Some(p);
                        break;
                    }
                }
            }
            if let Some(pin) = found {
                for c in candidates {
                    let norm = c.trim().to_ascii_lowercase();
                    if norm.is_empty() {
                        continue;
                    }
                    pin_map.insert(format!("{platform}:{norm}"), pin.clone());
                    if platform == "chatgpt" {
                        pin_map.insert(format!("codex:{norm}"), pin.clone());
                    }
                    if provider::builtin_pool_spec(platform).is_some() {
                        pin_map
                            .entry(format!("provider:{norm}"))
                            .or_insert_with(|| pin.clone());
                    }
                }
            }
        };
        if let Ok(list) = self.accounts.repo.list() {
            for a in list {
                let id = a.id.to_string();
                expand_pin("cursor", &id, &[a.email.as_str()]);
            }
        }
        if let Ok(list) = self.chatgpt.list() {
            for a in list {
                let id = a.id.to_string();
                let em = a.email.as_deref().unwrap_or("");
                expand_pin("chatgpt", &id, &[a.account_ref.as_str(), em]);
            }
        }
        if let Ok(list) = self.antigravity.list() {
            for a in list {
                let id = a.id.to_string();
                let em = a.email.as_deref().unwrap_or("");
                expand_pin(
                    "antigravity",
                    &id,
                    &[a.label.as_str(), a.account_ref.as_str(), em],
                );
            }
        }
        if let Ok(list) = self.claude.list() {
            for a in list {
                let id = a.id.to_string();
                let em = a.email.as_deref().unwrap_or("");
                expand_pin(
                    "claude",
                    &id,
                    &[a.label.as_str(), a.account_ref.as_str(), em],
                );
            }
        }
        if let Ok(list) = self.kiro.list() {
            for a in list {
                let id = a.id.to_string();
                let lbl = a.label();
                let em = a.email.as_deref().unwrap_or("");
                expand_pin("kiro", &id, &[lbl.as_str(), a.account_ref.as_str(), em]);
            }
        }
        if let Ok(list) = self.qoder.list() {
            for a in list {
                let id = a.id.to_string();
                let em = a.email.as_deref().unwrap_or("");
                expand_pin(
                    "qoder",
                    &id,
                    &[a.label.as_str(), a.account_ref.as_str(), em],
                );
            }
        }
        if let Ok(list) = self.zcode.list() {
            for a in list {
                let id = a.id.to_string();
                let lbl = a.label();
                expand_pin("zcode", &id, &[lbl.as_str(), a.account_ref.as_str()]);
            }
        }
        for p in &key_provs {
            let plat = p.api_format.builtin_pool_id().unwrap_or("provider");
            expand_pin(plat, &p.id, &[p.name.as_str()]);
        }
        crate::outbound::set_account_machine_pins(pin_map);
    }

    /// 当前的通道表。见 `channels` 字段。
    fn view(&self) -> Arc<ChannelRegistry> {
        self.slot().load()
    }

    fn slot(&self) -> &Channels {
        self.channels
            .get_or_init(|| Channels::new(self.build_registry()))
    }

    /// 通道变了（建 / 改名 / 删 / 起网关换了配置）：整张重装，并同步当前代理设置。
    pub(crate) fn rebuild(&self) {
        self.propagate_proxy(self.settings().proxy_url);
        if let Some(slot) = self.channels.get() {
            slot.store(self.build_registry());
        }
    }

    fn parse_mesh_fallback_request(
        parsed: &serde_json::Value,
        effective_model: &str,
    ) -> crate::normalized::ChatRequest {
        let messages = if let Some(arr) = parsed.get("messages").and_then(|v| v.as_array()) {
            arr.iter()
                .map(|m| {
                    let role_str = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
                    let role = match role_str {
                        "system" => crate::normalized::Role::System,
                        "assistant" => crate::normalized::Role::Assistant,
                        "tool" => crate::normalized::Role::Tool,
                        _ => crate::normalized::Role::User,
                    };
                    let text = if let Some(s) = m.get("content").and_then(|c| c.as_str()) {
                        s.to_string()
                    } else if let Some(blocks) = m.get("content").and_then(|c| c.as_array()) {
                        blocks
                            .iter()
                            .filter_map(|b| {
                                if b.get("type").and_then(|t| t.as_str()) == Some("text") {
                                    b.get("text").and_then(|t| t.as_str())
                                } else {
                                    None
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        String::new()
                    };

                    let mut tool_calls = Vec::new();
                    if let Some(calls) = m.get("tool_calls").and_then(|v| v.as_array()) {
                        for tc in calls {
                            let id = tc
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("call_0")
                                .to_string();
                            let name = tc
                                .pointer("/function/name")
                                .and_then(|v| v.as_str())
                                .or_else(|| tc.get("name").and_then(|v| v.as_str()))
                                .unwrap_or("")
                                .to_string();
                            let arguments = tc
                                .pointer("/function/arguments")
                                .and_then(|v| v.as_str())
                                .or_else(|| tc.get("arguments").and_then(|v| v.as_str()))
                                .unwrap_or("{}")
                                .to_string();
                            if !name.is_empty() {
                                tool_calls.push(crate::normalized::ToolCall {
                                    id,
                                    name,
                                    arguments,
                                });
                            }
                        }
                    }

                    let mut tool_results = Vec::new();
                    if role == crate::normalized::Role::Tool {
                        let tool_call_id = m
                            .get("tool_call_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let tool_name = m
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        tool_results.push(crate::normalized::ToolResult {
                            tool_call_id,
                            tool_name,
                            text: text.clone(),
                            is_error: false,
                            images: Vec::new(),
                        });
                    }

                    crate::normalized::Message {
                        role,
                        text: if role == crate::normalized::Role::Tool {
                            String::new()
                        } else {
                            text
                        },
                        images: Vec::new(),
                        tool_calls,
                        tool_results,
                        reasoning: Vec::new(),
                    }
                })
                .collect()
        } else {
            vec![]
        };

        let tools = if let Some(arr) = parsed.get("tools").and_then(|v| v.as_array()) {
            arr.iter()
                .filter_map(|t| {
                    let name = t
                        .pointer("/function/name")
                        .and_then(|v| v.as_str())
                        .or_else(|| t.get("name").and_then(|v| v.as_str()))?;
                    let description = t
                        .pointer("/function/description")
                        .and_then(|v| v.as_str())
                        .or_else(|| t.get("description").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .to_string();
                    let parameters = t
                        .pointer("/function/parameters")
                        .cloned()
                        .or_else(|| t.get("parameters").cloned())
                        .unwrap_or(serde_json::json!({}));
                    Some(crate::normalized::ToolDef {
                        name: name.to_string(),
                        description,
                        parameters,
                        grammar: false,
                        namespace: None,
                    })
                })
                .collect()
        } else {
            vec![]
        };

        crate::normalized::ChatRequest {
            model: effective_model.to_string(),
            messages,
            tools,
            ..Default::default()
        }
    }

    pub fn new(
        db: Arc<Db>,
        secrets: Arc<dyn SecretStore>,
        cursor: Arc<aetherhub_cursor::Cursor>,
        accounts: Arc<AccountsService>,
        chatgpt: Arc<ChatGptService>,
    ) -> Self {
        let kiro = Arc::new(KiroService::new(db.clone(), secrets.clone()));
        let zcode = Arc::new(ZcodeService::new(db.clone(), secrets.clone()));
        let qoder = Arc::new(QoderService::new(db.clone(), secrets.clone()));
        let claude = Arc::new(ClaudeService::new(db.clone(), secrets.clone()));
        let antigravity = Arc::new(AntigravityService::new(db.clone(), secrets.clone()));
        let gemini_web = Arc::new(GeminiWebService::new(db.clone(), secrets.clone()));
        let mesh_cfg = aetherhub_store::settings::get_or(
            &db,
            "mesh.config",
            aetherhub_mesh::MeshConfig::default(),
        );
        let db_mesh = db.clone();
        let on_mesh_save: aetherhub_mesh::MeshSaveHook = Arc::new(move |cfg| {
            if let Err(e) = aetherhub_store::settings::set(&db_mesh, "mesh.config", cfg) {
                tracing::warn!(error = ?e, "Failed to persist mesh config to sqlite");
            }
        });
        let mesh = Arc::new(aetherhub_mesh::MeshService::with_persistence(
            mesh_cfg,
            Some(on_mesh_save),
        ));
        Self::with_services(
            db,
            secrets,
            cursor,
            accounts,
            SubscriptionServices {
                chatgpt,
                kiro,
                zcode,
                qoder,
                claude,
                antigravity,
                gemini_web,
                mesh,
            },
        )
    }

    /// 与应用其余部分共用同一份订阅号服务（账号页改了开关，网关这边立刻看得到）。
    pub fn with_services(
        db: Arc<Db>,
        secrets: Arc<dyn SecretStore>,
        cursor: Arc<aetherhub_cursor::Cursor>,
        accounts: Arc<AccountsService>,
        subs: SubscriptionServices,
    ) -> Self {
        let SubscriptionServices {
            chatgpt,
            kiro,
            zcode,
            qoder,
            claude,
            antigravity,
            gemini_web,
            mesh,
        } = subs;
        let mesh_lane: Arc<dyn crate::lane::Lane> =
            Arc::new(crate::lane::StaticLane::new(crate::lane::Credential {
                label: "mesh-peer".to_string(),
                access_token: String::new(),
                identity: crate::identity::DeviceIdentity::derived("mesh-peer"),
            }));
        let settings = read_settings(&db);
        let roster = Arc::new(Roster::load(db.clone()));
        let (cursor_login, lane) = build_lane(cursor, accounts.clone(), roster.clone());
        let grokbot_sources: Vec<Arc<dyn Source>> = vec![
            cursor_login.clone(),
            Arc::new(StoredAccountsSource::new(accounts.clone(), "sand")),
        ];
        let grokbot_lane =
            Arc::new(RelayLane::new(grokbot_sources, roster.clone()).with_max_inflight(1));
        let mut builtin_lanes: HashMap<&'static str, Arc<ProviderLane>> = HashMap::new();
        for spec in provider::BUILTIN_POOL_SPECS {
            builtin_lanes.insert(
                spec.id,
                Arc::new(ProviderLane::with_format(
                    db.clone(),
                    secrets.clone(),
                    spec.format,
                    spec.prefixes,
                )),
            );
        }
        let cursor_accounts = accounts;
        let store = Arc::new(ChannelStore::load(db.clone()));
        let initial_master = secrets
            .get(&SecretRef::from_raw(SECRET_API_KEY))
            .ok()
            .flatten()
            .map(|s| s.expose().to_string());
        let sub_keys = Arc::new(SubKeyStore::load(
            db.clone(),
            secrets.clone(),
            initial_master,
        ));
        let keyring = sub_keys.keyring();
        let ledger = Arc::new(Ledger::new(db.clone()));
        if let Err(err) = ledger.prune() {
            tracing::warn!(%err, "裁剪网关请求账本失败");
        }
        let media_jobs = Arc::new(MediaJobs::new(db.clone()));
        media_jobs.prune();
        let default_channel = Arc::new(RwLock::new(settings.default_channel.clone()));
        let public_url = Arc::new(RwLock::new(settings.public_url.clone()));
        let routes = Arc::new(RwLock::new(read_routes(&db)));
        let initial_policy = read_routing_policy(&db);
        crate::outbound::set_strict_proxy_isolation(initial_policy.strict_proxy_isolation);
        let routing_policy = Arc::new(RwLock::new(initial_policy));
        // 通道表在第一次要时才装（见 `channels` 字段）；Mesh 钩子和服务层拿的是同一个槽。
        let channels: Arc<OnceLock<Channels>> = Arc::new(OnceLock::new());

        // 注册 Mesh 真实调用执行钩子（外部对等节点经隧道调本机通道时触发真实推理）。
        // 出借的是用户建的通道：按通道 id 在当前通道表里找号队和后端，平台不用一个个列。
        let mesh_for_hook = mesh.clone();
        let channels_hook = channels.clone();
        let ledger_hook = ledger.clone();
        let mesh_invoke_hook: aetherhub_mesh::tunnel::client::MeshInvokeHook = Arc::new(
            move |channel_id, model, payload_json, outbound_tx, stream_id| {
                let mesh_inst = mesh_for_hook.clone();
                let channels = channels_hook.clone();
                let ledger = ledger_hook.clone();

                Box::pin(async move {
                    let run_impl = async {
                        // 1. 严格检查本地 Host 开放配置与模型共享白名单
                        mesh_inst
                            .is_channel_and_model_allowed(&channel_id, &model)
                            .await
                            .map_err(|e| format!("Mesh 外部调用鉴权拒绝: {e}"))?;

                        // 2. 清洗模型前缀：只剥掉**通道自己的** `channel_id/`。
                        // 以前无条件去掉第一段，供应商的模型 id 本身带斜杠（`openai/gpt-oss-120b`
                        // 这类）就被误剥成 `gpt-oss-120b`，上游报模型不存在。
                        let effective_model = match model.split_once('/') {
                            Some((head, rest)) if head.eq_ignore_ascii_case(&channel_id) => {
                                rest.to_string()
                            }
                            _ => model.clone(),
                        };

                        let parsed: serde_json::Value = serde_json::from_str(&payload_json)
                            .map_err(|e| format!("解析请求体失败: {e}"))?;

                        // 优先识别方言并恢复完整的 ChatRequest (包含 messages、tools 等高级调用)
                        let is_anthropic_flavor = parsed.get("anthropic_version").is_some()
                            || parsed.pointer("/tools/0/input_schema").is_some()
                            || parsed.get("system").is_some();

                        let mut chat_req = if is_anthropic_flavor {
                            if let Ok(pr) = crate::inbound::parse::parse_request(
                                crate::inbound::Dialect::AnthropicMessages,
                                &parsed,
                                None,
                            ) {
                                pr.request
                            } else if let Ok(pr) = crate::inbound::parse::parse_request(
                                crate::inbound::Dialect::OpenAiChat,
                                &parsed,
                                None,
                            ) {
                                pr.request
                            } else {
                                Self::parse_mesh_fallback_request(&parsed, &effective_model)
                            }
                        } else if let Ok(pr) = crate::inbound::parse::parse_request(
                            crate::inbound::Dialect::OpenAiChat,
                            &parsed,
                            None,
                        ) {
                            pr.request
                        } else if let Ok(pr) = crate::inbound::parse::parse_request(
                            crate::inbound::Dialect::AnthropicMessages,
                            &parsed,
                            None,
                        ) {
                            pr.request
                        } else {
                            Self::parse_mesh_fallback_request(&parsed, &effective_model)
                        };
                        chat_req.model = effective_model.clone();

                        // 出借的是用户建的一条通道：在当前通道表里按 id 找它的号队和后端。
                        // 通道被删了（或这台机器从没建过这条）就明确拒绝，不拿别的通道顶上。
                        let (lane, upstream): (Arc<dyn Lane>, Arc<dyn crate::upstream::Upstream>) = {
                            let reg = channels
                                .get()
                                .map(Channels::load)
                                .ok_or_else(|| "本机网关的通道表还没装好，稍后再试".to_string())?;
                            let ch = reg
                                .get(&channel_id.trim().to_ascii_lowercase())
                                .filter(|ch| ch.id != channel::CURSOR && ch.id != channel::MESH)
                                .ok_or_else(|| format!("本机没有这条通道：{channel_id}"))?;
                            if let Some(reason) = ch.gate.unavailable_reason() {
                                return Err(reason.to_string());
                            }
                            (ch.lane.clone(), ch.upstream.clone())
                        };

                        let mut last_err: Option<String> = None;
                        let switch_on_upstream = lane.switch_helps_on_upstream_error();

                        for attempt in 1..=3 {
                            let cred = match lane.acquire(&effective_model).await {
                                Ok(c) => c,
                                Err(e) => {
                                    let err_msg = format!("获取本地通道凭据失败: {e}");
                                    return Err(last_err.unwrap_or(err_msg));
                                }
                            };

                            let tx = outbound_tx.clone();
                            let emitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
                            let emitted_clone = emitted.clone();
                            let mut sink = move |d: crate::normalized::Delta| {
                                if !matches!(
                                    d,
                                    crate::normalized::Delta::Headers(_)
                                        | crate::normalized::Delta::ThinkingSignature(_)
                                ) {
                                    emitted_clone.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                                match d {
                                    crate::normalized::Delta::Text(t) => {
                                        let _ = tx.try_send(
                                            aetherhub_mesh::protocol::TunnelFrame::Delta {
                                                stream_id,
                                                text: t,
                                                is_thinking: false,
                                            },
                                        );
                                    }
                                    crate::normalized::Delta::Thinking(t) => {
                                        let _ = tx.try_send(
                                            aetherhub_mesh::protocol::TunnelFrame::Delta {
                                                stream_id,
                                                text: t,
                                                is_thinking: true,
                                            },
                                        );
                                    }
                                    _ => {}
                                }
                            };

                            let started = std::time::Instant::now();
                            let result = upstream.stream(&cred, &chat_req, &mut sink).await;
                            // 借出去的请求花的是这台机器自己的号的额度：照实记进账本，出借方才看得到别人用了多少。
                            ledger.record_lent(
                                &channel_id,
                                &cred.label,
                                &effective_model,
                                match &result {
                                    Ok(done) => crate::ledger::LentOutcome::Served(done),
                                    Err(e) => crate::ledger::LentOutcome::Failed(e),
                                },
                                started.elapsed().as_millis() as u64,
                            );
                            match &result {
                                Ok(res) => {
                                    lane.report(
                                        &cred,
                                        &effective_model,
                                        crate::lane::Outcome::Ok(&res.usage),
                                    );
                                    let tool_calls_wire = if res.tool_calls.is_empty() {
                                        None
                                    } else {
                                        Some(
                                            res.tool_calls
                                                .iter()
                                                .map(|tc| aetherhub_mesh::protocol::ToolCallWire {
                                                    id: tc.id.clone(),
                                                    name: tc.name.clone(),
                                                    arguments: tc.arguments.clone(),
                                                })
                                                .collect(),
                                        )
                                    };
                                    let finish_reason_str = if !res.tool_calls.is_empty() {
                                        "tool_use".to_string()
                                    } else {
                                        res.finish_reason.as_str().to_string()
                                    };
                                    let _ = outbound_tx
                                        .send(aetherhub_mesh::protocol::TunnelFrame::Finish {
                                            stream_id,
                                            total_tokens: Some(res.usage.output_tokens),
                                            finish_reason: Some(finish_reason_str),
                                            tool_calls: tool_calls_wire,
                                            thinking_signature: res.thinking_signature.clone(),
                                        })
                                        .await;
                                    return Ok(());
                                }
                                Err(e) => {
                                    lane.report(
                                        &cred,
                                        &effective_model,
                                        crate::lane::Outcome::Err(e),
                                    );
                                    if !emitted.load(std::sync::atomic::Ordering::Relaxed)
                                        && attempt < 3
                                        && (e.kind.blames_account()
                                            || (switch_on_upstream
                                                && matches!(
                                                    e.kind,
                                                    crate::error::UpstreamKind::Upstream
                                                        | crate::error::UpstreamKind::Timeout
                                                )))
                                    {
                                        tracing::info!(
                                            account = %cred.label,
                                            model = %effective_model,
                                            status = e.status,
                                            attempt,
                                            "Mesh 本地回环调用的通道账号报错，换号重试 (第 {attempt} 次)"
                                        );
                                        last_err =
                                            Some(format!("本地通道上游执行错误: {}", e.message));
                                        continue;
                                    }
                                    return Err(format!("本地通道上游执行错误: {}", e.message));
                                }
                            }
                        }

                        Err(last_err.unwrap_or_else(|| "所有账号重试均失败".to_string()))
                    };

                    let res: std::result::Result<(), String> = run_impl.await;
                    if let Err(ref err_msg) = res {
                        tracing::error!(%err_msg, "Mesh 本地调用执行失败");
                        let _ = outbound_tx
                            .send(aetherhub_mesh::protocol::TunnelFrame::Error {
                                stream_id,
                                code: "500".to_string(),
                                message: err_msg.clone(),
                            })
                            .await;
                    }
                    res
                })
            },
        );

        let lane = Arc::new(lane);

        // 注册 Mesh 全双工原生 RPC 钩子（支持 `cursor` 原生 Connect-RPC 以及 `chatgpt` 原生 Codex Responses / Compact）。
        type FallbackChatGptPair = (Arc<dyn Lane>, Arc<dyn crate::upstream::Upstream>);
        let cursor_lane_for_bidi: Arc<dyn Lane> = lane.clone();
        let channels_for_bidi = channels.clone();
        let chatgpt_for_bidi = chatgpt.clone();
        let fallback_chatgpt_bidi: Arc<OnceLock<FallbackChatGptPair>> = Arc::new(OnceLock::new());
        let ledger_for_bidi = ledger.clone();
        let mesh_bidi_hook: aetherhub_mesh::tunnel::MeshBidiHook =
            Arc::new(move |channel_id, model, path, headers, req_rx| {
                let cursor_lane = cursor_lane_for_bidi.clone();
                let channels = channels_for_bidi.clone();
                let chatgpt = chatgpt_for_bidi.clone();
                let fallback_chatgpt = fallback_chatgpt_bidi.clone();
                let ledger = ledger_for_bidi.clone();
                Box::pin(async move {
                    if channel_id.eq_ignore_ascii_case(channel::CURSOR) {
                        return crate::cursor::native_relay::serve_lender_cursor_bidi(
                            cursor_lane,
                            ledger,
                            path,
                            headers,
                            req_rx,
                        )
                        .await;
                    }

                    let cid = channel_id.trim().to_ascii_lowercase();
                    let effective_model = match model.split_once('/') {
                        Some((head, rest)) if head.eq_ignore_ascii_case(&cid) => rest.to_string(),
                        _ => model.clone(),
                    };

                    if let Some(reg) = channels.get().map(Channels::load) {
                        if let Some(ch) = reg.get(&cid).filter(|ch| ch.platform == channel::CHATGPT)
                        {
                            if ch.gate.unavailable_reason().is_none() {
                                return crate::mesh::codex_bidi::serve_lender_codex_bidi(
                                    ch.id.to_string(),
                                    effective_model,
                                    ch.lane.clone(),
                                    ch.upstream.clone(),
                                    Some(ledger),
                                    path,
                                    headers,
                                    req_rx,
                                )
                                .await;
                            }
                        }
                        if cid == channel::CHATGPT {
                            if let Some(ch) = reg.extras().find(|ch| {
                                ch.platform == channel::CHATGPT
                                    && ch.gate.unavailable_reason().is_none()
                            }) {
                                return crate::mesh::codex_bidi::serve_lender_codex_bidi(
                                    ch.id.to_string(),
                                    effective_model,
                                    ch.lane.clone(),
                                    ch.upstream.clone(),
                                    Some(ledger),
                                    path,
                                    headers,
                                    req_rx,
                                )
                                .await;
                            }
                        }
                    }

                    if cid == channel::CHATGPT {
                        let (cg_lane, cg_up) = fallback_chatgpt.get_or_init(|| {
                            let l: Arc<dyn Lane> =
                                Arc::new(subscriptions::subscription_lane(chatgpt.clone()));
                            let u: Arc<dyn crate::upstream::Upstream> =
                                Arc::new(crate::codex::CodexUpstream::new(
                                    crate::codex::CodexConfig::default(),
                                    Some(chatgpt.clone()),
                                ));
                            (l, u)
                        });
                        return crate::mesh::codex_bidi::serve_lender_codex_bidi(
                            channel::CHATGPT.to_string(),
                            effective_model,
                            cg_lane.clone(),
                            cg_up.clone(),
                            Some(ledger),
                            path,
                            headers,
                            req_rx,
                        )
                        .await;
                    }

                    Err(format!("通道 [{channel_id}] 不支持原生二进制全双工 RPC"))
                })
            });

        let channels_for_catalog = channels.clone();
        let chatgpt_for_catalog = chatgpt.clone();
        let mesh_catalog_hook: aetherhub_mesh::MeshCatalogHook = Arc::new(move |channel_id| {
            let cid = channel_id.trim().to_ascii_lowercase();
            if let Some(reg) = channels_for_catalog.get().map(Channels::load) {
                if let Some(ch) = reg.get(&cid) {
                    let models = ch.gate.models(channel::Capability::Chat);
                    if !models.is_empty() {
                        return models;
                    }
                }
            }
            if cid == channel::CHATGPT {
                return subscriptions::chatgpt_chat_models(&chatgpt_for_catalog);
            }
            Vec::new()
        });

        mesh.set_invoke_hook(Some(mesh_invoke_hook));
        mesh.set_bidi_hook(Some(mesh_bidi_hook));
        mesh.set_catalog_hook(Some(mesh_catalog_hook));

        let svc = Self {
            db,
            secrets,
            chatgpt,
            kiro,
            zcode,
            qoder,
            claude,
            antigravity,
            gemini_web,
            mesh: mesh.clone(),
            mesh_lane: mesh_lane.clone(),
            roster,
            cursor_login,
            accounts: cursor_accounts,
            lane,
            grokbot_lane,
            builtin_lanes,
            store,
            sub_keys,
            keyring,
            lanes: Mutex::new(HashMap::new()),
            running: Mutex::new(None),
            ledger,
            media_jobs,
            default_channel,
            public_url,
            routes,
            routing_policy,
            log: Arc::new(RequestLog::new()),
            channels,
            cursor_cfg: RwLock::new(StreamConfig::default()),
            keepalive: crate::keepalive::KeepaliveRuntime::default(),
            isolation_lock: Mutex::new(()),
        };
        svc.propagate_proxy(settings.proxy_url);
        let _ = svc.slot();
        svc
    }

    // ---------- 通道表 ----------

    /// 这个平台的账号服务（订阅平台）。供应商不走这里。
    fn subscription(&self, platform_id: &str) -> Option<Arc<dyn SubscriptionAccounts>> {
        let svc: Arc<dyn SubscriptionAccounts> = match platform_id {
            channel::CHATGPT => self.chatgpt.clone(),
            channel::KIRO => self.kiro.clone(),
            channel::ZCODE => self.zcode.clone(),
            channel::QODER => self.qoder.clone(),
            channel::CLAUDE => self.claude.clone(),
            channel::ANTIGRAVITY => self.antigravity.clone(),
            channel::GEMINI_WEB => self.gemini_web.clone(),
            _ => return None,
        };
        Some(svc)
    }

    const GEMINI_WEB_UNAVAILABLE_REASON: &'static str =
        "Gemini 网页协议已下线，请改用 antigravity/ 本地 OAuth 通道或 Google AI Studio 官方 API。";

    /// 平台出厂的那条通道（id、前缀都是平台的），号队用给的这一条。
    fn platform_channel(&self, platform_id: &str, lane: &ChannelLane) -> Option<Channel> {
        let dyn_lane = lane.as_lane();
        let ch = match (platform_id, lane) {
            (channel::CHATGPT, _) => subscriptions::chatgpt_channel(dyn_lane, self.chatgpt.clone()),
            (channel::KIRO, _) => subscriptions::kiro_channel(dyn_lane, self.kiro.clone()),
            (channel::ZCODE, _) => subscriptions::zcode_channel(dyn_lane, self.zcode.clone()),
            (channel::QODER, _) => subscriptions::qoder_channel(dyn_lane, self.qoder.clone()),
            (channel::CLAUDE, _) => subscriptions::claude_channel(dyn_lane, self.claude.clone()),
            (channel::ANTIGRAVITY, _) => {
                subscriptions::antigravity_channel(dyn_lane, self.antigravity.clone())
            }
            (channel::GEMINI_WEB, _) => channel::tombstone_channel(
                channel::GEMINI_WEB,
                channel::GEMINI_WEB,
                "Gemini Web",
                &["gemini-web/", "gweb/"],
                Self::GEMINI_WEB_UNAVAILABLE_REASON,
            ),
            (channel::PROVIDER, ChannelLane::Provider(l)) => {
                provider::provider_channel(l.clone(), self.db.clone())
            }
            _ => return None,
        };
        Some(ch)
    }

    /// 这条通道的号队；没有就新建一条（同名通道删了重建、换了平台，也算新的）。
    fn lane_for(&self, ch: &StoredChannel) -> Option<ChannelLane> {
        let mut lanes = self.lanes.lock().expect("channel lanes");
        if let Some(slot) = lanes.get(&ch.id) {
            if slot.platform == ch.platform && Arc::ptr_eq(&slot.members, &ch.members) {
                return Some(slot.lane.clone());
            }
        }
        let lane = if ch.platform == channel::PROVIDER {
            ChannelLane::Provider(Arc::new(ProviderLane::bound(
                self.db.clone(),
                self.secrets.clone(),
                ch.members.clone(),
            )))
        } else {
            let accounts = self.subscription(&ch.platform)?;
            ChannelLane::Relay(Arc::new(subscriptions::channel_lane(
                accounts,
                ch.members.clone(),
            )))
        };
        lanes.insert(
            ch.id.clone(),
            LaneSlot {
                platform: ch.platform.clone(),
                members: ch.members.clone(),
                lane: lane.clone(),
            },
        );
        Some(lane)
    }

    /// 装一整张通道表：Cursor（结构上的底）→ 用户建的通道（按用户排的顺序）→ Mesh；
    /// 再给还没建通道的平台、删掉的通道各立一块墓碑。门禁和号队都是现查的，
    /// 加号 / 关号 / 拉到新目录都不用重装，只有通道本身变了才重装。
    fn build_registry(&self) -> ChannelRegistry {
        let cfg = self.cursor_cfg.read().expect("cursor cfg").clone();
        let mut reg = ChannelRegistry::new(channel::unavailable_cursor_channel(
            self.lane(),
            Arc::new(CursorUpstream::new(cfg)),
            Some(self.accounts.clone()),
        ));
        let stored = self.store.list();
        // 用户建的通道 id 各占一个前缀。平台自己的前缀和别名给这个平台排在最前的那条，
        // 但不跟任何一条通道自己的 id 抢（Claude 的第二条通道就叫 `claude` 时，`claude/` 归它）。
        let own: Vec<String> = stored
            .iter()
            .filter(|c| c.platform != "grok")
            .map(|c| format!("{}/", c.id))
            .collect();
        let mut seen: Vec<&str> = Vec::new();
        for ch in &stored {
            if ch.platform == "grok" {
                tracing::debug!(id = %ch.id, "跳过已下线的 Grok Build 通道");
                continue;
            }
            let Some(lane) = self.lane_for(ch) else {
                tracing::warn!(id = %ch.id, platform = %ch.platform, "认不出这条通道的平台，跳过");
                continue;
            };
            let mut prefixes = vec![format!("{}/", ch.id)];
            if !seen.contains(&ch.platform.as_str()) {
                seen.push(ch.platform.as_str());
                if let Some(p) = platform::platform(&ch.platform) {
                    for q in p.prefixes {
                        let q = q.to_ascii_lowercase();
                        if !own.contains(&q) && !prefixes.contains(&q) {
                            prefixes.push(q);
                        }
                    }
                }
            }
            let prefixes = channel::intern_prefixes(&prefixes);
            let Some(mut built) = self.platform_channel(&ch.platform, &lane) else {
                continue;
            };
            built.id = channel::intern(&ch.id);
            built.label = channel::intern(&ch.label);
            built.prefixes = prefixes;
            match &lane {
                ChannelLane::Relay(relay) => {
                    built.gate = Arc::new(MemberGate {
                        inner: built.gate,
                        lane: relay.clone(),
                    });
                }
                ChannelLane::Provider(provider) => provider.set_prefixes(prefixes),
            }
            reg = reg.with(built);
        }
        // 号队跟着通道走：删掉的通道，它的号队也扔掉。
        self.lanes
            .lock()
            .expect("channel lanes")
            .retain(|id, _| stored.iter().any(|c| c.id == *id));

        reg = reg.with(crate::mesh::mesh_channel(
            self.mesh_lane.clone(),
            self.mesh.clone(),
        ));
        // 内置开箱即用通道：本机 Grok Bot 原生反代 + WorkBuddy / 豆包 / GitHub Copilot 独立号池。
        // 只要对应号池有可用账号就自动就绪，自动汇入统一单 Key 多厂商优先级网关，无需手动建通道。
        if reg.get(channel::GROKBOT).is_none() {
            reg = reg.with(Channel {
                id: channel::GROKBOT,
                platform: channel::GROKBOT,
                label: "Cursor (Grok Bot)",
                vendor: "grokbot",
                prefixes: crate::grokbot::ROUTE_PREFIXES,
                lane: self.grokbot_lane.clone(),
                upstream: Arc::new(crate::grokbot::GrokBotUpstream::default()),
                gate: Arc::new(crate::grokbot::GrokBotGate::new(self.grokbot_lane.clone())),
                passthrough: false,
            });
        }
        for spec in provider::BUILTIN_POOL_SPECS {
            if reg.get(spec.id).is_none() {
                if let Some(lane) = self.builtin_lanes.get(spec.id) {
                    reg = reg.with(provider::builtin_pool_channel_with_lane(
                        spec,
                        lane.clone(),
                        self.db.clone(),
                    ));
                }
            }
        }
        for p in PLATFORMS {
            if seen.contains(&p.id) {
                continue;
            }
            let reason = if p.id == channel::GEMINI_WEB {
                Self::GEMINI_WEB_UNAVAILABLE_REASON.to_string()
            } else if p.id == channel::PROVIDER {
                "还没有供应商通道：在「通道」页新建一条，把要用的供应商放进去。".to_string()
            } else {
                format!(
                    "还没有 {} 通道：在「通道」页新建一条，把要用的 {} 账号放进去。",
                    p.label, p.label
                )
            };
            reg = reg.with_fallback(channel::tombstone_channel(
                p.id, p.id, p.label, p.prefixes, &reason,
            ));
        }
        for gone in self.store.retired() {
            let prefixes = channel::intern_prefixes(&[format!("{}/", gone.id)]);
            let reason = format!(
                "通道「{}」（{}/）已经删掉了：在客户端里换一个模型，或在「通道」页重新建一条叫 {} 的通道。",
                gone.label, gone.id, gone.id
            );
            reg = reg.with_fallback(channel::tombstone_channel(
                &gone.id,
                &gone.platform,
                &gone.label,
                prefixes,
                &reason,
            ));
        }
        reg.share_default(self.default_channel.clone())
            .share_routing_policy(self.routing_policy.clone())
    }

    /// 某条用户建的通道的号队。
    fn channel_lane(&self, id: &str) -> Result<ChannelLane> {
        let id = id.trim().to_ascii_lowercase();
        let ch = self
            .store
            .get(&id)
            .ok_or_else(|| AppError::invalid(format!("没有这条通道：{id}")))?;
        self.lane_for(&ch)
            .ok_or_else(|| AppError::invalid(format!("认不出这条通道的平台：{}", ch.platform)))
    }

    /// 通道视角的快照：谁在队里、能不能接、报哪些模型。
    /// 包含全部用户建通道 + 所有已导入账号的内置独立号池（WorkBuddy / 豆包 / Amazon Quick / Trae /
    /// Loomy / QuWork / 商汤小浣熊 / CodeArts / Kimi Code / CatPaw / Qwen Code / iFlow /
    /// 百炼 Coding Plan / OpenCode Zen 等），保证概览页与账号卡片实时一致。
    fn channel_snapshots(&self) -> Vec<ChannelSnapshot> {
        let reg = self.view();
        let mut seen_ids = std::collections::HashSet::new();
        let mut out: Vec<ChannelSnapshot> = self
            .store
            .list()
            .into_iter()
            .filter_map(|stored| {
                let ch = reg.get(&stored.id)?;
                let lane = self.lane_for(&stored)?;
                seen_ids.insert(ch.id.to_string());
                Some(ChannelSnapshot {
                    id: ch.id,
                    platform: ch.platform,
                    label: ch.label,
                    vendor: ch.vendor,
                    multiplier_bps: stored.multiplier_bps,
                    members: stored.members.list(),
                    ready: ch.gate.ready(),
                    media_ready: ch.gate.media_ready()
                        && (!ch.gate.models(Capability::Image).is_empty()
                            || !ch.gate.models(Capability::Video).is_empty()),
                    lane: lane.snapshot(),
                    chat_models: ch
                        .gate
                        .models(Capability::Chat)
                        .into_iter()
                        .map(|id| channel::qualify(ch.id, &id))
                        .collect(),
                    image_models: ch
                        .gate
                        .models(Capability::Image)
                        .into_iter()
                        .map(|id| channel::qualify(ch.id, &id))
                        .collect(),
                    video_models: ch
                        .gate
                        .models(Capability::Video)
                        .into_iter()
                        .map(|id| channel::qualify(ch.id, &id))
                        .collect(),
                    prefixes: ch.prefixes.to_vec(),
                })
            })
            .collect();

        // 内置 Cursor (Grok Bot) 原生反代通道：复用本机已导入的 Cursor 账号池，只要有可用号就纳入快照与模型广场。
        if !seen_ids.contains(channel::GROKBOT) {
            if let Some(ch) = reg.get(channel::GROKBOT) {
                if ch.gate.ready() {
                    seen_ids.insert(ch.id.to_string());
                    let lane_snap = self.grokbot_lane.snapshot();
                    let members = lane_snap
                        .candidates
                        .iter()
                        .map(|c| Member {
                            id: c.label.clone(),
                            label: c.label.clone(),
                        })
                        .collect();
                    out.push(ChannelSnapshot {
                        id: ch.id,
                        platform: ch.platform,
                        label: ch.label,
                        vendor: ch.vendor,
                        multiplier_bps: 10_000,
                        members,
                        ready: true,
                        media_ready: false,
                        lane: lane_snap,
                        chat_models: ch
                            .gate
                            .models(Capability::Chat)
                            .into_iter()
                            .map(|id| channel::qualify(ch.id, &id))
                            .collect(),
                        image_models: Vec::new(),
                        video_models: Vec::new(),
                        prefixes: ch.prefixes.to_vec(),
                    });
                }
            }
        }

        let all_providers = aetherhub_store::key_providers::list(&self.db).unwrap_or_default();
        for spec in provider::BUILTIN_POOL_SPECS {
            if seen_ids.contains(spec.id) {
                continue;
            }
            let matching: Vec<&aetherhub_store::key_providers::KeyProvider> = all_providers
                .iter()
                .filter(|p| p.api_format == spec.format)
                .collect();
            if matching.is_empty() {
                continue;
            }
            let Some(ch) = reg.get(spec.id) else {
                continue;
            };
            let Some(lane) = self.builtin_lanes.get(spec.id) else {
                continue;
            };
            out.push(ChannelSnapshot {
                id: ch.id,
                platform: ch.platform,
                label: ch.label,
                vendor: ch.vendor,
                multiplier_bps: 10_000,
                members: matching
                    .iter()
                    .filter(|p| p.enabled)
                    .map(|p| Member {
                        id: p.id.clone(),
                        label: p.name.clone(),
                    })
                    .collect(),
                ready: ch.gate.ready(),
                media_ready: false,
                lane: lane.snapshot(),
                chat_models: ch
                    .gate
                    .models(Capability::Chat)
                    .into_iter()
                    .map(|id| channel::qualify(ch.id, &id))
                    .collect(),
                image_models: Vec::new(),
                video_models: Vec::new(),
                prefixes: ch.prefixes.to_vec(),
            });
        }
        out
    }

    // ---------- 用户建通道 ----------

    /// 这个平台的全部号（不论开关），带上「它此刻能不能用、已经在哪几条通道里」。
    pub fn channel_accounts(&self, platform_id: &str) -> Result<Vec<PlatformAccountView>> {
        let platform_id = platform_id.trim().to_ascii_lowercase();
        let rows = self.platform_accounts(&platform_id)?;
        let stored = self.store.list();
        Ok(rows
            .into_iter()
            .map(|(a, usable)| PlatformAccountView {
                channels: stored
                    .iter()
                    .filter(|c| c.platform == platform_id && c.members.contains_id(&a.id))
                    .map(|c| c.id.clone())
                    .collect(),
                id: a.id,
                label: a.label,
                enabled: a.enabled,
                usable,
            })
            .collect())
    }

    /// 平台的号 + 能不能用。
    fn platform_accounts(&self, platform_id: &str) -> Result<Vec<(PlatformAccount, bool)>> {
        if platform_id == channel::PROVIDER {
            return Ok(aetherhub_store::key_providers::list(&self.db)?
                .into_iter()
                .filter(|p| p.api_format.builtin_pool_id().is_none())
                .map(|p| {
                    let usable = p.enabled;
                    (
                        PlatformAccount {
                            id: p.id,
                            label: p.name,
                            enabled: p.enabled,
                        },
                        usable,
                    )
                })
                .collect());
        }
        let accounts = self
            .subscription(platform_id)
            .ok_or_else(|| AppError::invalid(format!("没有这个平台：{platform_id}")))?;
        let usable: Vec<String> = accounts.candidates().into_iter().map(|c| c.id).collect();
        Ok(accounts
            .accounts()
            .into_iter()
            .map(|a| {
                let ok = usable.contains(&a.id);
                (a, ok)
            })
            .collect())
    }

    /// 把一组账号 id 认成成员：认不出来的报错，显示名用账号此刻的。
    fn resolve_members(&self, platform_id: &str, ids: &[String]) -> Result<Vec<Member>> {
        let rows = self.platform_accounts(platform_id)?;
        let mut out: Vec<Member> = Vec::with_capacity(ids.len());
        for id in ids {
            let id = id.trim();
            if id.is_empty() || out.iter().any(|m| m.id == id) {
                continue;
            }
            let Some((a, _)) = rows.iter().find(|(a, _)| a.id == id) else {
                return Err(AppError::invalid(format!("这个平台没有这个号：{id}")));
            };
            out.push(Member {
                id: a.id.clone(),
                label: a.label.clone(),
            });
        }
        Ok(out)
    }

    fn platform_info(platform_id: &str) -> Result<&'static platform::PlatformInfo> {
        platform::platform(platform_id)
            .ok_or_else(|| AppError::invalid(format!("没有这个平台：{}", platform_id.trim())))
    }

    /// 新建一条通道。手上一条通道都没有、默认通道又是出厂的 Cursor（对话已经停用）或指着一条
    /// 已经不在的通道时，顺手把它设成默认：留着那个默认，裸名请求只会被拒。
    pub fn create_channel(&self, input: ChannelInput) -> Result<GatewayStatus> {
        let info = Self::platform_info(&input.platform)?;
        let taken: Vec<String> = self.store.list().into_iter().map(|c| c.id).collect();
        let raw_id = input
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                // 这个平台已经有通道时，平台名本身是那条通道的别名：起名字不去抢它。
                let mut avoid = taken.clone();
                if self.store.list().iter().any(|c| c.platform == info.id) {
                    avoid.push(info.id.to_string());
                }
                platform::suggest_slug(info.id, &avoid)
            });
        let id = platform::validate_slug(&raw_id, info.id).map_err(AppError::invalid)?;
        if taken.contains(&id) {
            return Err(AppError::invalid(format!("已经有一条叫「{id}」的通道了。")));
        }
        if self.mesh_claims_name(&id) {
            return Err(AppError::invalid(format!(
                "「{id}」和一台已配对的 Mesh 设备重名了，换一个名字。"
            )));
        }
        let label = input
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                let same = self
                    .store
                    .list()
                    .iter()
                    .filter(|c| c.platform == info.id)
                    .count();
                if same == 0 {
                    info.label.to_string()
                } else {
                    format!("{} {}", info.label, same + 1)
                }
            });
        let members = self.resolve_members(info.id, &input.members)?;
        // 第一条通道：默认通道还是出厂的 Cursor（对话已经停用）、或指着一条不存在的通道时，
        // 裸名请求只会被拒——把它设成默认才是用户要的。已经有通道的不动，默认通道是用户自己定的。
        let current = self.settings().default_channel;
        let adopt_default = taken.is_empty()
            && current != channel::MESH
            && self
                .view()
                .get(&current)
                .is_none_or(|ch| ch.gate.unavailable_reason().is_some());
        self.store
            .create_with_multiplier(&id, info.id, &label, members, input.multiplier_bps)?;
        if adopt_default {
            self.write_default_channel(&id)?;
        }
        self.rebuild();
        self.status()
    }

    /// 改名、换成员、改计费倍率。前缀不能改：客户端配置里写的就是它。
    pub fn update_channel(&self, id: &str, patch: ChannelPatch) -> Result<GatewayStatus> {
        let id = id.trim().to_ascii_lowercase();
        let ch = self
            .store
            .get(&id)
            .ok_or_else(|| AppError::invalid(format!("没有这条通道：{id}")))?;
        let mut relabel = false;
        if let Some(label) = patch.label.as_deref() {
            if label.trim() != ch.label {
                self.store.rename(&id, label)?;
                relabel = true;
            }
        }
        if let Some(bps) = patch.multiplier_bps {
            self.store.set_multiplier(&id, bps)?;
        }
        if let Some(ids) = patch.members.as_deref() {
            let before: Vec<Member> = ch.members.list();
            let members = self.resolve_members(&ch.platform, ids)?;
            self.store.set_members(&id, members.clone())?;
            // 移出去的号：它在这条通道里的「当前号 / 冷却」一起忘掉，再加回来是干净状态。
            if let Ok(lane) = self.channel_lane(&id) {
                for gone in before
                    .iter()
                    .filter(|m| !members.iter().any(|x| x.id == m.id))
                {
                    lane.forget(&gone.label);
                }
            }
        }
        if relabel {
            self.rebuild();
        }
        self.status()
    }

    /// 删掉一条通道：前缀留作墓碑，客户端配置里还写着它的请求会被明确拒绝。
    /// 它要是默认通道，默认通道就空着（裸名会被拒），不替用户挑另一条要花钱的。
    pub fn delete_channel(&self, id: &str) -> Result<GatewayStatus> {
        let id = id.trim().to_ascii_lowercase();
        self.store.delete(&id)?;
        self.rebuild();
        self.status()
    }

    /// 一个号在这个平台的哪几条通道里：整份换掉（账号卡上勾选通道用）。
    pub fn set_account_channels(
        &self,
        platform_id: &str,
        account_id: &str,
        channel_ids: &[String],
    ) -> Result<GatewayStatus> {
        let platform_id = platform_id.trim().to_ascii_lowercase();
        let wanted: Vec<String> = channel_ids
            .iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .collect();
        let member = self
            .resolve_members(&platform_id, &[account_id.to_string()])?
            .into_iter()
            .next()
            .ok_or_else(|| AppError::invalid("先选一个号。"))?;
        for want in &wanted {
            match self.store.get(want) {
                Some(ch) if ch.platform == platform_id => {}
                Some(_) => {
                    return Err(AppError::invalid(format!(
                        "通道「{want}」不是这个平台的，放不进这个号。"
                    )))
                }
                None => return Err(AppError::invalid(format!("没有这条通道：{want}"))),
            }
        }
        for ch in self
            .store
            .list()
            .into_iter()
            .filter(|c| c.platform == platform_id)
        {
            let has = ch.members.contains_id(&member.id);
            let should = wanted.contains(&ch.id);
            if has == should {
                continue;
            }
            let mut list = ch.members.list();
            if should {
                list.push(member.clone());
            } else {
                list.retain(|m| m.id != member.id);
                if let Ok(lane) = self.channel_lane(&ch.id) {
                    lane.forget(&member.label);
                }
            }
            self.store.set_members(&ch.id, list)?;
        }
        self.status()
    }

    /// 一个号被删掉了：从这个平台的每条通道里拿掉，接力状态一起忘。
    pub fn forget_account(&self, platform_id: &str, account_id: &str, label: &str) {
        if let Err(err) = self.store.remove_account(platform_id, account_id) {
            tracing::warn!(%err, platform = platform_id, "把删掉的号移出通道失败");
        }
        self.platform_forget(platform_id, label);
    }

    /// 这个平台的每条通道都忘掉这个号的接力状态（号被关掉 / 删掉 / 换了钥匙）。
    pub fn platform_forget(&self, platform_id: &str, label: &str) {
        let plat = platform_id.trim().to_ascii_lowercase();
        match plat.as_str() {
            "cursor" => {
                self.lane.forget(label);
                self.grokbot_lane.forget(label);
            }
            "grokbot" | "gb" | "sand" => {
                self.grokbot_lane.forget(label);
            }
            other if provider::builtin_pool_spec(other).is_some() => {
                if let Some(spec) = provider::builtin_pool_spec(other) {
                    if let Some(lane) = self.builtin_lanes.get(spec.id) {
                        lane.forget(label);
                    }
                }
            }
            _ => {}
        }
        for ch in self.store.list().into_iter().filter(|c| c.platform == plat) {
            if let Some(lane) = self.lane_for(&ch) {
                lane.forget(label);
            }
        }
    }

    /// 账号页「用这个」：它在这个平台的哪几条通道里，就在哪几条里当当前号。
    ///
    /// 认「在不在这条通道里」看两样：成员表里记的显示名，和接力队此刻报的标签——号改过名
    /// （供应商改了名字、补上了邮箱）时成员表里那份是旧的，接力队里的是新的。
    pub fn platform_set_current(&self, platform_id: &str, label: &str) -> Result<GatewayStatus> {
        let plat = platform_id.trim().to_ascii_lowercase();
        match plat.as_str() {
            "cursor" => {
                self.lane.set_current(label);
                self.grokbot_lane.set_current(label);
            }
            "grokbot" | "gb" | "sand" => {
                self.grokbot_lane.set_current(label);
            }
            other if provider::builtin_pool_spec(other).is_some() => {
                if let Some(spec) = provider::builtin_pool_spec(other) {
                    if let Some(lane) = self.builtin_lanes.get(spec.id) {
                        lane.prefer(label);
                    }
                }
            }
            _ => {
                let key = label.trim().to_lowercase();
                for ch in self.store.list().into_iter().filter(|c| c.platform == plat) {
                    let Some(lane) = self.lane_for(&ch) else {
                        continue;
                    };
                    let member = ch
                        .members
                        .list()
                        .iter()
                        .any(|m| m.label.trim().to_lowercase() == key)
                        || lane
                            .snapshot()
                            .candidates
                            .iter()
                            .any(|c| c.label.trim().to_lowercase() == key);
                    if member {
                        lane.set_current(label);
                    }
                }
            }
        }
        self.status()
    }

    /// 账号页「重置接力状态」：这个平台的每条通道都清掉耗尽 / 冷却（同时支持内置号池 cursor/grokbot/workbuddy/doubao/copilot）。
    pub fn platform_reset_lane(&self, platform_id: &str) -> Result<GatewayStatus> {
        let plat = platform_id.trim().to_ascii_lowercase();
        match plat.as_str() {
            "cursor" => {
                self.lane.reset();
                self.grokbot_lane.reset();
            }
            "grokbot" | "gb" | "sand" => {
                self.grokbot_lane.reset();
            }
            other if provider::builtin_pool_spec(other).is_some() => {
                if let Some(spec) = provider::builtin_pool_spec(other) {
                    if let Some(lane) = self.builtin_lanes.get(spec.id) {
                        lane.reset();
                    }
                }
            }
            _ => {
                for ch in self.store.list().into_iter().filter(|c| c.platform == plat) {
                    if let Some(lane) = self.lane_for(&ch) {
                        lane.reset();
                    }
                }
            }
        }
        self.status()
    }

    /// `head/…` 这样写的模型名，`head` 是不是一条通道（或墓碑）的前缀。接入页往客户端配置里
    /// 写模型名时要剥掉它。
    pub fn claims_prefix(&self, head: &str) -> bool {
        self.view().claims_prefix(head)
    }

    fn mesh_claims_name(&self, id: &str) -> bool {
        self.mesh.blocking_peers().iter().any(|p| {
            let name = p.device_name.trim().to_ascii_lowercase();
            name == id || name.replace(' ', "-") == id || p.node_id.eq_ignore_ascii_case(id)
        })
    }

    /// 模型广场用的目录：每条通道各自报 `{通道}/{模型}`，同名不再互斥。
    /// 订阅通道只在有号可接时报——没号的通道写了前缀也会打到空队上，与其列出来骗人不如不列。
    pub fn catalog(&self) -> Vec<crate::models::CatalogEntry> {
        let reg = self.view();
        let mut out = crate::models::merged_catalog(None);
        // ChatGPT 的目录带系列 / 档位 / 别名，单独一份；同平台建了几条通道就各报一份。
        for ch in reg
            .extras()
            .filter(|ch| ch.platform == channel::CHATGPT && ch.gate.ready())
        {
            out.extend(
                crate::models::chatgpt_catalog(&ch.gate.models(Capability::Chat))
                    .into_iter()
                    .map(|e| crate::models::qualify_entry(ch.id, e)),
            );
        }
        // Cursor 那条：对话目录被上游关掉了，隐藏；生图是另一条 AiService RPC，保留——
        // 但只在真有号出得了图时（要账号带 Grok Bot 权限，见 `channel::ImageCapableAccounts`）。
        // 摆一个点下去必然 403 的模型，用户只会以为是我们坏了。
        let cursor_images = reg
            .get(channel::CURSOR)
            .is_none_or(|ch| ch.gate.media_ready());
        out.retain(|entry| match entry.id.strip_prefix("cursor/") {
            None => true,
            Some(_) if entry.modality == "chat" => false,
            Some(_) if entry.modality == "image" => cursor_images,
            Some(_) => true,
        });
        for ch in reg.extras().filter(|ch| ch.platform != channel::CHATGPT) {
            let vendor_label: &'static str = match ch.platform {
                channel::GROKBOT => "Grok Bot",
                channel::WORKBUDDY => "WorkBuddy",
                channel::DOUBAO => "豆包",
                channel::QWEN_CODE => "通义",
                channel::IFLOW => "心流",
                channel::COPILOT => "GitHub",
                channel::KIRO => "Amazon",
                channel::ZCODE => "智谱",
                channel::QODER => "Qoder",
                channel::CLAUDE => "Anthropic",
                channel::ANTIGRAVITY => "Google",
                channel::GEMINI_WEB => "Google",
                channel::PROVIDER => "供应商",
                _ => ch.label,
            };
            let mut push =
                |id: String, modality: &'static str, media_note: Option<&'static str>| {
                    let qualified = if ch.id == channel::MESH {
                        id.clone()
                    } else {
                        channel::qualify(ch.id, &id)
                    };
                    let (series_id, variant) = if modality == "chat" {
                        crate::models::split_reasoning_variant(&id)
                    } else {
                        (id.clone(), "standard".to_string())
                    };
                    let series = if ch.id == channel::MESH {
                        series_id
                    } else {
                        channel::qualify(ch.id, &series_id)
                    };
                    // 只有媒体模型带一句限制（免费档没额度、异步出片）；介绍性的说法不写，见 `models::catalog`。
                    let note = media_note;
                    // Gemini 网页出图的尺寸由它自己定，请求里的 size 管不到：界面不摆规格菜单。
                    let fixed_size = (modality == "image" && ch.platform == channel::GEMINI_WEB)
                        .then_some(crate::models::FIXED_SIZE_AUTO);
                    out.push(crate::models::CatalogEntry {
                        id: qualified.clone(),
                        vendor: ch.vendor,
                        vendor_label,
                        modality,
                        series,
                        variant,
                        aliases: Vec::new(),
                        note,
                        fixed_size,
                    });
                };
            if ch.gate.ready() {
                for id in ch.gate.models(Capability::Chat) {
                    push(id, "chat", None);
                }
            }
            if ch.gate.media_ready() {
                // 出图的限制各家不一样，只写用之前得知道的那一句。
                let image_note = match ch.platform {
                    channel::ANTIGRAVITY => Some("按所选规格的画幅出图，确切像素由上游定。"),
                    channel::GEMINI_WEB => Some("尺寸由 Gemini 自己定；只做文生图，不能改图。"),
                    _ => None,
                };
                for id in ch.gate.models(Capability::Image) {
                    push(id, "image", image_note);
                }
                for id in ch.gate.models(Capability::Video) {
                    push(id, "video", Some("异步出片：提交后轮询 /v1/videos/{id}。"));
                }
            }
        }
        out
    }

    /// 用户建的一条通道（或内置号池通道）：手动指定当前号（按账号标签）。供应商通道：把这一家排到它所有模型的最前面。
    pub fn channel_set_current(&self, channel: &str, label: &str) -> Result<GatewayStatus> {
        let id = channel.trim().to_ascii_lowercase();
        match id.as_str() {
            "cursor" => {
                self.lane.set_current(label);
                self.grokbot_lane.set_current(label);
            }
            "grokbot" | "gb" | "sand" => self.grokbot_lane.set_current(label),
            other if provider::builtin_pool_spec(other).is_some() => {
                if let Some(spec) = provider::builtin_pool_spec(other) {
                    if let Some(lane) = self.builtin_lanes.get(spec.id) {
                        lane.prefer(label);
                    }
                }
            }
            _ => self.channel_lane(&id)?.set_current(label),
        }
        self.status()
    }

    /// 用户建的一条通道（或内置号池通道）：清掉耗尽 / 冷却记录。
    pub fn channel_reset_lane(&self, channel: &str) -> Result<GatewayStatus> {
        let id = channel.trim().to_ascii_lowercase();
        match id.as_str() {
            "cursor" => {
                self.lane.reset();
                self.grokbot_lane.reset();
            }
            "grokbot" | "gb" | "sand" => self.grokbot_lane.reset(),
            other if provider::builtin_pool_spec(other).is_some() => {
                if let Some(spec) = provider::builtin_pool_spec(other) {
                    if let Some(lane) = self.builtin_lanes.get(spec.id) {
                        lane.reset();
                    }
                }
            }
            _ => self.channel_lane(&id)?.reset(),
        }
        self.status()
    }

    /// 按客户端的路由。
    pub fn routes(&self) -> ClientRoutes {
        self.routes.read().expect("client routes").clone()
    }

    /// 改一个客户端的路由（`None` = 删掉，回到跟随默认通道）。落库，正在听的网关下一发就照新的走。
    ///
    /// `written` 是这次写进客户端配置的模型名：记进路由的旧名单，客户端没重开之前发来的
    /// 旧名字也跟着新路由走。旧名单本身跨改动保留。
    pub fn set_route(
        &self,
        client: &str,
        route: Option<ClientRoute>,
        written: Option<&str>,
    ) -> Result<ClientRoutes> {
        let Some(client) = routes::parse_client(client) else {
            return Err(AppError::invalid(format!("没有这个客户端：{client}")));
        };
        let mut next = self.routes();
        match route.map(ClientRoute::cleaned) {
            Some(r) if r.model.is_empty() => {
                return Err(AppError::invalid("先选一个模型。"));
            }
            Some(mut r) => {
                if let Some(old) = next.get(client) {
                    for a in &old.aliases {
                        if !r.aliases.iter().any(|x| x.eq_ignore_ascii_case(a)) {
                            r.aliases.push(a.clone());
                        }
                    }
                }
                if let Some(w) = written {
                    r.remember(w);
                }
                next.insert(client.to_string(), r.cleaned());
            }
            None => {
                next.remove(client);
            }
        }
        settings::set(&self.db, SETTING_CLIENT_ROUTES, &next)?;
        *self.routes.write().expect("client routes") = next.clone();
        Ok(next)
    }

    /// 读取当前多厂商模型路由与优先级策略。
    pub fn routing_policy(&self) -> RoutingPolicy {
        self.routing_policy.read().expect("routing policy").clone()
    }

    /// 保存并热更新多厂商模型路由与优先级策略（无需重启网关，下一发请求立刻生效）。
    pub fn set_routing_policy(&self, policy: RoutingPolicy) -> Result<RoutingPolicy> {
        let cleaned = policy.cleaned();
        settings::set(&self.db, SETTING_ROUTING_POLICY, &cleaned)?;
        crate::outbound::set_strict_proxy_isolation(cleaned.strict_proxy_isolation);
        *self.routing_policy.write().expect("routing policy") = cleaned.clone();
        self.sync_account_proxies();
        Ok(cleaned)
    }

    /// 返回当前全部已联通通道的聚合模型矩阵（含同名多源模型标注与当前生效优先级顺序）。
    pub fn model_routing_matrix(&self) -> Vec<ModelRoutingRow> {
        let reg = self.slot().load();
        let policy = self.routing_policy();
        build_routing_matrix(&reg, &policy)
    }

    /// 批量导入 WorkBuddy 号池账号，导入后立即可被 `workbuddy/` 及统一多厂商网关调度。
    pub fn batch_import_workbuddy_pool(
        &self,
        lines: &str,
        base_url: Option<&str>,
        models: Option<Vec<String>>,
    ) -> provider::PoolBatchImportResult {
        let res = provider::batch_import_workbuddy(
            &self.db,
            self.secrets.as_ref(),
            lines,
            base_url,
            models,
        );
        self.sync_account_proxies();
        res
    }

    /// 探测本机是否已安装并登录豆包桌面客户端（仅只读探测，不返回凭证明文）。
    pub fn probe_local_doubao(&self) -> provider::doubao::DoubaoLocalProbe {
        provider::doubao::probe_local_doubao()
    }

    /// 从本机豆包桌面客户端一键收割登录态并写入/更新「豆包桌面端」号池账号。
    pub fn import_local_doubao(&self) -> Result<aetherhub_store::key_providers::KeyProvider> {
        let saved = provider::doubao::import_local_doubao(&self.db, self.secrets.as_ref())?;
        self.sync_account_proxies();
        Ok(saved)
    }

    /// 解析登录/导入时选择的代理节点（支持 `"__auto__"` 自动选负载最低的启用节点，并遵守强代理隔离守卫）。
    fn resolve_login_proxy(
        &self,
        proxy_node_id: Option<String>,
        action_label: &str,
    ) -> Result<(Option<String>, Option<String>)> {
        let raw_node = proxy_node_id
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let chosen_node_id = if raw_node.as_deref() == Some("__auto__") {
            let nodes: Vec<_> = aetherhub_store::proxy_nodes::list_nodes(&self.db)
                .into_iter()
                .filter(|n| n.enabled)
                .collect();
            if nodes.is_empty() {
                if self.routing_policy().strict_proxy_isolation {
                    return Err(AppError::invalid(format!(
                        "已开启「强隔离守卫」且尚无可用的代理节点，请先在「线路与体检」添加至少一个启用节点再{action_label}。"
                    )));
                }
                None
            } else {
                let bindings = aetherhub_store::proxy_nodes::list_bindings(&self.db);
                let mut counts: HashMap<String, usize> = HashMap::new();
                for b in bindings {
                    *counts.entry(b.node_id).or_insert(0) += 1;
                }
                nodes
                    .into_iter()
                    .min_by_key(|n| counts.get(&n.id).copied().unwrap_or(0))
                    .map(|n| n.id)
            }
        } else {
            raw_node
        };

        let proxy_url = if let Some(ref nid) = chosen_node_id {
            let resolved = aetherhub_store::proxy_nodes::resolved_node_url(&self.db, nid)
                .ok_or_else(|| {
                    AppError::invalid(
                        "所选代理节点不存在或已停用，请先在「线路与体检」中检查节点状态。",
                    )
                })?;
            Some(resolved)
        } else if self.routing_policy().strict_proxy_isolation {
            return Err(AppError::invalid(format!(
                "已开启「强隔离守卫」：为避免多号共用本机直连 IP，请先选择专属代理节点（或选「自动分配均衡节点」）再{action_label}。"
            )));
        } else {
            self.settings().proxy_url
        };
        Ok((chosen_node_id, proxy_url))
    }

    /// 发起内置豆包 Passport 扫码登录（免打开本机豆包客户端，支持指定专属代理节点或自动分配均衡节点）。
    pub async fn start_doubao_qr_login(
        &self,
        account_name: Option<String>,
        proxy_node_id: Option<String>,
    ) -> Result<provider::doubao::DoubaoQrStart> {
        let (clean_node_id, proxy_url) = self.resolve_login_proxy(proxy_node_id, "扫码登录")?;
        provider::doubao::start_qr_login(account_name, clean_node_id, proxy_url).await
    }

    /// 取消进行中的豆包扫码会话。
    pub fn cancel_doubao_qr_login(&self, session_id: &str) -> bool {
        provider::doubao::cancel_qr_login(session_id)
    }

    /// 轮询豆包扫码登录状态；确认后自动写入豆包号池、锁定独立 64 位机器码、同步代理映射并清冷却。
    pub async fn poll_doubao_qr_login(
        &self,
        session_id: &str,
    ) -> Result<provider::doubao::DoubaoQrPoll> {
        let res =
            provider::doubao::poll_qr_login(session_id, &self.db, self.secrets.as_ref()).await?;
        if let Some(ref saved) = res.provider {
            let _ = self.apply_account_isolation("doubao", &saved.id, &saved.name, None, true);
            self.platform_forget("doubao", &saved.name);
            self.platform_forget(channel::PROVIDER, &saved.name);
        }
        Ok(res)
    }

    /// 发起豆包官方手机验证码发送（正常网页/桌面端 Passport 接口，严格遵循所选代理节点）。
    pub async fn send_doubao_sms_code(
        &self,
        phone: &str,
        country_code: Option<&str>,
        account_name: Option<String>,
        proxy_node_id: Option<String>,
    ) -> Result<provider::doubao::DoubaoSmsSendResult> {
        let (clean_node_id, proxy_url) =
            self.resolve_login_proxy(proxy_node_id, "发送手机验证码")?;
        provider::doubao::send_sms_code(phone, country_code, account_name, clean_node_id, proxy_url)
            .await
    }

    /// 提交豆包手机短信验证码完成登录；成功后自动落库、绑定代理、锁定 64 位独立机器码并清冷却。
    pub async fn complete_doubao_sms_login(
        &self,
        session_id: &str,
        code: &str,
        auto_pin_machine_id: bool,
    ) -> Result<provider::doubao::DoubaoSmsLoginResult> {
        let res =
            provider::doubao::complete_sms_login(session_id, code, &self.db, self.secrets.as_ref())
                .await?;
        let _ = self.apply_account_isolation(
            "doubao",
            &res.provider.id,
            &res.provider.name,
            None,
            auto_pin_machine_id,
        );
        self.platform_forget("doubao", &res.provider.name);
        self.platform_forget(channel::PROVIDER, &res.provider.name);
        Ok(res)
    }

    /// 批量导入豆包号池账号，导入后立即可被 `doubao/` 及统一多厂商网关调度。
    pub fn batch_import_doubao_pool(
        &self,
        lines: &str,
        models: Option<Vec<String>>,
    ) -> provider::PoolBatchImportResult {
        let res = provider::batch_import_doubao(&self.db, self.secrets.as_ref(), lines, models);
        self.sync_account_proxies();
        res
    }

    /// 批量导入 GitHub Copilot 号池账号，导入后立即可被 `copilot/` 及统一多厂商网关调度。
    pub fn batch_import_copilot_pool(
        &self,
        lines: &str,
        models: Option<Vec<String>>,
    ) -> provider::PoolBatchImportResult {
        let res = provider::batch_import_copilot(&self.db, self.secrets.as_ref(), lines, models);
        self.sync_account_proxies();
        res
    }

    /// 通用内置号池批量导入（支持导入时预选专属代理节点 / 自动分配、自动锁定 64 位独立机器码、以及安全模式默认停用）。
    pub fn batch_import_builtin_pool(
        &self,
        platform: &str,
        lines: &str,
        base_url: Option<&str>,
        models: Option<Vec<String>>,
    ) -> provider::PoolBatchImportResult {
        self.batch_import_builtin_pool_with_isolation(
            platform, lines, base_url, models, None, true, false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn batch_import_builtin_pool_with_isolation(
        &self,
        platform: &str,
        lines: &str,
        base_url: Option<&str>,
        models: Option<Vec<String>>,
        proxy_node_id: Option<&str>,
        auto_pin_machine_id: bool,
        safe_disabled: bool,
    ) -> provider::PoolBatchImportResult {
        let before_ids: std::collections::HashSet<String> =
            aetherhub_store::key_providers::list(&self.db)
                .unwrap_or_default()
                .into_iter()
                .map(|p| p.id)
                .collect();
        let res = provider::batch_import_builtin_pool(
            &self.db,
            self.secrets.as_ref(),
            platform,
            lines,
            base_url,
            models,
        );
        if res.imported > 0 {
            let plat = provider::builtin_pool_spec(platform)
                .map(|s| s.id)
                .unwrap_or("provider");
            for p in aetherhub_store::key_providers::list(&self.db).unwrap_or_default() {
                if before_ids.contains(&p.id) {
                    continue;
                }
                if safe_disabled {
                    let _ = aetherhub_store::key_providers::set_enabled(&self.db, &p.id, false);
                }
                let _ = self.apply_account_isolation(
                    plat,
                    &p.id,
                    &p.name,
                    proxy_node_id,
                    auto_pin_machine_id,
                );
            }
        }
        self.sync_account_proxies();
        res
    }

    /// 一次性扫描本机所有已登录桌面端 / CLI 客户端（本机收割雷达）。
    pub fn scan_local_clients(&self) -> Vec<provider::radar::LocalClientRadarItem> {
        provider::radar::scan_local_clients(&self.db)
    }

    /// 一键收割指定平台的本机桌面端 / CLI 凭证并写入号池、可选应用代理绑定与固定机器码。
    pub async fn import_local_client(
        &self,
        platform: &str,
    ) -> Result<provider::radar::LocalClientImportOutcome> {
        self.import_local_client_with_isolation(platform, None, true)
            .await
    }

    pub async fn import_local_client_with_isolation(
        &self,
        platform: &str,
        proxy_node_id: Option<&str>,
        auto_pin_machine_id: bool,
    ) -> Result<provider::radar::LocalClientImportOutcome> {
        let out =
            provider::radar::import_local_client(platform, &self.db, self.secrets.as_ref()).await?;
        let plat = provider::builtin_pool_spec(platform)
            .map(|s| s.id)
            .unwrap_or("provider");
        if out.imported > 0 {
            for name in &out.names {
                if let Ok(Some(p)) = aetherhub_store::key_providers::find_by_name(&self.db, name) {
                    let _ = self.apply_account_isolation(
                        plat,
                        &p.id,
                        &p.name,
                        proxy_node_id,
                        auto_pin_machine_id,
                    );
                    self.platform_forget(plat, &p.name);
                    self.platform_forget(channel::PROVIDER, &p.name);
                }
            }
            if auto_pin_machine_id {
                let _ = self.auto_pin_missing_machine_ids(Some(plat));
            }
        }
        self.sync_account_proxies();
        Ok(out)
    }

    /// 批量导入高性价比划算渠道预设（DeepSeek / Google AI Studio / OpenRouter / 硅基流动 / NVIDIA NIM / Groq / 魔搭 / 智谱 / 百炼 / 火山方舟 / Kimi / MiniMax / Ollama）。
    pub fn batch_import_preset_provider(
        &self,
        preset_id: &str,
        lines: &str,
        models: Option<Vec<String>>,
    ) -> provider::PoolBatchImportResult {
        let res = provider::batch_import_preset_provider(
            &self.db,
            self.secrets.as_ref(),
            preset_id,
            lines,
            models,
        );
        self.sync_account_proxies();
        res
    }

    // ---------- 统一全平台聚合号池参战契约（免手动建通道，勾选即生效）----------

    /// 一次性返回全部真实平台的账号参战概览（含启用、可用、参战、额度、固定代理、固定机器码与 Grok Bot 资格）。
    pub fn pool_overview(&self) -> Vec<UnifiedPlatformPool> {
        let reg = self.view();
        let stored_channels = self.store.list();
        let policy = self.routing_policy();
        let bindings: HashMap<String, String> =
            aetherhub_store::proxy_nodes::list_bindings(&self.db)
                .into_iter()
                .map(|b| {
                    (
                        format!("{}:{}", b.platform.to_ascii_lowercase(), b.account_id),
                        b.node_id,
                    )
                })
                .collect();
        let lookup_proxy = |plat: &str, id: &str| -> Option<String> {
            bindings
                .get(&format!("{plat}:{id}"))
                .or_else(|| bindings.get(&format!("provider:{id}")))
                .cloned()
        };
        let lookup_pin = |plat: &str, label: &str, id: &str| -> Option<String> {
            policy
                .pinned_machine_id(&format!("{plat}:{label}"))
                .or_else(|| policy.pinned_machine_id(&format!("{plat}:{id}")))
                .or_else(|| {
                    (plat == channel::CURSOR)
                        .then(|| format!("{}:{label}", channel::GROKBOT))
                        .and_then(|k| policy.pinned_machine_id(&k))
                })
                .or_else(|| {
                    (plat == channel::CURSOR)
                        .then(|| format!("{}:{id}", channel::GROKBOT))
                        .and_then(|k| policy.pinned_machine_id(&k))
                })
                .or_else(|| policy.pinned_machine_id(label))
                .or_else(|| policy.pinned_machine_id(id))
                .map(str::to_string)
        };
        let collect_cooling = |snap: &LaneSnapshot, out: &mut HashMap<String, u64>| {
            for c in &snap.candidates {
                let secs = match &c.state {
                    crate::lane::CandidateState::Cooled { secs_left, .. } if *secs_left > 0 => {
                        Some(*secs_left)
                    }
                    crate::lane::CandidateState::Exhausted { retry_in_secs, .. }
                        if *retry_in_secs > 0 =>
                    {
                        Some(*retry_in_secs)
                    }
                    _ => None,
                };
                if let Some(s) = secs {
                    let lbl = c.label.trim().to_ascii_lowercase();
                    out.entry(lbl)
                        .and_modify(|prev| *prev = (*prev).max(s))
                        .or_insert(s);
                    if let Some(ref sid) = c.stored_id {
                        out.entry(sid.clone())
                            .and_modify(|prev| *prev = (*prev).max(s))
                            .or_insert(s);
                    }
                }
            }
        };
        let lookup_cooling = |map: &HashMap<String, u64>, id: &str, label: &str| -> Option<u64> {
            map.get(id)
                .or_else(|| map.get(&label.trim().to_ascii_lowercase()))
                .copied()
        };

        let mut pools = Vec::new();

        // 1. Cursor + Grok Bot 一体化号池（按邮箱写入 self.roster）
        {
            let mut cooling_map = HashMap::new();
            collect_cooling(&self.lane.snapshot(), &mut cooling_map);
            collect_cooling(&self.grokbot_lane.snapshot(), &mut cooling_map);
            let mut accounts = Vec::new();
            if let Ok(list) = self.accounts.repo.list() {
                for a in list.into_iter().filter(|a| a.archived_at.is_none()) {
                    let id = a.id.to_string();
                    let enabled = a.status == aetherhub_accounts::model::Status::Active;
                    let usable = enabled && a.has_usable_session();
                    let enrolled = self.roster.contains(&a.email);
                    let cooling_secs = lookup_cooling(&cooling_map, &id, &a.email);
                    let grokbot_eligible = usable
                        && a.usage
                            .as_ref()
                            .and_then(|u| u.bot.as_ref())
                            .and_then(|b| b.access.as_deref())
                            .is_none_or(|acc| {
                                !acc.eq_ignore_ascii_case("denied")
                                    && !acc.eq_ignore_ascii_case("blocked")
                            });
                    let quota_pct = a.usage.as_ref().and_then(|u| {
                        u.total_percent_used
                            .or_else(|| u.bot.as_ref().and_then(|b| b.percent_used))
                    });
                    accounts.push(UnifiedPoolAccount {
                        id: id.clone(),
                        label: a.email.clone(),
                        enabled,
                        usable,
                        enrolled,
                        cooled: cooling_secs.is_some(),
                        cooling_secs,
                        tier: a.membership.clone(),
                        quota_pct,
                        bound_proxy_node_id: lookup_proxy("cursor", &id),
                        pinned_machine_id: lookup_pin(channel::CURSOR, &a.email, &id),
                        grokbot_eligible,
                    });
                }
            }
            let enrolled_count = accounts.iter().filter(|a| a.enrolled).count();
            let total_count = accounts.len();
            let ready = self.grokbot_lane.has_candidates() || self.lane.has_candidates();
            pools.push(UnifiedPlatformPool {
                platform: channel::CURSOR.to_string(),
                label: "Cursor · Grok Bot".to_string(),
                channel_id: channel::CURSOR.to_string(),
                ready,
                enrolled_count,
                total_count,
                accounts,
            });
        }

        // 2. 订阅制平台（免手动建通道，首次勾选自动物化同名主通道）
        let sub_platforms: &[(&str, &str)] = &[
            (channel::ANTIGRAVITY, "Antigravity"),
            (channel::CHATGPT, "ChatGPT / Codex"),
            (channel::CLAUDE, "Claude"),
            (channel::KIRO, "Kiro"),
            (channel::ZCODE, "ZCode"),
            (channel::QODER, "Qoder"),
        ];

        // 预先提取 tier 映射，避免重复查询。
        let agy_tiers: HashMap<String, Option<String>> = self
            .antigravity
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|a| (a.id.to_string(), a.tier))
            .collect();
        let cgpt_tiers: HashMap<String, Option<String>> = self
            .chatgpt
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|a| (a.id.to_string(), a.plan_type))
            .collect();
        let claude_tiers: HashMap<String, Option<String>> = self
            .claude
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|a| (a.id.to_string(), a.plan_type))
            .collect();
        let kiro_tiers: HashMap<String, Option<String>> = self
            .kiro
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|a| {
                let tier = a
                    .plan_type
                    .clone()
                    .or_else(|| a.usage.as_ref().and_then(|u| u.subscription_title.clone()));
                (a.id.to_string(), tier)
            })
            .collect();
        let qoder_tiers: HashMap<String, Option<String>> = self
            .qoder
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|a| {
                let tier = a
                    .usage
                    .as_ref()
                    .map(|u| u.plan.clone())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| (!a.plan_type.trim().is_empty()).then(|| a.plan_type.clone()));
                (a.id.to_string(), tier)
            })
            .collect();
        let zcode_tiers: HashMap<String, Option<String>> = self
            .zcode
            .list()
            .unwrap_or_default()
            .into_iter()
            .map(|a| {
                let tier = a
                    .family
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| Some(a.plan.as_str().to_string()));
                (a.id.to_string(), tier)
            })
            .collect();

        for &(plat, label) in sub_platforms {
            let mut cooling_map = HashMap::new();
            for ch in stored_channels.iter().filter(|c| c.platform == plat) {
                if let Some(lane) = self.lane_for(ch) {
                    collect_cooling(&lane.snapshot(), &mut cooling_map);
                }
            }
            let primary = stored_channels
                .iter()
                .find(|c| c.id == plat)
                .or_else(|| stored_channels.iter().find(|c| c.platform == plat));
            let channel_id = primary
                .map(|c| c.id.clone())
                .unwrap_or_else(|| plat.to_string());
            let mut accounts = Vec::new();
            if let Some(svc) = self.subscription(plat) {
                let cand_map: HashMap<String, Option<f64>> = svc
                    .candidates()
                    .into_iter()
                    .map(|c| (c.id, c.quota.percent_used))
                    .collect();
                for a in svc.accounts() {
                    let usable = cand_map.contains_key(&a.id);
                    let quota_pct = cand_map.get(&a.id).copied().flatten();
                    let enrolled = stored_channels
                        .iter()
                        .any(|c| c.platform == plat && c.members.contains_id(&a.id));
                    let cooling_secs = lookup_cooling(&cooling_map, &a.id, &a.label);
                    let tier = match plat {
                        channel::ANTIGRAVITY => agy_tiers.get(&a.id).cloned().flatten(),
                        channel::CHATGPT => cgpt_tiers.get(&a.id).cloned().flatten(),
                        channel::CLAUDE => claude_tiers.get(&a.id).cloned().flatten(),
                        channel::KIRO => kiro_tiers.get(&a.id).cloned().flatten(),
                        channel::QODER => qoder_tiers.get(&a.id).cloned().flatten(),
                        channel::ZCODE => zcode_tiers.get(&a.id).cloned().flatten(),
                        _ => None,
                    };
                    accounts.push(UnifiedPoolAccount {
                        id: a.id.clone(),
                        label: a.label.clone(),
                        enabled: a.enabled,
                        usable,
                        enrolled,
                        cooled: cooling_secs.is_some(),
                        cooling_secs,
                        tier,
                        quota_pct,
                        bound_proxy_node_id: lookup_proxy(plat, &a.id),
                        pinned_machine_id: lookup_pin(plat, &a.label, &a.id),
                        grokbot_eligible: false,
                    });
                }
            }
            let enrolled_count = accounts.iter().filter(|a| a.enrolled).count();
            let total_count = accounts.len();
            let ready = reg.get(&channel_id).is_some_and(|ch| ch.gate.ready());
            pools.push(UnifiedPlatformPool {
                platform: plat.to_string(),
                label: label.to_string(),
                channel_id,
                ready,
                enrolled_count,
                total_count,
                accounts,
            });
        }

        // 3. 内置独立格式号池（全部 15 个内置号池统一由 BUILTIN_POOL_SPECS 驱动，用 key_providers.enabled 控制参战）
        let all_providers = aetherhub_store::key_providers::list(&self.db).unwrap_or_default();
        for spec in provider::BUILTIN_POOL_SPECS {
            let plat = spec.id;
            let label = spec.short_label;
            let fmt = spec.format;
            let mut cooling_map = HashMap::new();
            if let Some(lane) = self.builtin_lanes.get(plat) {
                collect_cooling(&lane.snapshot(), &mut cooling_map);
            }
            let accounts: Vec<UnifiedPoolAccount> = all_providers
                .iter()
                .filter(|p| p.api_format == fmt)
                .map(|p| {
                    let cooling_secs = lookup_cooling(&cooling_map, &p.id, &p.name);
                    let usable = match aetherhub_store::key_providers::load_key(
                        self.secrets.as_ref(),
                        &p.id,
                    ) {
                        Ok(sec) => {
                            p.api_format != aetherhub_store::key_providers::ApiFormat::Workbuddy
                                || !provider::workbuddy::is_token_expired(sec.expose(), 0)
                                || provider::workbuddy::WorkBuddyCredentials::parse(sec.expose())
                                    .has_refresh_token()
                        }
                        Err(_) => false,
                    };
                    UnifiedPoolAccount {
                        id: p.id.clone(),
                        label: p.name.clone(),
                        enabled: p.enabled,
                        usable,
                        enrolled: p.enabled,
                        cooled: cooling_secs.is_some(),
                        cooling_secs,
                        tier: Some(label.to_string()),
                        quota_pct: None,
                        bound_proxy_node_id: lookup_proxy(plat, &p.id),
                        pinned_machine_id: lookup_pin(plat, &p.name, &p.id),
                        grokbot_eligible: false,
                    }
                })
                .collect();
            let enrolled_count = accounts.iter().filter(|a| a.enrolled).count();
            let total_count = accounts.len();
            // Copilot 不是面向日常用户的默认渠道，仅在库中已存在记录时才展示在聚合号池总览中。
            if plat == channel::COPILOT && total_count == 0 {
                continue;
            }
            let ready = reg.get(plat).is_some_and(|ch| ch.gate.ready());
            pools.push(UnifiedPlatformPool {
                platform: plat.to_string(),
                label: label.to_string(),
                channel_id: plat.to_string(),
                ready,
                enrolled_count,
                total_count,
                accounts,
            });
        }

        // 4. 通用 API Key / 划算渠道供应商（排除已归入独立号池的内置格式）
        {
            let mut cooling_map = HashMap::new();
            for ch in stored_channels
                .iter()
                .filter(|c| c.platform == channel::PROVIDER)
            {
                if let Some(lane) = self.lane_for(ch) {
                    collect_cooling(&lane.snapshot(), &mut cooling_map);
                }
            }
            let primary = stored_channels
                .iter()
                .find(|c| c.id == channel::PROVIDER)
                .or_else(|| {
                    stored_channels
                        .iter()
                        .find(|c| c.platform == channel::PROVIDER)
                });
            let channel_id = primary
                .map(|c| c.id.clone())
                .unwrap_or_else(|| channel::PROVIDER.to_string());
            let accounts: Vec<UnifiedPoolAccount> = all_providers
                .iter()
                .filter(|p| p.api_format.builtin_pool_id().is_none())
                .map(|p| {
                    let enrolled = stored_channels
                        .iter()
                        .any(|c| c.platform == channel::PROVIDER && c.members.contains_id(&p.id));
                    let cooling_secs = lookup_cooling(&cooling_map, &p.id, &p.name);
                    UnifiedPoolAccount {
                        id: p.id.clone(),
                        label: p.name.clone(),
                        enabled: p.enabled,
                        usable: p.enabled,
                        enrolled,
                        cooled: cooling_secs.is_some(),
                        cooling_secs,
                        tier: Some(p.api_format.as_str().to_string()),
                        quota_pct: None,
                        bound_proxy_node_id: lookup_proxy(channel::PROVIDER, &p.id),
                        pinned_machine_id: lookup_pin(channel::PROVIDER, &p.name, &p.id),
                        grokbot_eligible: false,
                    }
                })
                .collect();
            let enrolled_count = accounts.iter().filter(|a| a.enrolled).count();
            let total_count = accounts.len();
            let ready = reg.get(&channel_id).is_some_and(|ch| ch.gate.ready());
            pools.push(UnifiedPlatformPool {
                platform: channel::PROVIDER.to_string(),
                label: "自定义 / 划算渠道".to_string(),
                channel_id,
                ready,
                enrolled_count,
                total_count,
                accounts,
            });
        }

        pools
    }

    /// 整组设置某平台的参战成员（免手动建通道，首次勾选自动创建同名主通道并切换墓碑默认通道）。
    pub fn pool_set_members(
        &self,
        platform: &str,
        account_ids: Vec<String>,
    ) -> Result<GatewayStatus> {
        let plat = platform.trim().to_ascii_lowercase();
        match plat.as_str() {
            "cursor" | "grokbot" => {
                let all = self.accounts.repo.list()?;
                let mut wanted_emails: Vec<String> = Vec::new();
                for raw in &account_ids {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let email = all
                        .iter()
                        .find(|a| {
                            a.id.to_string() == trimmed || a.email.eq_ignore_ascii_case(trimmed)
                        })
                        .map(|a| a.email.clone())
                        .unwrap_or_else(|| trimmed.to_string());
                    if !wanted_emails.iter().any(|e| e.eq_ignore_ascii_case(&email)) {
                        wanted_emails.push(email);
                    }
                }
                let current = self.roster.list();
                for existing in &current {
                    if !wanted_emails
                        .iter()
                        .any(|w| w.eq_ignore_ascii_case(existing))
                    {
                        self.roster.remove(existing)?;
                        self.lane.forget(existing);
                        self.grokbot_lane.forget(existing);
                    }
                }
                for email in &wanted_emails {
                    if !self.roster.contains(email) {
                        self.roster.add(email)?;
                    }
                }
                self.status()
            }
            other if provider::builtin_pool_spec(other).is_some() => {
                let spec = provider::builtin_pool_spec(other).expect("checked");
                let lane = self.builtin_lanes.get(spec.id);
                let all = aetherhub_store::key_providers::list(&self.db)?;
                for p in all.into_iter().filter(|p| p.api_format == spec.format) {
                    let want = account_ids.iter().any(|raw| {
                        let t = raw.trim();
                        t == p.id || t.eq_ignore_ascii_case(&p.name)
                    });
                    if p.enabled != want {
                        aetherhub_store::key_providers::set_enabled(&self.db, &p.id, want)?;
                        if !want {
                            if let Some(l) = lane {
                                l.forget(&p.name);
                            }
                        }
                    }
                }
                self.status()
            }
            "antigravity" | "chatgpt" | "claude" | "kiro" | "zcode" | "qoder" | "gemini-web"
            | "provider" => {
                let stored = self.store.list();
                let primary = stored
                    .iter()
                    .find(|c| c.id == plat)
                    .or_else(|| stored.iter().find(|c| c.platform == plat));
                let members = self.resolve_members(&plat, &account_ids)?;
                let current_default = self.settings().default_channel;
                let default_is_tombstone = current_default != channel::MESH
                    && self
                        .view()
                        .get(&current_default)
                        .is_none_or(|ch| ch.gate.unavailable_reason().is_some());

                if let Some(ch) = primary {
                    let before = ch.members.list();
                    self.store.set_members(&ch.id, members.clone())?;
                    if let Ok(lane) = self.channel_lane(&ch.id) {
                        for gone in before
                            .iter()
                            .filter(|m| !members.iter().any(|x| x.id == m.id))
                        {
                            lane.forget(&gone.label);
                        }
                    }
                    if !members.is_empty() && default_is_tombstone {
                        self.write_default_channel(&ch.id)?;
                    }
                    self.rebuild();
                } else if !members.is_empty() {
                    let info = Self::platform_info(&plat)?;
                    let ch_id = if stored.iter().any(|c| c.id == info.id) {
                        let taken: Vec<String> = stored.iter().map(|c| c.id.clone()).collect();
                        platform::suggest_slug(info.id, &taken)
                    } else {
                        info.id.to_string()
                    };
                    self.store.create_with_multiplier(
                        &ch_id,
                        info.id,
                        info.label,
                        members,
                        crate::pricing::DEFAULT_MULTIPLIER_BPS,
                    )?;
                    if default_is_tombstone {
                        self.write_default_channel(&ch_id)?;
                    }
                    self.rebuild();
                }
                self.status()
            }
            other => Err(AppError::invalid(format!("不支持的号池平台：{other}"))),
        }
    }

    /// 单号快捷参战切换（勾选即参战，取消即退出）。
    pub fn pool_toggle_account(
        &self,
        platform: &str,
        account_id: &str,
        enrolled: bool,
    ) -> Result<GatewayStatus> {
        let plat = platform.trim().to_ascii_lowercase();
        let target_id = account_id.trim();
        if target_id.is_empty() {
            return Err(AppError::invalid("账号 ID 不能为空。"));
        }
        let overview = self.pool_overview();
        let pool = overview
            .into_iter()
            .find(|p| {
                p.platform.eq_ignore_ascii_case(&plat)
                    || (plat == "grokbot" && p.platform == channel::CURSOR)
            })
            .ok_or_else(|| AppError::invalid(format!("没有这个号池平台：{plat}")))?;
        let mut next_ids: Vec<String> = pool
            .accounts
            .iter()
            .filter(|a| a.enrolled)
            .map(|a| a.id.clone())
            .collect();
        let matched_id = pool
            .accounts
            .iter()
            .find(|a| a.id == target_id || a.label.eq_ignore_ascii_case(target_id))
            .map(|a| a.id.clone())
            .unwrap_or_else(|| target_id.to_string());
        if enrolled {
            if !next_ids.iter().any(|id| id == &matched_id) {
                next_ids.push(matched_id);
            }
        } else {
            next_ids.retain(|id| id != &matched_id && !id.eq_ignore_ascii_case(target_id));
        }
        self.pool_set_members(&pool.platform, next_ids)
    }

    /// 最近请求的明细，新的在前。
    pub fn requests(&self, limit: usize) -> Vec<LogEntry> {
        self.log.recent(limit)
    }

    pub fn clear_requests(&self) {
        self.log.clear();
    }

    /// 最近的媒体任务。
    pub fn media_jobs(&self, limit: usize) -> Vec<MediaJob> {
        self.media_jobs.recent(limit)
    }

    pub fn recent_usage(&self, limit: usize) -> Result<Vec<RecentRequest>> {
        self.ledger.recent(limit)
    }

    /// 最近 `days` 天的本地用量。`tz_offset_min` 见 [`Ledger::summary`]。
    pub fn usage(&self, days: u32, tz_offset_min: i32) -> Result<UsageSummary> {
        self.ledger.summary(days, tz_offset_min)
    }

    /// 某个平台按账号的合计，给账号卡用。账本按通道记；同一个平台建过几条通道（含删掉的）就把它们
    /// 并起来——老版本只有一条、id 就是平台 id，那几年的账也算在内。
    pub fn platform_account_totals(
        &self,
        platform_id: &str,
        days: u32,
    ) -> Result<Vec<crate::NamedUsage>> {
        let mut ids = self.store.ids_ever(platform_id);
        if !ids.iter().any(|i| i == platform_id) {
            ids.push(platform_id.to_string());
        }
        let mut merged: Vec<crate::NamedUsage> = Vec::new();
        for id in &ids {
            for row in self.ledger.channel_account_totals(id, days)? {
                match merged.iter_mut().find(|m| m.name == row.name) {
                    Some(m) => {
                        m.calls += row.calls;
                        m.errors += row.errors;
                        m.tokens += row.tokens;
                        m.cache_write_tokens += row.cache_write_tokens;
                        m.base_cost_micros += row.base_cost_micros;
                        m.billed_micros += row.billed_micros;
                    }
                    None => merged.push(row),
                }
            }
        }
        merged.sort_by_key(|row| std::cmp::Reverse(row.calls));
        Ok(merged)
    }

    /// 把号放进接力队。名单外的号网关一概不碰，所以这一步只能由用户点出来。
    pub fn enroll(&self, emails: &[String]) -> Result<GatewayStatus> {
        for e in emails {
            self.roster.add(e)?;
        }
        self.status()
    }

    /// 把号移出接力队；它若正是当前号，接力立刻转到下一个。
    pub fn unenroll(&self, email: &str) -> Result<GatewayStatus> {
        self.roster.remove(email)?;
        self.lane().forget(email);
        self.grokbot_lane.forget(email);
        self.status()
    }

    /// 设置页改了 Cursor 目录之后立刻换读者。网关不用重启：下一请求读新库。
    pub fn retarget_cursor(&self, cursor: aetherhub_cursor::Cursor) {
        self.cursor_login.retarget(Arc::new(cursor));
    }

    pub fn settings(&self) -> GatewaySettings {
        read_settings(&self.db)
    }

    /// 改设置并落库。端口的改动要重启网关才生效，`status().restart_needed` 会说。
    pub fn update_settings(&self, patch: SettingsPatch) -> Result<GatewaySettings> {
        let mut s = self.settings();
        if let Some(p) = patch.port {
            if p < 1024 {
                return Err(AppError::invalid("端口要在 1024 以上。"));
            }
            s.port = p;
        }
        if let Some(raw_host) = patch.bind_host {
            s.bind_host = normalize_bind_host(&raw_host).map_err(AppError::invalid)?;
        }
        if let Some(a) = patch.autostart {
            s.autostart = a;
        }
        if let Some(fm) = patch.force_model {
            let trimmed = fm.trim().to_string();
            s.force_model = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
        }
        if let Some(dc) = patch.default_channel {
            // 认用户建的通道（原样比），再认内置的 Cursor / Mesh 和平台别名。
            let Some(id) = self.view().canonical_id(&dc) else {
                return Err(AppError::invalid(format!(
                    "没有这条通道：{}。默认通道得是一条已经建好的通道。",
                    dc.trim()
                )));
            };
            s.default_channel = id.to_string();
        }
        let mut proxy_changed = false;
        if let Some(raw_proxy) = patch.proxy_url {
            let next_proxy = crate::outbound::normalize_proxy_url(Some(&raw_proxy))
                .map_err(AppError::invalid)?;
            proxy_changed = s.proxy_url != next_proxy;
            s.proxy_url = next_proxy;
        }
        let mut public_url_changed = false;
        if let Some(raw_pub) = patch.public_url {
            let next_pub = normalize_public_url(Some(&raw_pub)).map_err(AppError::invalid)?;
            public_url_changed = s.public_url != next_pub;
            s.public_url = next_pub;
        }
        settings::set(&self.db, SETTING_PORT, &s.port)?;
        settings::set(&self.db, SETTING_BIND_HOST, &s.bind_host)?;
        settings::set(&self.db, SETTING_AUTOSTART, &s.autostart)?;
        settings::set(
            &self.db,
            SETTING_FORCE_MODEL,
            &s.force_model.clone().unwrap_or_default(),
        )?;
        settings::set(
            &self.db,
            SETTING_PROXY_URL,
            &s.proxy_url.clone().unwrap_or_default(),
        )?;
        settings::set(
            &self.db,
            SETTING_PUBLIC_URL,
            &s.public_url.clone().unwrap_or_default(),
        )?;
        self.write_default_channel(&s.default_channel)?;
        if public_url_changed {
            *self.public_url.write().expect("public url") = s.public_url.clone();
            if let Ok(mut running) = self.running.lock() {
                if let Some(r) = running.as_mut() {
                    r.settings.public_url = s.public_url.clone();
                }
            }
        }
        if proxy_changed {
            // 同步给全部 8 个上游服务与通道表，且同步给 running.settings 免得界面误报「需重启」。
            self.propagate_proxy(s.proxy_url.clone());
            self.rebuild();
            if let Ok(mut running) = self.running.lock() {
                if let Some(r) = running.as_mut() {
                    r.settings.proxy_url = s.proxy_url.clone();
                }
            }
        }
        Ok(s)
    }

    /// 落库默认通道，并让正在听的网关下一发就照它走。
    fn write_default_channel(&self, id: &str) -> Result<()> {
        settings::set(&self.db, SETTING_DEFAULT_CHANNEL, &id)?;
        *self.default_channel.write().expect("default channel") = id.to_string();
        if let Ok(mut running) = self.running.lock() {
            if let Some(r) = running.as_mut() {
                r.settings.default_channel = id.to_string();
            }
        }
        Ok(())
    }

    fn lane(&self) -> Arc<RelayLane> {
        self.lane.clone()
    }

    /// 取本地口令；没有就生成一把存起来，并同步进 `KeyRing`。
    pub fn api_key(&self) -> Result<String> {
        let key = SecretRef::from_raw(SECRET_API_KEY);
        if let Some(existing) = self.secrets.get(&key)? {
            let val = existing.expose().to_string();
            self.sub_keys.set_master_key(Some(val.clone()));
            return Ok(val);
        }
        let fresh = format!("nx-{}", uuid::Uuid::new_v4().simple());
        self.secrets.set(&key, &Secret::new(fresh.clone()))?;
        self.sub_keys.set_master_key(Some(fresh.clone()));
        Ok(fresh)
    }

    /// 已有的口令；还没生成过就是 `None`（只读，不顺手生成）。
    pub fn api_key_if_set(&self) -> Result<Option<String>> {
        let key = SecretRef::from_raw(SECRET_API_KEY);
        Ok(self.secrets.get(&key)?.map(|s| s.expose().to_string()))
    }

    /// 客户端该连的端口：开着就是正在听的那个，关着就是设置里的。
    pub fn effective_port(&self) -> u16 {
        match self.running.lock().expect("running").as_ref() {
            Some(r) => r.addr.port(),
            None => self.settings().port,
        }
    }

    /// 换一把新口令，并**立即刷新内存 `KeyRing`**：正在监听的网关无需重启，旧主口令与旧 `nx_master` JWT 当场失效，新口令立刻生效。
    pub fn rotate_api_key(&self) -> Result<String> {
        let key = SecretRef::from_raw(SECRET_API_KEY);
        let fresh = format!("nx-{}", uuid::Uuid::new_v4().simple());
        self.secrets.set(&key, &Secret::new(fresh.clone()))?;
        self.sub_keys.set_master_key(Some(fresh.clone()));
        Ok(fresh)
    }

    // ---------- 分发子密钥（Sub-Keys）与三段式 Nexus Cursor JWT ----------

    pub fn sub_keys_list(&self) -> Result<Vec<SubKeyView>> {
        self.sub_keys.list()
    }

    pub fn sub_key_create(&self, input: SubKeyInput) -> Result<SubKeyCreated> {
        self.sub_keys.create(input)
    }

    pub fn sub_key_update(&self, id: &str, patch: SubKeyPatch) -> Result<SubKeyView> {
        self.sub_keys.update(id, patch)
    }

    pub fn sub_key_delete(&self, id: &str) -> Result<()> {
        self.sub_keys.delete(id)
    }

    pub fn sub_key_reveal(&self, id: &str) -> Result<String> {
        self.sub_keys.reveal(id)
    }

    pub fn sub_key_settle_reset(&self, id: &str) -> Result<SubKeyView> {
        self.sub_keys.settle_reset(id, Some(&self.ledger))
    }

    pub fn sub_key_statement(&self, id: &str, cny_rate: Option<f64>) -> Result<SubKeyStatement> {
        self.sub_keys.statement(id, cny_rate, Some(&self.ledger))
    }

    pub fn mint_cursor_jwt(&self, sub_key_id: Option<&str>) -> Result<String> {
        let master = self.api_key()?;
        self.sub_keys.mint_cursor_jwt(sub_key_id, &master)
    }

    pub fn keyring(&self) -> std::sync::Arc<std::sync::RwLock<crate::sub_keys::KeyRing>> {
        self.keyring.clone()
    }

    pub fn is_running(&self) -> bool {
        self.running.lock().expect("running").is_some()
    }

    pub async fn start(&self) -> Result<GatewayStatus> {
        if self.is_running() {
            return self.status();
        }
        let mut settings = self.settings();
        self.propagate_proxy(settings.proxy_url.clone());
        *self.public_url.write().expect("public url") = settings.public_url.clone();
        let _api_key = self.api_key()?;
        let cfg = StreamConfig {
            client_type: CLIENT_TYPE.into(),
            force_model: settings.force_model.clone(),
            ..StreamConfig::default()
        };
        // Cursor 通道按这次的设置装；通道表整张重装，正在听的网关和状态快照用同一张。
        *self.cursor_cfg.write().expect("cursor cfg") = cfg;
        self.rebuild();
        let bind_ip: std::net::IpAddr = normalize_bind_host(&settings.bind_host)
            .map_err(AppError::invalid)?
            .parse()
            .map_err(|e| AppError::invalid(format!("监听地址解析失败：{e}")))?;
        let (listener, bound) = bind_near(bind_ip, settings.port).await?;
        if bound.port() != settings.port && settings.port != 0 {
            tracing::warn!(
                from = settings.port,
                to = bound.port(),
                "配置的端口被占，已改用空闲端口并落库"
            );
            settings.port = bound.port();
            settings::set(&self.db, SETTING_PORT, &settings.port)?;
        }

        let gw = Arc::new(Gateway {
            channels: self.slot().clone(),
            api_key: None,
            keyring: self.keyring.clone(),
            sub_keys: Some(self.sub_keys.clone()),
            channel_store: Some(self.store.clone()),
            ledger: Some(self.ledger.clone()),
            media_jobs: Some(self.media_jobs.clone()),
            routes: self.routes.clone(),
            log: Some(self.log.clone()),
            mesh: Some(self.mesh.clone()),
            bound_port: Some(bound.port()),
            public_url: self.public_url.clone(),
            response_cache: Arc::default(),
            session_affinity: Arc::default(),
        });

        let v6_listener = if bound.port() > 0
            && bound.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        {
            let v6_addr = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], bound.port()));
            server::bind(v6_addr).await.ok()
        } else {
            None
        };

        let loopback_only = bound.ip().is_loopback();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let app_router = server::router_for_bind(gw, loopback_only);
        let v6_router = app_router.clone();
        let maint_ledger = self.ledger.clone();
        let maint_jobs = self.media_jobs.clone();
        let task = tokio::spawn(async move {
            let maint = tokio::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(12 * 3_600));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    if let Err(err) = maint_ledger.prune() {
                        tracing::warn!(%err, "后台定时裁剪网关账本失败");
                    }
                    maint_jobs.prune();
                }
            });
            if let Some(v6) = v6_listener {
                let (v6_stop_tx, v6_stop_rx) = oneshot::channel::<()>();
                let v6_task = tokio::spawn(async move {
                    let _ = server::serve(v6, v6_router, async {
                        let _ = v6_stop_rx.await;
                    })
                    .await;
                });
                if let Err(err) = server::serve(listener, app_router, async {
                    let _ = stop_rx.await;
                })
                .await
                {
                    tracing::error!(%err, "网关服务异常退出");
                }
                let _ = v6_stop_tx.send(());
                let _ = tokio::time::timeout(std::time::Duration::from_millis(500), v6_task).await;
            } else if let Err(err) = server::serve(listener, app_router, async {
                let _ = stop_rx.await;
            })
            .await
            {
                tracing::error!(%err, "网关服务异常退出");
            }
            maint.abort();
        });

        tracing::info!(%bound, "网关已开");

        // 开网关时在后台非阻塞同步 ChatGPT 及全部活跃内置号池的实时模型目录（失败静默沿用现有清单，
        // 同时将老库中停留在火山方舟旧模型名的豆包账号自动升级为真实豆包工作台模型）。
        let bg_db = self.db.clone();
        let bg_secrets = self.secrets.clone();
        let bg_chatgpt = self.chatgpt.clone();
        tokio::spawn(async move {
            let outcome = refresh_all_catalogs_with(bg_db, bg_secrets, bg_chatgpt).await;
            if outcome.refreshed_pools > 0 || outcome.refreshed_providers > 0 {
                tracing::info!(
                    refreshed_pools = outcome.refreshed_pools,
                    refreshed_providers = outcome.refreshed_providers,
                    total_models = outcome.total_models,
                    errors = outcome.errors.len(),
                    "网关启动后台模型目录同步完成"
                );
            } else if !outcome.errors.is_empty() {
                tracing::info!(
                    errors = ?outcome.errors,
                    "网关启动后台模型目录同步存在部分失败，已沿用现有清单"
                );
            }
        });
        *self.running.lock().expect("running") = Some(Running {
            addr: bound,
            started_at: SystemTime::now(),
            settings,
            stop: Some(stop_tx),
            task,
        });
        self.status()
    }

    /// 同步单个供应商 / 内置号池账号的在线模型目录并持久化，同时刷新通道视图。
    pub async fn sync_provider_models(
        &self,
        provider_id: &str,
    ) -> Result<provider::SyncProviderModelsOutcome> {
        let outcome = provider::sync_provider_models(&self.db, &self.secrets, provider_id).await?;
        self.rebuild();
        Ok(outcome)
    }

    /// 批量刷新 ChatGPT 及所有活跃内置号池的在线模型目录：
    /// 按 `(api_format, realm)` 分组，每组仅抽取 1 个健康账号探源并将结果广播写回同组全部启用账号，
    /// 避免多账号号池重复轰炸上游；严格遵循强隔离代理与单池 15s 超时。
    pub async fn refresh_all_catalogs(&self) -> CatalogRefreshOutcome {
        let outcome =
            refresh_all_catalogs_with(self.db.clone(), self.secrets.clone(), self.chatgpt.clone())
                .await;
        if outcome.refreshed_providers > 0 {
            self.rebuild();
        }
        outcome
    }

    pub async fn stop(&self) -> Result<GatewayStatus> {
        let running = self.running.lock().expect("running").take();
        if let Some(mut r) = running {
            if let Some(tx) = r.stop.take() {
                let _ = tx.send(());
            }
            // 优雅关停最多等两秒；在途的长流就让它断，用户点了关就是要它关。
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), &mut r.task).await;
            r.task.abort();
            tracing::info!(addr = %r.addr, "网关已关");
        }
        self.status()
    }

    pub fn set_current(&self, label: &str) -> Result<GatewayStatus> {
        self.lane().set_current(label);
        self.status()
    }

    pub fn reset_lane(&self) -> Result<GatewayStatus> {
        self.lane().reset();
        self.grokbot_lane.reset();
        self.status()
    }

    pub async fn test_proxy(&self, proxy_url: &str) -> Result<crate::outbound::ProxyTestOutcome> {
        crate::outbound::test_outbound_proxy(proxy_url)
            .await
            .map_err(AppError::invalid)
    }

    pub fn list_proxy_nodes(&self) -> Vec<aetherhub_store::proxy_nodes::ProxyNode> {
        aetherhub_store::proxy_nodes::list_nodes(&self.db)
    }

    pub fn upsert_proxy_node(
        &self,
        mut input: aetherhub_store::proxy_nodes::ProxyNodeInput,
    ) -> Result<aetherhub_store::proxy_nodes::ProxyNode> {
        let normalized = crate::outbound::normalize_proxy_url(Some(&input.url))
            .map_err(AppError::invalid)?
            .ok_or_else(|| AppError::invalid("代理地址不能为空。"))?;
        input.url = normalized;
        let saved = aetherhub_store::proxy_nodes::upsert_node(&self.db, input)?;
        self.sync_account_proxies();
        Ok(saved)
    }

    pub fn delete_proxy_node(&self, node_id: &str) -> Result<bool> {
        let removed = aetherhub_store::proxy_nodes::delete_node(&self.db, node_id)?;
        if removed {
            self.sync_account_proxies();
        }
        Ok(removed)
    }

    pub fn list_account_proxy_bindings(
        &self,
    ) -> Vec<aetherhub_store::proxy_nodes::AccountProxyBinding> {
        aetherhub_store::proxy_nodes::list_bindings(&self.db)
    }

    pub fn bind_account_proxy(
        &self,
        platform: &str,
        account_id: &str,
        node_id: Option<&str>,
    ) -> Result<Vec<aetherhub_store::proxy_nodes::AccountProxyBinding>> {
        let bindings =
            aetherhub_store::proxy_nodes::bind_account(&self.db, platform, account_id, node_id)?;
        self.sync_account_proxies();
        Ok(bindings)
    }

    /// 按平台（或 `"all"` 全平台）收集现有账号 ID 并均衡分配到启用中的代理节点。
    pub fn auto_assign_account_proxies(
        &self,
        platform: &str,
        mode: aetherhub_store::proxy_nodes::AutoAssignMode,
    ) -> Result<aetherhub_store::proxy_nodes::AutoAssignOutcome> {
        let plat = platform.trim().to_ascii_lowercase();
        if plat == "all" {
            let mut total_assigned = 0usize;
            let mut total_accounts = 0usize;
            let mut enabled_nodes = 0usize;
            let mut platforms: Vec<&str> = vec![
                "cursor",
                "chatgpt",
                "antigravity",
                "claude",
                "kiro",
                "qoder",
                "zcode",
                "provider",
            ];
            for spec in provider::BUILTIN_POOL_SPECS {
                platforms.push(spec.id);
            }
            for p in platforms {
                let out = self.auto_assign_account_proxies(p, mode)?;
                total_assigned += out.assigned;
                total_accounts += out.total_accounts;
                enabled_nodes = enabled_nodes.max(out.enabled_nodes);
            }
            let bindings = aetherhub_store::proxy_nodes::list_bindings(&self.db);
            return Ok(aetherhub_store::proxy_nodes::AutoAssignOutcome {
                platform: "all".into(),
                assigned: total_assigned,
                total_accounts,
                enabled_nodes,
                bindings,
                ..Default::default()
            });
        }
        let ids: Vec<String> = match plat.as_str() {
            "chatgpt" | "codex" => self
                .chatgpt
                .list()?
                .into_iter()
                .map(|a| a.id.to_string())
                .collect(),
            "claude" => self
                .claude
                .list()?
                .into_iter()
                .map(|a| a.id.to_string())
                .collect(),
            "antigravity" => self
                .antigravity
                .list()?
                .into_iter()
                .map(|a| a.id.to_string())
                .collect(),
            "kiro" => self
                .kiro
                .list()?
                .into_iter()
                .map(|a| a.id.to_string())
                .collect(),
            "qoder" => self
                .qoder
                .list()?
                .into_iter()
                .map(|a| a.id.to_string())
                .collect(),
            "zcode" => self
                .zcode
                .list()?
                .into_iter()
                .map(|a| a.id.to_string())
                .collect(),
            "gemini-web" => self
                .gemini_web
                .list()?
                .into_iter()
                .map(|a| a.id.to_string())
                .collect(),
            "cursor" => self
                .accounts
                .repo
                .list()?
                .into_iter()
                .filter(|a| a.archived_at.is_none())
                .map(|a| a.id.to_string())
                .collect(),
            other if provider::builtin_pool_spec(other).is_some() => {
                let spec = provider::builtin_pool_spec(other).expect("checked");
                aetherhub_store::key_providers::list(&self.db)?
                    .into_iter()
                    .filter(|p| p.api_format == spec.format)
                    .map(|p| p.id)
                    .collect()
            }
            "provider" => aetherhub_store::key_providers::list(&self.db)?
                .into_iter()
                .filter(|p| p.api_format.builtin_pool_id().is_none())
                .map(|p| p.id)
                .collect(),
            other => {
                return Err(AppError::invalid(format!(
                    "不支持按平台自动分配代理节点：{other}"
                )))
            }
        };
        let canonical = if plat == "codex" {
            "chatgpt"
        } else if let Some(spec) = provider::builtin_pool_spec(&plat) {
            spec.id
        } else {
            &plat
        };
        let outcome =
            aetherhub_store::proxy_nodes::auto_assign_accounts(&self.db, canonical, &ids, mode)?;
        self.sync_account_proxies();
        Ok(outcome)
    }

    pub async fn clash_verge_detect(
        &self,
        custom_dir: Option<&str>,
    ) -> Result<crate::clash_verge::ClashVergeDetection> {
        Ok(crate::clash_verge::detect_clash_verge(custom_dir).await)
    }

    pub async fn clash_verge_import_nodes(
        &self,
        options: crate::clash_verge::ClashImportOptions,
    ) -> Result<crate::clash_verge::ClashImportOutcome> {
        let out = crate::clash_verge::import_clash_verge_nodes(&self.db, options).await?;
        self.sync_account_proxies();
        Ok(out)
    }

    pub async fn clash_verge_apply_listeners(
        &self,
        options: crate::clash_verge::ClashApplyListenersOptions,
    ) -> Result<crate::clash_verge::ClashApplyListenersOutcome> {
        crate::clash_verge::apply_clash_verge_listeners(&self.db, options).await
    }

    pub async fn clash_verge_rollback_listeners(
        &self,
        custom_dir: Option<&str>,
    ) -> Result<crate::clash_verge::ClashRollbackOutcome> {
        crate::clash_verge::rollback_clash_verge_listeners(&self.db, custom_dir).await
    }

    pub async fn evaluate_proxy_nodes(
        &self,
        node_ids: Option<Vec<String>>,
        concurrency: Option<usize>,
    ) -> Result<Vec<crate::proxy_quality::NodeEvaluationResult>> {
        crate::proxy_quality::evaluate_nodes_batch(&self.db, node_ids.as_deref(), concurrency).await
    }

    pub fn smart_auto_assign_account_proxies(
        &self,
        options: aetherhub_store::proxy_nodes::SmartAssignOptions,
    ) -> Result<aetherhub_store::proxy_nodes::AutoAssignOutcome> {
        crate::proxy_allocator::execute_smart_assign(self, options).map_err(AppError::invalid)
    }

    pub fn list_account_priority_profiles(
        &self,
        platform: &str,
    ) -> Vec<crate::proxy_allocator::AccountPriorityProfile> {
        crate::proxy_allocator::collect_account_priority_profiles(self, platform)
    }

    /// 收集指定平台的全部 `(account_id, account_label)`，供批量线路分配与固定机器码锁定复用。
    pub(crate) fn collect_platform_accounts_for_isolation(
        &self,
        platform: &str,
    ) -> Vec<(String, String)> {
        let plat = platform.trim().to_ascii_lowercase();
        match plat.as_str() {
            "cursor" => self
                .accounts
                .repo
                .list()
                .unwrap_or_default()
                .into_iter()
                .filter(|a| a.archived_at.is_none())
                .map(|a| (a.id.to_string(), a.email))
                .collect(),
            "chatgpt" | "codex" => self
                .chatgpt
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| {
                    let lbl = a.email.clone().unwrap_or_else(|| a.account_ref.clone());
                    (a.id.to_string(), lbl)
                })
                .collect(),
            "antigravity" => self
                .antigravity
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a.id.to_string(), a.label))
                .collect(),
            "claude" => self
                .claude
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a.id.to_string(), a.label))
                .collect(),
            "kiro" => self
                .kiro
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a.id.to_string(), a.label()))
                .collect(),
            "qoder" => self
                .qoder
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a.id.to_string(), a.label))
                .collect(),
            "zcode" => self
                .zcode
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a.id.to_string(), a.label()))
                .collect(),
            "gemini-web" => self
                .gemini_web
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| (a.id.to_string(), a.label))
                .collect(),
            other => {
                let target_fmt = provider::builtin_pool_spec(other).map(|s| s.format);
                aetherhub_store::key_providers::list(&self.db)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| match target_fmt {
                        Some(fmt) => p.api_format == fmt,
                        None => p.api_format.builtin_pool_id().is_none(),
                    })
                    .map(|p| (p.id, p.name))
                    .collect()
            }
        }
    }

    /// 对单个刚导入/登录的账号原子应用代理绑定（支持 `"__auto__"` 均衡分配）与 64 位独立固定机器码锁定。
    pub fn apply_account_isolation(
        &self,
        platform: &str,
        account_id: &str,
        account_label: &str,
        proxy_node_id: Option<&str>,
        auto_pin_machine_id: bool,
    ) -> Result<AccountIsolationOutcome> {
        let _iso_guard = self
            .isolation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let plat = platform.trim().to_ascii_lowercase();
        let canonical = if plat == "codex" {
            "chatgpt".to_string()
        } else if let Some(spec) = provider::builtin_pool_spec(&plat) {
            spec.id.to_string()
        } else {
            plat
        };

        let mut bound_proxy_node_id: Option<String> = None;
        if let Some(raw_node) = proxy_node_id.map(str::trim).filter(|s| !s.is_empty()) {
            if raw_node == "__auto__" {
                let nodes: Vec<_> = aetherhub_store::proxy_nodes::list_nodes(&self.db)
                    .into_iter()
                    .filter(|n| n.enabled)
                    .collect();
                if !nodes.is_empty() {
                    let bindings = aetherhub_store::proxy_nodes::list_bindings(&self.db);
                    let existing = bindings
                        .iter()
                        .find(|b| b.platform == canonical && b.account_id == account_id);
                    if let Some(b) = existing {
                        bound_proxy_node_id = Some(b.node_id.clone());
                    } else {
                        let mut counts: HashMap<String, usize> = HashMap::new();
                        for b in &bindings {
                            *counts.entry(b.node_id.clone()).or_insert(0) += 1;
                        }
                        if let Some(best) = nodes
                            .into_iter()
                            .min_by_key(|n| counts.get(&n.id).copied().unwrap_or(0))
                        {
                            let _ = aetherhub_store::proxy_nodes::bind_account(
                                &self.db,
                                &canonical,
                                account_id,
                                Some(&best.id),
                            );
                            bound_proxy_node_id = Some(best.id);
                        }
                    }
                }
            } else {
                let _ = aetherhub_store::proxy_nodes::bind_account(
                    &self.db,
                    &canonical,
                    account_id,
                    Some(raw_node),
                );
                bound_proxy_node_id = Some(raw_node.to_string());
            }
        }

        let mut pinned_machine_id: Option<String> = None;
        if auto_pin_machine_id {
            let id_key = account_id.trim().to_ascii_lowercase();
            let lbl_key = account_label.trim().to_ascii_lowercase();
            let ns_id_key = (!id_key.is_empty()).then(|| format!("{canonical}:{id_key}"));
            let ns_lbl_key = (!lbl_key.is_empty()).then(|| format!("{canonical}:{lbl_key}"));
            if ns_id_key.is_some() || ns_lbl_key.is_some() {
                let mut policy = self.routing_policy();
                let existing_pin = ns_id_key
                    .as_ref()
                    .and_then(|k| policy.account_machine_pins.get(k))
                    .or_else(|| {
                        ns_lbl_key
                            .as_ref()
                            .and_then(|k| policy.account_machine_pins.get(k))
                    })
                    .or_else(|| {
                        (!lbl_key.is_empty())
                            .then(|| policy.account_machine_pins.get(&lbl_key))
                            .flatten()
                    })
                    .or_else(|| {
                        (!id_key.is_empty())
                            .then(|| policy.account_machine_pins.get(&id_key))
                            .flatten()
                    })
                    .cloned();
                let pin = existing_pin.unwrap_or_else(crate::outbound::generate_machine_id_hex);
                let mut changed = false;
                if let Some(k) = ns_id_key {
                    if policy.account_machine_pins.get(&k).map(String::as_str) != Some(pin.as_str())
                    {
                        policy.account_machine_pins.insert(k, pin.clone());
                        changed = true;
                    }
                }
                if let Some(k) = ns_lbl_key {
                    if policy.account_machine_pins.get(&k).map(String::as_str) != Some(pin.as_str())
                    {
                        policy.account_machine_pins.insert(k, pin.clone());
                        changed = true;
                    }
                }
                if changed {
                    let _ = self.set_routing_policy(policy);
                }
                pinned_machine_id = Some(pin);
            }
        }

        self.sync_account_proxies();
        Ok(AccountIsolationOutcome {
            bound_proxy_node_id,
            pinned_machine_id,
        })
    }

    /// 一键为指定平台（或全 18 渠道）所有尚未锁定固定机器码的账号生成并持久化独立 64 位机器码。
    pub fn auto_pin_missing_machine_ids(&self, platform: Option<&str>) -> Result<AutoPinOutcome> {
        let _iso_guard = self
            .isolation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let targets: Vec<String> = match platform
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all")
        {
            Some(p) => vec![p.to_ascii_lowercase()],
            None => {
                let mut all: Vec<String> = vec![
                    "cursor",
                    "chatgpt",
                    "antigravity",
                    "claude",
                    "kiro",
                    "qoder",
                    "zcode",
                    "provider",
                ]
                .into_iter()
                .map(str::to_string)
                .collect();
                for spec in provider::BUILTIN_POOL_SPECS {
                    all.push(spec.id.to_string());
                }
                all
            }
        };

        let mut policy = self.routing_policy();
        let mut pinned = 0usize;
        let mut already_pinned = 0usize;
        let mut total = 0usize;
        let mut changed = false;

        for plat in &targets {
            let canonical = if plat == "codex" {
                "chatgpt".to_string()
            } else if let Some(spec) = provider::builtin_pool_spec(plat) {
                spec.id.to_string()
            } else {
                plat.clone()
            };
            for (acc_id, acc_label) in self.collect_platform_accounts_for_isolation(plat) {
                total += 1;
                let lbl_key = acc_label.trim().to_ascii_lowercase();
                let id_key = acc_id.trim().to_ascii_lowercase();
                let ns_id = (!id_key.is_empty()).then(|| format!("{canonical}:{id_key}"));
                let ns_lbl = (!lbl_key.is_empty()).then(|| format!("{canonical}:{lbl_key}"));
                if ns_id.is_none() && ns_lbl.is_none() {
                    continue;
                }
                if ns_id
                    .as_ref()
                    .is_some_and(|k| policy.account_machine_pins.contains_key(k))
                    || ns_lbl
                        .as_ref()
                        .is_some_and(|k| policy.account_machine_pins.contains_key(k))
                    || (!lbl_key.is_empty() && policy.account_machine_pins.contains_key(&lbl_key))
                    || (!id_key.is_empty() && policy.account_machine_pins.contains_key(&id_key))
                {
                    already_pinned += 1;
                } else {
                    let fresh = crate::outbound::generate_machine_id_hex();
                    if let Some(k) = ns_id {
                        policy.account_machine_pins.insert(k, fresh.clone());
                    }
                    if let Some(k) = ns_lbl {
                        policy.account_machine_pins.insert(k, fresh);
                    }
                    pinned += 1;
                    changed = true;
                }
            }
        }

        if changed {
            self.set_routing_policy(policy)?;
        } else {
            self.sync_account_proxies();
        }
        Ok(AutoPinOutcome {
            pinned,
            already_pinned,
            total,
        })
    }

    pub fn status(&self) -> Result<GatewayStatus> {
        let settings = self.settings();
        let running = self.running.lock().expect("running");
        let (info, restart_needed) = match running.as_ref() {
            Some(r) => (
                Some(RunningInfo {
                    addr: r.addr.to_string(),
                    base_url: client_base_url(r.addr),
                    started_at: aetherhub_core::clock::iso_from_millis(
                        r.started_at
                            .duration_since(SystemTime::UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(0),
                    )
                    .unwrap_or_default(),
                }),
                r.settings != settings,
            ),
            None => (None, false),
        };
        drop(running);
        let key_ref = SecretRef::from_raw(SECRET_API_KEY);
        let api_key_set = self.secrets.get(&key_ref)?.is_some();
        Ok(GatewayStatus {
            lane: self.lane().snapshot(),
            channels: self.channel_snapshots(),
            media_jobs: self.media_jobs.recent(20),
            routes: self.routes(),
            running: info,
            restart_needed,
            api_key_set,
            cursor_inference_unavailable_reason: self
                .view()
                .get(channel::CURSOR)
                .and_then(|cursor| cursor.gate.unavailable_reason()),
            settings,
        })
    }
}

fn catalog_realm_key(format: aetherhub_store::key_providers::ApiFormat, base_url: &str) -> String {
    use aetherhub_store::key_providers::ApiFormat;
    match format {
        ApiFormat::Workbuddy => {
            if provider::workbuddy::is_cn_realm(base_url) {
                "cn".to_string()
            } else {
                "intl".to_string()
            }
        }
        ApiFormat::Trae => {
            if provider::trae::is_cn_base_url(base_url) {
                "cn".to_string()
            } else {
                "intl".to_string()
            }
        }
        ApiFormat::Doubao => "default".to_string(),
        _ => base_url.trim().trim_end_matches('/').to_ascii_lowercase(),
    }
}

fn upgrade_legacy_doubao_members(
    db: &Db,
    members: &[aetherhub_store::key_providers::KeyProvider],
) -> usize {
    let seed: Vec<String> = provider::doubao::SEED_MODELS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut upgraded = 0usize;
    for m in members {
        if m.api_format == aetherhub_store::key_providers::ApiFormat::Doubao
            && provider::is_legacy_doubao_list(&m.models)
        {
            let merged = provider::merge_synced_models(m.api_format, &m.models, seed.clone());
            if aetherhub_store::key_providers::update_models(db, &m.id, merged).is_ok() {
                upgraded += 1;
            }
        }
    }
    upgraded
}

async fn refresh_all_catalogs_with(
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    chatgpt: Arc<ChatGptService>,
) -> CatalogRefreshOutcome {
    use aetherhub_store::key_providers::{self, ApiFormat, KeyProvider};
    use std::collections::BTreeMap;
    use std::time::Duration;

    const PER_POOL_TIMEOUT: Duration = Duration::from_secs(15);

    let mut refreshed_pools = 0usize;
    let mut refreshed_providers = 0usize;
    let mut total_models = 0usize;
    let mut errors: Vec<String> = Vec::new();

    // 1. ChatGPT / Codex 订阅号池
    if subscriptions::channel_ready(chatgpt.as_ref()) {
        match tokio::time::timeout(PER_POOL_TIMEOUT, chatgpt.refresh_models_any()).await {
            Ok(Ok(list)) => {
                refreshed_pools += 1;
                total_models += list.len();
                tracing::info!(count = list.len(), "Codex 模型目录已更新");
            }
            Ok(Err(err)) => {
                tracing::info!(%err, "拉 Codex 模型目录失败，沿用现有清单");
                errors.push(format!("chatgpt：{err}"));
            }
            Err(_) => {
                errors.push("chatgpt：同步模型目录超时（15s）".to_string());
            }
        }
    }

    // 2. 所有活跃内置号池：按 (api_format, realm) 分组，每组仅挑 1 个健康账号探源并广播写回同组全部启用账号
    let all_providers = key_providers::list(&db).unwrap_or_default();
    let mut groups: BTreeMap<(String, String), Vec<KeyProvider>> = BTreeMap::new();
    for p in all_providers {
        if !p.enabled {
            continue;
        }
        if !matches!(
            p.api_format,
            ApiFormat::Doubao
                | ApiFormat::Workbuddy
                | ApiFormat::Trae
                | ApiFormat::Loomy
                | ApiFormat::Quwork
                | ApiFormat::Raccoon
                | ApiFormat::Codearts
                | ApiFormat::Kimicode
                | ApiFormat::Catpaw
                | ApiFormat::QwenCode
                | ApiFormat::Iflow
                | ApiFormat::BailianCoding
                | ApiFormat::OpencodeZen
                | ApiFormat::Copilot
        ) {
            continue;
        }
        let realm = catalog_realm_key(p.api_format, &p.base_url);
        groups
            .entry((p.api_format.as_str().to_string(), realm))
            .or_default()
            .push(p);
    }

    let strict_isolation = crate::outbound::strict_proxy_isolation_enabled();

    for ((fmt_name, realm), members) in groups {
        let Some(first) = members.first() else {
            continue;
        };
        let plat = first.api_format.builtin_pool_id().unwrap_or(&fmt_name);

        let eligible: Vec<&KeyProvider> = members
            .iter()
            .filter(|p| {
                if !strict_isolation {
                    return true;
                }
                let scope = format!("{plat}:{}", p.id);
                let prov_scope = format!("provider:{}", p.id);
                crate::outbound::has_bound_proxy_for_scope(&scope)
                    || crate::outbound::has_bound_proxy_for_scope(&prov_scope)
            })
            .collect();

        if eligible.is_empty() {
            let upgraded = upgrade_legacy_doubao_members(&db, &members);
            refreshed_providers += upgraded;
            errors.push(format!("{plat}({realm})：强隔离已跳过（未绑定专属代理）"));
            continue;
        }

        // 优先挑选未过期（或具备 refresh_token 可自动续期）的健康代表账号
        let rep = eligible
            .iter()
            .copied()
            .find(|p| {
                let Ok(sec) = key_providers::load_key(secrets.as_ref(), &p.id) else {
                    return false;
                };
                if p.api_format == ApiFormat::Workbuddy {
                    !provider::workbuddy::is_token_expired(sec.expose(), 0)
                        || provider::workbuddy::WorkBuddyCredentials::parse(sec.expose())
                            .has_refresh_token()
                } else {
                    !sec.expose().trim().is_empty()
                }
            })
            .unwrap_or(eligible[0]);

        match tokio::time::timeout(
            PER_POOL_TIMEOUT,
            provider::probe_provider_models(
                &db,
                secrets.as_ref(),
                Some(&rep.id),
                &rep.base_url,
                rep.api_format,
                rep.auth_field,
                "",
            ),
        )
        .await
        {
            Ok(Ok(live)) if !live.is_empty() => {
                refreshed_pools += 1;
                total_models += live.len();
                for m in &members {
                    let merged =
                        provider::merge_synced_models(m.api_format, &m.models, live.clone());
                    if merged.is_empty() {
                        continue;
                    }
                    if merged == m.models {
                        refreshed_providers += 1;
                    } else if let Err(err) = key_providers::update_models(&db, &m.id, merged) {
                        errors.push(format!("{}：写回模型目录失败：{err}", m.name));
                    } else {
                        refreshed_providers += 1;
                    }
                }
            }
            Ok(Ok(_)) => {
                let upgraded = upgrade_legacy_doubao_members(&db, &members);
                refreshed_providers += upgraded;
                errors.push(format!("{plat}({realm})：上游返回空模型列表"));
            }
            Ok(Err(err)) => {
                let upgraded = upgrade_legacy_doubao_members(&db, &members);
                refreshed_providers += upgraded;
                errors.push(format!("{plat}({realm})：{err}"));
            }
            Err(_) => {
                let upgraded = upgrade_legacy_doubao_members(&db, &members);
                refreshed_providers += upgraded;
                errors.push(format!("{plat}({realm})：同步模型目录超时（15s）"));
            }
        }
    }

    CatalogRefreshOutcome {
        refreshed_pools,
        refreshed_providers,
        total_models,
        errors,
    }
}

/// 在 `host:preferred` 上监听；被占了就往后逐个试到 `preferred + PORT_PROBE_SPAN`。
/// `preferred == 0` 是「让系统挑」，不探。
async fn bind_near(
    host: std::net::IpAddr,
    preferred: u16,
) -> Result<(tokio::net::TcpListener, SocketAddr)> {
    let span = if preferred == 0 { 0 } else { PORT_PROBE_SPAN };
    let mut last_err: Option<std::io::Error> = None;
    for offset in 0..=span {
        let Some(port) = preferred.checked_add(offset) else {
            break;
        };
        let addr = SocketAddr::new(host, port);
        match server::bind(addr).await {
            Ok(listener) => {
                let bound = listener
                    .local_addr()
                    .map_err(|e| AppError::internal(format!("读取监听地址失败：{e}")))?;
                return Ok((listener, bound));
            }
            Err(err) => last_err = Some(err),
        }
    }
    let detail = last_err.map(|e| format!("：{e}")).unwrap_or_default();
    Err(AppError::new(
        ErrorCode::InvalidInput,
        format!(
            "监听地址 {host} 上从 {preferred} 起的 {} 个端口都被占了或无法绑定{detail}",
            u32::from(span) + 1
        ),
    )
    .with_hint("关掉占着这些端口的程序，确认监听 IP 属于本机网卡，或在网关设置里换一个端口。"))
}

pub fn normalize_public_url(raw: Option<&str>) -> std::result::Result<Option<String>, String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let s = s.trim_end_matches('/');
    if s.chars().count() > 500
        || s.contains(char::is_whitespace)
        || s.contains('?')
        || s.contains('#')
    {
        return Err("公网地址不要带空格、查询参数或片段。".to_string());
    }
    let Some((scheme, rest)) = s.split_once("://") else {
        return Err("公网地址要以 http:// 或 https:// 开头。".to_string());
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("公网地址只支持 http:// 或 https://。".to_string());
    }
    let (hostport, path) = match rest.split_once('/') {
        Some((h, p)) => (h, format!("/{p}")),
        None => (rest, String::new()),
    };
    if hostport.is_empty() || hostport.contains('@') {
        return Err("公网地址主机名不合法。".to_string());
    }
    Ok(Some(format!(
        "{scheme}://{}{path}",
        hostport.to_ascii_lowercase()
    )))
}

fn read_settings(db: &Db) -> GatewaySettings {
    let d = GatewaySettings::default();
    let host_raw: String = settings::get_or(db, SETTING_BIND_HOST, d.bind_host.clone());
    let force_raw: String = settings::get_or(db, SETTING_FORCE_MODEL, String::new());
    let proxy_raw: String = settings::get_or(db, SETTING_PROXY_URL, String::new());
    let pub_raw: String = settings::get_or(db, SETTING_PUBLIC_URL, String::new());
    GatewaySettings {
        port: settings::get_or(db, SETTING_PORT, d.port),
        bind_host: normalize_bind_host(&host_raw).unwrap_or(d.bind_host),
        autostart: settings::get_or(db, SETTING_AUTOSTART, d.autostart),
        force_model: {
            let t = force_raw.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        },
        default_channel: {
            let raw: String = settings::get_or(db, SETTING_DEFAULT_CHANNEL, d.default_channel);
            let id = raw.trim().to_ascii_lowercase();
            if id.is_empty() {
                channel::CURSOR.to_string()
            } else {
                id
            }
        },
        proxy_url: crate::outbound::normalize_proxy_url(Some(&proxy_raw))
            .ok()
            .flatten(),
        public_url: normalize_public_url(Some(&pub_raw)).ok().flatten(),
    }
}

/// 读不出来（老库没有、JSON 坏了）就回到默认策略（开启单 Key 聚合路由 + 跨通道自动容灾）。
fn read_routing_policy(db: &Db) -> RoutingPolicy {
    let policy: RoutingPolicy =
        settings::get_or(db, SETTING_ROUTING_POLICY, RoutingPolicy::default());
    policy.cleaned()
}

/// 读不出来（老库没有、JSON 坏了）就当没有路由：客户端作用域的请求回到默认通道，不至于起不来。
fn read_routes(db: &Db) -> ClientRoutes {
    let routes: ClientRoutes = settings::get_or(db, SETTING_CLIENT_ROUTES, ClientRoutes::new());
    routes
        .into_iter()
        .filter_map(|(client, route)| {
            let client = routes::parse_client(&client)?;
            let route = route.cleaned();
            (!route.model.is_empty()).then(|| (client.to_string(), route))
        })
        .collect()
}

fn build_lane(
    cursor: Arc<dyn LoginReader>,
    accounts: Arc<AccountsService>,
    roster: Arc<Roster>,
) -> (Arc<CursorLoginSource>, RelayLane) {
    // 顺序就是接力顺序：Cursor 正登着的号先（真机码），再托管号。
    let cursor_login = Arc::new(CursorLoginSource::new(cursor));
    let sources: Vec<Arc<dyn Source>> = vec![
        cursor_login.clone(),
        Arc::new(StoredAccountsSource::new(accounts, CLIENT_TYPE)),
    ];
    (cursor_login, RelayLane::new(sources, roster))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherhub_cursor::Cursor;
    use aetherhub_store::MemorySecrets;

    struct Parts {
        db: Arc<Db>,
        secrets: Arc<dyn SecretStore>,
        cursor: Arc<Cursor>,
        accounts: Arc<AccountsService>,
        chatgpt: Arc<ChatGptService>,
    }

    fn parts() -> Parts {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecrets::new());
        Parts {
            cursor: Arc::new(Cursor::at("/tmp/definitely-not-a-cursor-dir")),
            accounts: Arc::new(AccountsService::new(db.clone(), secrets.clone())),
            chatgpt: Arc::new(ChatGptService::new(db.clone(), secrets.clone())),
            db,
            secrets,
        }
    }

    fn build(p: &Parts) -> GatewayService {
        GatewayService::new(
            p.db.clone(),
            p.secrets.clone(),
            p.cursor.clone(),
            p.accounts.clone(),
            p.chatgpt.clone(),
        )
    }

    fn service() -> GatewayService {
        build(&parts())
    }

    #[test]
    fn settings_default_and_persist() {
        let svc = service();
        assert_eq!(svc.settings(), GatewaySettings::default());
        let s = svc
            .update_settings(SettingsPatch {
                port: Some(9000),
                autostart: Some(true),
                proxy_url: Some(" http://127.0.0.1:7890 ".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(s.port, 9000);
        assert!(s.autostart);
        assert_eq!(s.proxy_url.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(svc.settings(), s, "落库了");

        let cleared = svc
            .update_settings(SettingsPatch {
                proxy_url: Some("".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(cleared.proxy_url, None);
        assert!(
            svc.update_settings(SettingsPatch {
                proxy_url: Some("not-a-proxy".into()),
                ..Default::default()
            })
            .is_err(),
            "非法代理地址必须被拒"
        );
    }

    #[test]
    fn force_model_persists_and_clears() {
        let svc = service();
        assert_eq!(svc.settings().force_model, None);
        let s = svc
            .update_settings(SettingsPatch {
                force_model: Some(" auto ".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(s.force_model.as_deref(), Some("auto"));
        assert_eq!(svc.settings().force_model.as_deref(), Some("auto"));
        let cleared = svc
            .update_settings(SettingsPatch {
                force_model: Some("".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(cleared.force_model, None);
    }

    fn set_default(svc: &GatewayService, id: &str) -> Result<GatewaySettings> {
        svc.update_settings(SettingsPatch {
            default_channel: Some(id.into()),
            ..Default::default()
        })
    }

    fn create(svc: &GatewayService, platform: &str, id: Option<&str>, members: &[&str]) {
        svc.create_channel(ChannelInput {
            platform: platform.into(),
            id: id.map(str::to_string),
            label: None,
            members: members.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        })
        .unwrap();
    }

    #[test]
    fn default_channel_persists_and_rejects_unknown() {
        let svc = service();
        assert_eq!(svc.settings().default_channel, "cursor");
        assert!(
            set_default(&svc, "chatgpt").is_err(),
            "还没建的通道不能设成默认"
        );

        create(&svc, "chatgpt", None, &[]);
        assert_eq!(
            svc.settings().default_channel,
            "chatgpt",
            "第一条通道顺手成为默认：出厂的 Cursor 对话已经停用"
        );
        create(&svc, "claude", Some("claude-work"), &[]);
        assert_eq!(
            svc.settings().default_channel,
            "chatgpt",
            "之后建的不抢默认"
        );

        let s = set_default(&svc, " Claude-Work ").unwrap();
        assert_eq!(s.default_channel, "claude-work");
        assert_eq!(svc.settings().default_channel, "claude-work");
        assert!(set_default(&svc, "openai").is_err());
        assert_eq!(
            set_default(&svc, "cursor").unwrap().default_channel,
            "cursor"
        );
    }

    async fn two_providers(p: &Parts) -> (String, String) {
        use aetherhub_store::key_providers::{self, ApiFormat, AuthField, KeyProviderInput};
        let mut ids = Vec::new();
        for name in ["a-one", "b-two"] {
            let saved = key_providers::save(
                &p.db,
                p.secrets.as_ref(),
                KeyProviderInput {
                    id: None,
                    name: name.into(),
                    website: None,
                    base_url: "https://x.example/v1".into(),
                    api_format: ApiFormat::OpenaiChat,
                    auth_field: AuthField::AuthToken,
                    models: vec!["m".into()],
                    enabled: None,
                    api_key: Some(format!("sk-{name}-0000")),
                },
            )
            .unwrap();
            ids.push(saved.id);
        }
        (ids[0].clone(), ids[1].clone())
    }

    #[tokio::test]
    async fn user_channels_route_only_to_the_accounts_bound_to_them() {
        let p = parts();
        let svc = build(&p);
        let (a, b) = two_providers(&p).await;
        create(&svc, "provider", Some("team-a"), &[&a]);
        create(&svc, "provider", Some("team-b"), &[&b]);
        assert!(
            svc.create_channel(ChannelInput {
                platform: "provider".into(),
                id: Some("team-b".into()),
                ..Default::default()
            })
            .is_err(),
            "重名不行"
        );
        assert!(
            svc.create_channel(ChannelInput {
                platform: "provider".into(),
                id: Some("kiro".into()),
                ..Default::default()
            })
            .is_err(),
            "别的平台的前缀不行"
        );
        assert!(
            svc.create_channel(ChannelInput {
                platform: "provider".into(),
                members: vec!["nope".into()],
                ..Default::default()
            })
            .is_err(),
            "认不出来的号不行"
        );

        let st = svc.status().unwrap();
        let ids: Vec<&str> = st.channels.iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["team-a", "team-b"]);
        assert_eq!(st.channels[0].platform, "provider");
        assert_eq!(
            st.channels[0].prefixes,
            vec!["team-a/", "provider/"],
            "平台前缀给第一条"
        );
        assert_eq!(st.channels[1].prefixes, vec!["team-b/"]);
        assert_eq!(st.channels[0].members.len(), 1);
        assert_eq!(st.channels[0].lane.candidates.len(), 1);
        assert_eq!(st.channels[0].lane.candidates[0].label, "a-one");
        assert_eq!(st.channels[0].lane.available[0].label, "b-two");
        assert!(st.channels[1].ready);

        let reg = svc.view();
        let got = reg.resolve("team-b/m", Capability::Chat);
        assert_eq!(got.channel.id, "team-b");
        assert_eq!(
            got.channel.lane.acquire("team-b/m").await.unwrap().label,
            "b-two"
        );
        assert_eq!(
            reg.resolve("provider/m", Capability::Chat).channel.id,
            "team-a"
        );
        let kiro = reg.resolve("kiro/claude-sonnet-4.5", Capability::Chat);
        assert!(
            kiro.channel
                .gate
                .unavailable_reason()
                .is_some_and(|r| r.contains("还没有 Kiro 通道")),
            "没建通道的平台是墓碑，不落到默认通道"
        );

        // 账号卡上勾通道：b-two 也进 team-a。
        svc.set_account_channels("provider", &b, &["team-a".into(), "team-b".into()])
            .unwrap();
        assert_eq!(svc.store.get("team-a").unwrap().members.len(), 2);
        assert!(svc
            .set_account_channels("provider", &b, &["ghost".into()])
            .is_err());
        // 改名、换成员。
        svc.update_channel(
            "team-a",
            ChannelPatch {
                label: Some("A 组".into()),
                members: Some(vec![b.clone()]),
                ..Default::default()
            },
        )
        .unwrap();
        let st = svc.status().unwrap();
        assert_eq!(st.channels[0].label, "A 组");
        assert_eq!(st.channels[0].members[0].id, b);
        // 号被删掉：从每条通道里拿掉。
        svc.forget_account("provider", &b, "b-two");
        assert!(svc.store.get("team-a").unwrap().members.is_empty());
        assert!(svc.store.get("team-b").unwrap().members.is_empty());
        assert!(!svc.status().unwrap().channels[0].ready);

        // 删掉：前缀成了墓碑，第二条顶上来接平台前缀。
        svc.delete_channel("team-a").unwrap();
        let reg = svc.view();
        assert!(reg
            .resolve("team-a/m", Capability::Chat)
            .channel
            .gate
            .unavailable_reason()
            .is_some_and(|r| r.contains("已经删掉了")));
        assert_eq!(
            reg.resolve("provider/m", Capability::Chat).channel.id,
            "team-b"
        );
        assert!(
            svc.claims_prefix("team-a"),
            "墓碑也算前缀：接入页写配置时照样剥掉"
        );
        assert!(!svc.claims_prefix("openrouter"));
    }

    #[test]
    fn a_second_channel_does_not_take_the_platform_name_by_default() {
        let svc = service();
        create(&svc, "provider", Some("team-a"), &[]);
        // `provider/…` 落在 team-a 上：不写前缀再建一条，起的名字不去抢它。
        create(&svc, "provider", None, &[]);
        let ids: Vec<String> = svc.store.list().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, vec!["team-a", "provider-2"]);
        assert_eq!(svc.store.get("provider-2").unwrap().label, "供应商 2");
        // 明说要叫 provider 也行：它从此接管 `provider/…`。
        create(&svc, "provider", Some("provider"), &[]);
        let reg = svc.view();
        assert_eq!(
            reg.resolve("provider/m", Capability::Chat).channel.id,
            "provider"
        );
    }

    #[tokio::test]
    async fn use_this_account_marks_it_current_in_every_channel_it_is_in() {
        let p = parts();
        let svc = build(&p);
        let (a, b) = two_providers(&p).await;
        create(&svc, "provider", Some("team-a"), &[&a, &b]);
        create(&svc, "provider", Some("team-b"), &[&b]);
        create(&svc, "provider", Some("team-c"), &[&a]);
        let st = svc.platform_set_current("provider", "b-two").unwrap();
        let current = |id: &str| {
            st.channels
                .iter()
                .find(|c| c.id == id)
                .and_then(|c| c.lane.current.clone())
        };
        assert_eq!(current("team-a").as_deref(), Some("b-two"));
        assert_eq!(current("team-b").as_deref(), Some("b-two"));
        assert_eq!(current("team-c"), None, "不在这条通道里的不动");
    }

    #[test]
    fn deleting_the_default_channel_refuses_bare_names_instead_of_picking_another() {
        let svc = service();
        create(&svc, "provider", Some("team-a"), &[]);
        create(&svc, "provider", Some("team-b"), &[]);
        assert_eq!(svc.settings().default_channel, "team-a");
        svc.delete_channel("team-a").unwrap();
        assert_eq!(svc.settings().default_channel, "team-a", "不替用户挑另一条");
        let reg = svc.view();
        let bare = reg.resolve("m", Capability::Chat);
        assert_eq!(
            bare.channel.gate.unavailable_reason(),
            Some(channel::MISSING_DEFAULT_REASON)
        );
    }

    #[tokio::test]
    async fn accounts_do_not_turn_into_channels_by_themselves() {
        // 老版本每个平台恒有一条通道；现在不迁移、也不按号补建，号再多也是用户自己建了才有。
        let p = parts();
        two_providers(&p).await;
        let svc = build(&p);
        assert!(svc.status().unwrap().channels.is_empty());
        assert_eq!(svc.channel_accounts("provider").unwrap().len(), 2);
    }

    #[test]
    fn a_fresh_install_starts_with_no_channels() {
        let svc = service();
        assert!(svc.status().unwrap().channels.is_empty());
        let accounts = svc.channel_accounts("provider").unwrap();
        assert!(accounts.is_empty());
        assert!(svc.channel_accounts("nope").is_err());
    }

    #[test]
    fn settings_reject_bad_values() {
        let svc = service();
        assert!(svc
            .update_settings(SettingsPatch {
                port: Some(80),
                ..Default::default()
            })
            .is_err());
    }

    /// 早先版本把 `gateway.client_type` / `gateway.passthrough_port` 落过库；升级上来这些键
    /// 还在，但网关不再读它们——设置回默认形状，不受旧值影响。
    #[test]
    fn legacy_client_type_and_passthrough_keys_are_ignored() {
        let svc = service();
        settings::set(&svc.db, "gateway.client_type", &"sand").unwrap();
        settings::set(&svc.db, "gateway.passthrough_port", &8788u16).unwrap();
        assert_eq!(svc.settings(), GatewaySettings::default());
    }

    #[test]
    fn api_key_is_generated_once_and_rotates_on_demand() {
        let svc = service();
        assert!(!svc.status().unwrap().api_key_set);
        let a = svc.api_key().unwrap();
        assert!(a.starts_with("nx-"));
        assert_eq!(svc.api_key().unwrap(), a, "第二次拿到同一把");
        assert!(svc.status().unwrap().api_key_set);
        let b = svc.rotate_api_key().unwrap();
        assert_ne!(a, b);
        assert_eq!(svc.api_key().unwrap(), b);
    }

    #[tokio::test]
    async fn start_stop_and_restart_needed() {
        let svc = service();
        svc.update_settings(SettingsPatch {
            port: Some(0), // 让系统挑端口
            ..Default::default()
        })
        .unwrap_err(); // 0 < 1024 被拒——改用直接写库绕过校验
        settings::set(&svc.db, SETTING_PORT, &0u16).unwrap();

        let st = svc.start().await.unwrap();
        let info = st.running.expect("在跑");
        assert!(info.base_url.starts_with("http://127.0.0.1:"));
        assert!(!st.restart_needed);
        assert!(st.api_key_set, "起服务会顺手生成口令");

        // 真的在监听：healthz 通，且没带口令的请求被 401。
        let base = info.base_url.clone();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(
            http.get(format!("{base}/healthz"))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        let res = http
            .post(format!("{base}/v1/chat/completions"))
            .json(&serde_json::json!({ "model": "auto", "messages": [{ "role": "user", "content": "x" }] }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401, "没口令就该被挡");

        // 改了端口 → 提示重启。
        svc.update_settings(SettingsPatch {
            port: Some(9100),
            ..Default::default()
        })
        .unwrap();
        assert!(svc.status().unwrap().restart_needed);

        // 再 start 是幂等的。
        let again = svc.start().await.unwrap();
        assert_eq!(again.running.unwrap().addr, info.addr);

        let stopped = svc.stop().await.unwrap();
        assert!(stopped.running.is_none());
        assert!(!stopped.restart_needed);
        assert!(
            http.get(format!("{base}/healthz")).send().await.is_err(),
            "关了就连不上"
        );
    }

    #[tokio::test]
    async fn a_busy_port_is_skipped_and_the_new_one_is_persisted() {
        // 先占住一个端口，让网关的首选端口撞上它。
        let squatter = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let busy = squatter.local_addr().unwrap().port();
        let svc = service();
        settings::set(&svc.db, SETTING_PORT, &busy).unwrap();

        let st = svc.start().await.unwrap();
        let info = st.running.clone().expect("在跑");
        let port: u16 = info.addr.rsplit(':').next().unwrap().parse().unwrap();
        assert_ne!(port, busy, "被占的端口该被跳过");
        // 用 u32 算：系统分给占位者的临时端口偶尔很高，u16 上 `busy + SPAN` 会溢出（测试偶发 panic）。
        assert!(port > busy && u32::from(port) <= u32::from(busy) + u32::from(PORT_PROBE_SPAN));
        // 换到的端口落库成了新设置，而且不算「设置已改需重启」。
        assert_eq!(svc.settings().port, port);
        assert!(!st.restart_needed);
        svc.stop().await.unwrap();
        drop(squatter);
    }

    #[test]
    fn usage_is_empty_but_answerable_before_any_request() {
        let svc = service();
        let u = svc.usage(7, 480).unwrap();
        assert_eq!(u.days.len(), 7);
        assert_eq!(u.window.calls, 0);
        assert!(u.since.is_none());
    }

    #[test]
    fn status_without_cursor_or_accounts_is_still_answerable() {
        let svc = service();
        let st = svc.status().unwrap();
        assert!(st.running.is_none());
        assert!(st.lane.candidates.is_empty(), "没登录、没托管号");
        assert!(st.lane.available.is_empty());
        assert_eq!(st.settings.port, DEFAULT_PORT);
        assert!(st.channels.is_empty(), "通道是用户建的：一条都还没有");
    }

    /// 界面的侧栏小卡片每 5 秒要一次 `status()`，网关页、概览页也各自轮询。以前每调一次就把
    /// 全部通道重新装一遍，而每条通道的上游都会新建一个 `reqwest::Client`——在 macOS 上这一步要把
    /// 整个系统根证书库读一遍（实测每次 100~300 ms，且在 async 线程上同步阻塞）。几个轮询叠起来，
    /// 工作线程被占满，连 `/healthz` 都得不到调度。
    ///
    /// 这里不数 `build()` 的次数（那是实现细节），只卡可观察的结果：反复读状态必须便宜。
    /// 界限放得很宽（30 次 3 秒），正常实现是毫秒级，而旧实现在这台机器上是 20 秒以上。
    #[test]
    fn polling_status_is_cheap() {
        let svc = service();
        svc.status().unwrap(); // 热身：第一次可以慢一点。
        let started = std::time::Instant::now();
        for _ in 0..30 {
            svc.status().unwrap();
        }
        let took = started.elapsed();
        assert!(
            took < std::time::Duration::from_secs(3),
            "30 次 status() 用了 {took:?}：读状态不该每次重新装通道（每条通道新建一个 HTTP 客户端）"
        );
    }

    /// 同上，模型广场的目录也是轮询来的。
    #[test]
    fn building_the_catalog_is_cheap() {
        let svc = service();
        svc.catalog();
        let started = std::time::Instant::now();
        for _ in 0..30 {
            svc.catalog();
        }
        let took = started.elapsed();
        assert!(
            took < std::time::Duration::from_secs(3),
            "30 次 catalog() 用了 {took:?}：读目录不该每次重新装通道"
        );
    }

    #[test]
    fn provider_can_be_the_default_channel() {
        let svc = service();
        create(&svc, "chatgpt", None, &[]);
        create(&svc, "provider", None, &[]);
        let s = set_default(&svc, "provider").unwrap();
        assert_eq!(s.default_channel, "provider");
    }

    #[test]
    fn client_routes_persist_and_remember_written_names() {
        let p = parts();
        let svc = build(&p);
        assert!(svc.routes().is_empty());
        svc.set_route(
            "codex",
            Some(ClientRoute {
                model: " chatgpt/gpt-5.4 ".into(),
                ..ClientRoute::default()
            }),
            Some("gpt-5.4"),
        )
        .unwrap();
        svc.set_route(
            "codex",
            Some(ClientRoute {
                model: "cursor/claude-opus-5".into(),
                ..ClientRoute::default()
            }),
            Some("claude-opus-5"),
        )
        .unwrap();
        let again = build(&p);
        let r = &again.routes()["codex"];
        assert_eq!(r.model, "cursor/claude-opus-5");
        assert_eq!(r.aliases, vec!["claude-opus-5", "gpt-5.4"]);
        assert_eq!(
            again.status().unwrap().routes["codex"].model,
            "cursor/claude-opus-5"
        );

        assert!(svc
            .set_route(
                "unknown_client",
                Some(ClientRoute {
                    model: "cursor/a".into(),
                    ..ClientRoute::default()
                }),
                None
            )
            .is_err());
        svc.set_route(
            "cursor",
            Some(ClientRoute {
                model: "claude/claude-3-7-sonnet".into(),
                ..ClientRoute::default()
            }),
            None,
        )
        .unwrap();
        assert_eq!(svc.routes()["cursor"].model, "claude/claude-3-7-sonnet");
        assert!(svc
            .set_route("codex", Some(ClientRoute::default()), None)
            .is_err());
        svc.set_route("codex", None, None).unwrap();
        svc.set_route("cursor", None, None).unwrap();
        assert!(build(&p).routes().is_empty());
    }

    #[test]
    fn stored_accounts_stay_out_of_the_lane_until_enrolled() {
        use aetherhub_accounts::model::NewAccount;
        let p = parts();
        let svc = build(&p);
        p.accounts
            .repo
            .upsert(NewAccount {
                email: "A@x.com".into(),
                refresh_token: Some("rt".into()),
                ..Default::default()
            })
            .unwrap();

        let st = svc.status().unwrap();
        assert!(st.lane.candidates.is_empty(), "授权过也不自动进队");
        assert_eq!(st.lane.available.len(), 1);
        assert_eq!(st.lane.available[0].label, "a@x.com");

        let st = svc.enroll(&["A@x.com".to_string()]).unwrap();
        assert_eq!(st.lane.candidates.len(), 1);
        assert!(st.lane.available.is_empty());
        // 名单跨服务实例保留。
        let again = build(&p);
        assert_eq!(again.status().unwrap().lane.candidates.len(), 1);

        let st = svc.unenroll("a@x.com").unwrap();
        assert!(st.lane.candidates.is_empty());
        assert_eq!(st.lane.available.len(), 1);
    }

    #[tokio::test]
    async fn bind_host_validates_and_guards_non_loopback_cursor_routes() {
        let svc = service();
        assert_eq!(svc.settings().bind_host, "127.0.0.1");

        assert!(
            svc.update_settings(SettingsPatch {
                bind_host: Some("not-an-ip.example.com".into()),
                ..Default::default()
            })
            .is_err(),
            "非 IP 监听地址必须拒绝"
        );

        let updated = svc
            .update_settings(SettingsPatch {
                bind_host: Some(" [::1] ".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(updated.bind_host, "::1");

        let reset = svc
            .update_settings(SettingsPatch {
                bind_host: Some("  ".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(reset.bind_host, "127.0.0.1");

        // 0.0.0.0 服务端监听模式：对外地址显示 0.0.0.0:port，本机 base_url 收敛为 127.0.0.1:port，
        // 且 Cursor 专属 Connect 路由必须校验网关 api_key。
        svc.update_settings(SettingsPatch {
            bind_host: Some("0.0.0.0".into()),
            ..Default::default()
        })
        .unwrap();
        settings::set(&svc.db, SETTING_PORT, &0u16).unwrap();

        let st = svc.start().await.unwrap();
        let info = st.running.expect("在跑");
        assert!(info.addr.starts_with("0.0.0.0:"), "addr={}", info.addr);
        assert!(
            info.base_url.starts_with("http://127.0.0.1:"),
            "base_url={}",
            info.base_url
        );

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let unauth_cursor = http
            .post(format!(
                "{}/cursor/mock/aiserver.v1.InferenceService/Stream",
                info.base_url
            ))
            .header("connect-protocol-version", "1")
            .body(Vec::new())
            .send()
            .await
            .unwrap();
        assert_eq!(
            unauth_cursor.status(),
            401,
            "非回环监听时 /cursor/* 未带网关口令必须 401"
        );

        let unauth_fallback = http
            .post(format!(
                "{}/aiserver.v1.InferenceService/Stream",
                info.base_url
            ))
            .header("connect-protocol-version", "1")
            .body(Vec::new())
            .send()
            .await
            .unwrap();
        assert_eq!(
            unauth_fallback.status(),
            401,
            "非回环监听时根路径 Connect 回退未带网关口令必须 401"
        );

        svc.stop().await.unwrap();
    }

    #[tokio::test]
    async fn rotate_api_key_immediately_invalidates_old_key_on_running_gateway_and_sub_keys_work() {
        let p = parts();
        let svc = build(&p);
        settings::set(&svc.db, SETTING_PORT, &0u16).unwrap();

        let st = svc.start().await.unwrap();
        let base = st.running.unwrap().base_url;
        let old_key = svc.api_key().unwrap();
        let old_master_jwt = svc.mint_cursor_jwt(None).unwrap();

        let created = svc
            .sub_key_create(SubKeyInput {
                label: "Live User".into(),
                multiplier_bps: Some(12_000),
                ..Default::default()
            })
            .unwrap();
        let sub_jwt = svc.mint_cursor_jwt(Some(&created.sub_key.id)).unwrap();
        assert_eq!(
            svc.sub_key_reveal(&created.sub_key.id).unwrap(),
            created.key
        );

        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(
            http.get(format!("{base}/v1/models"))
                .bearer_auth(&old_key)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            http.get(format!("{base}/v1/models"))
                .bearer_auth(&old_master_jwt)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );

        // 在线轮换主口令（不重启网关）：旧主口令与旧 master JWT 立即 401，新主口令与子密钥 JWT 均 200！
        let new_key = svc.rotate_api_key().unwrap();
        assert_ne!(old_key, new_key);
        assert_eq!(
            http.get(format!("{base}/v1/models"))
                .bearer_auth(&old_key)
                .send()
                .await
                .unwrap()
                .status(),
            401,
            "旧主口令必须立即作废，无需重启网关"
        );
        assert_eq!(
            http.get(format!("{base}/v1/models"))
                .bearer_auth(&old_master_jwt)
                .send()
                .await
                .unwrap()
                .status(),
            401,
            "旧 master Cursor JWT 随主口令轮换一并作废"
        );
        assert_eq!(
            http.get(format!("{base}/v1/models"))
                .bearer_auth(&new_key)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            http.get(format!("{base}/v1/models"))
                .bearer_auth(&created.key)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            http.get(format!("{base}/v1/models"))
                .bearer_auth(&sub_jwt)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );

        // public_url 在线修改不需要重启。
        let updated = svc
            .update_settings(SettingsPatch {
                public_url: Some(" https://GW.Example.com/ ".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            updated.public_url.as_deref(),
            Some("https://gw.example.com")
        );
        assert!(!svc.status().unwrap().restart_needed);

        svc.stop().await.unwrap();
    }

    #[test]
    fn unified_pool_overview_and_toggle_auto_materializes_channels_and_controls_format_pools() {
        let p = parts();
        let svc = GatewayService::new(
            p.db.clone(),
            p.secrets.clone(),
            p.cursor.clone(),
            p.accounts.clone(),
            p.chatgpt.clone(),
        );
        // 导入 WorkBuddy / Doubao / Copilot 账号后，pool_overview 立即可见且支持单号开关与一键清冷却。
        let wb_res = svc.batch_import_workbuddy_pool("wb-a----tok_wb_1::u1", None, None);
        assert_eq!(wb_res.imported, 1);
        let db_res = svc.batch_import_doubao_pool("db-a----sessionid=abc; uid=123", None);
        assert_eq!(db_res.imported, 1);
        let cp_res = svc.batch_import_copilot_pool("cp-a----ghu_testtoken123456", None);
        assert_eq!(cp_res.imported, 1);

        let overview = svc.pool_overview();
        let wb = overview.iter().find(|x| x.platform == "workbuddy").unwrap();
        assert_eq!(wb.enrolled_count, 1);
        assert!(wb.ready);
        let db_pool = overview.iter().find(|x| x.platform == "doubao").unwrap();
        assert_eq!(db_pool.enrolled_count, 1);
        assert!(db_pool.ready);
        let cp_pool = overview.iter().find(|x| x.platform == "copilot").unwrap();
        assert_eq!(cp_pool.enrolled_count, 1);
        assert!(cp_pool.ready);

        // 单号取消参战 -> enrolled_count 变 0，但 usable 保持 true（支持随时重新「全选可用」）。
        let cp_id = cp_pool.accounts[0].id.clone();
        svc.pool_toggle_account("copilot", &cp_id, false).unwrap();
        let overview2 = svc.pool_overview();
        let cp_after = overview2.iter().find(|x| x.platform == "copilot").unwrap();
        assert_eq!(cp_after.enrolled_count, 0);
        assert!(!cp_after.ready);
        assert!(cp_after.accounts[0].usable);
        assert!(!cp_after.accounts[0].cooled);
        assert_eq!(cp_after.accounts[0].cooling_secs, None);

        // 触发一次限流回报后，pool_overview 必须精确反映 cooled=true 及剩余冷却秒数。
        svc.pool_toggle_account("copilot", &cp_id, true).unwrap();
        let cred = crate::lane::Credential {
            label: "cp-a".into(),
            access_token: "ghu_testtoken123456".into(),
            identity: crate::identity::DeviceIdentity::derived("cp-a"),
        };
        let rl_err = crate::error::UpstreamError::new(
            crate::error::UpstreamKind::RateLimit,
            429,
            "rate limited",
        );
        svc.builtin_lanes.get(channel::COPILOT).unwrap().report(
            &cred,
            "copilot/gpt-5",
            crate::lane::Outcome::Err(&rl_err),
        );
        let overview3 = svc.pool_overview();
        let cp_cooled = overview3.iter().find(|x| x.platform == "copilot").unwrap();
        assert!(cp_cooled.accounts[0].cooled);
        assert!(cp_cooled.accounts[0].cooling_secs.unwrap_or(0) > 0);

        // 内置号池均支持一键重置冷却，重置后 cooled 归零
        svc.platform_reset_lane("workbuddy").unwrap();
        svc.platform_reset_lane("doubao").unwrap();
        svc.platform_reset_lane("copilot").unwrap();
        svc.platform_reset_lane("grokbot").unwrap();
        svc.channel_reset_lane("copilot").unwrap();
        let overview4 = svc.pool_overview();
        let cp_reset = overview4.iter().find(|x| x.platform == "copilot").unwrap();
        assert!(!cp_reset.accounts[0].cooled);
        assert_eq!(cp_reset.accounts[0].cooling_secs, None);
    }

    #[test]
    fn sync_account_proxies_does_not_bleed_same_email_between_chatgpt_and_cursor() {
        use base64::Engine as _;
        let p = parts();
        let svc = build(&p);
        let prev_global = crate::outbound::current_proxy();
        let prev_strict = crate::outbound::strict_proxy_isolation_enabled();
        crate::outbound::set_outbound_proxy(None);
        crate::outbound::set_strict_proxy_isolation(false);

        let node = aetherhub_store::proxy_nodes::upsert_node(
            &svc.db,
            aetherhub_store::proxy_nodes::ProxyNodeInput {
                id: Some("node-a".into()),
                name: "Node A".into(),
                url: "http://127.0.0.1:18890".into(),
                region: Some("US".into()),
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();

        let id_payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            r#"{"email":"alice@gmail.com","https://api.openai.com/auth":{"chatgpt_account_id":"acct_cg_alice"}}"#,
        );
        let fake_jwt = format!("eyJhbGciOiJub25lIn0.{id_payload}.sig");
        let cg_acc = svc
            .chatgpt
            .add_tokens(
                aetherhub_chatgpt::oauth::TokenSet {
                    access_token: aetherhub_core::Secret::new(fake_jwt.clone()),
                    refresh_token: Some(aetherhub_core::Secret::new("rt_alice_chatgpt_test")),
                    id_token: Some(aetherhub_core::Secret::new(fake_jwt)),
                    expires_at: time::OffsetDateTime::now_utc() + time::Duration::hours(1),
                },
                None,
            )
            .unwrap()
            .account;
        let _cur_acc = svc
            .accounts
            .repo
            .upsert(aetherhub_accounts::model::NewAccount {
                email: "alice@gmail.com".into(),
                refresh_token: Some("rt_alice_cursor_test".into()),
                ..Default::default()
            })
            .unwrap();

        // 只绑定 ChatGPT 的 alice@gmail.com 到 Node A，不绑定 Cursor 的 alice@gmail.com
        svc.apply_account_isolation(
            "chatgpt",
            cg_acc.id.as_ref(),
            "alice@gmail.com",
            Some(&node.id),
            true,
        )
        .unwrap();

        assert_eq!(
            crate::outbound::resolve_proxy_for_scope("chatgpt:alice@gmail.com").as_deref(),
            Some("http://127.0.0.1:18890")
        );
        assert_eq!(
            crate::outbound::resolve_proxy_for_scope("codex:alice@gmail.com").as_deref(),
            Some("http://127.0.0.1:18890")
        );
        assert!(
            !crate::outbound::has_bound_proxy_for_scope("cursor:alice@gmail.com"),
            "绑定 chatgpt:alice@gmail.com 绝不能让 cursor:alice@gmail.com 误判已绑定"
        );
        assert_eq!(
            crate::outbound::resolve_proxy_for_scope("cursor:alice@gmail.com"),
            None,
            "绑定 chatgpt:alice@gmail.com 绝不能把 Proxy A 泄漏给 cursor:alice@gmail.com"
        );
        assert!(crate::outbound::pinned_machine_id_for_scope("chatgpt:alice@gmail.com").is_some());
        assert!(
            crate::outbound::pinned_machine_id_for_scope("cursor:alice@gmail.com").is_none(),
            "chatgpt 命名空间机器码不得泄漏给同邮箱的 cursor 账号"
        );

        crate::outbound::set_strict_proxy_isolation(true);
        assert_eq!(
            crate::outbound::resolve_proxy_for_scope("cursor:alice@gmail.com").as_deref(),
            Some("http://127.0.0.1:1"),
            "强隔离下未绑定的 cursor:alice@gmail.com 必须 Fail-Closed"
        );

        crate::outbound::set_strict_proxy_isolation(prev_strict);
        crate::outbound::set_outbound_proxy(prev_global);
        crate::outbound::set_account_proxy_map(std::collections::BTreeMap::new());
        crate::outbound::set_account_machine_pins(HashMap::new());
    }

    #[test]
    fn concurrent_apply_account_isolation_preserves_all_pins_and_balances_auto_nodes() {
        let p = parts();
        let svc = Arc::new(build(&p));
        let _node1 = aetherhub_store::proxy_nodes::upsert_node(
            &svc.db,
            aetherhub_store::proxy_nodes::ProxyNodeInput {
                id: Some("auto-node-1".into()),
                name: "Auto 1".into(),
                url: "http://127.0.0.1:18891".into(),
                region: Some("US".into()),
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();
        let _node2 = aetherhub_store::proxy_nodes::upsert_node(
            &svc.db,
            aetherhub_store::proxy_nodes::ProxyNodeInput {
                id: Some("auto-node-2".into()),
                name: "Auto 2".into(),
                url: "http://127.0.0.1:18892".into(),
                region: Some("JP".into()),
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();

        let n = 12usize;
        let barrier = Arc::new(std::sync::Barrier::new(n));
        let mut handles = Vec::with_capacity(n);
        for i in 0..n {
            let svc_c = svc.clone();
            let bar = barrier.clone();
            handles.push(std::thread::spawn(move || {
                bar.wait();
                svc_c
                    .apply_account_isolation(
                        "cursor",
                        &format!("acc-id-{i}"),
                        &format!("user{i}@example.com"),
                        Some("__auto__"),
                        true,
                    )
                    .unwrap()
            }));
        }

        let mut returned_pins = Vec::with_capacity(n);
        for h in handles {
            let out = h.join().unwrap();
            let pin = out.pinned_machine_id.expect("pin must be returned");
            assert_eq!(pin.len(), 64);
            returned_pins.push(pin);
        }

        let policy = svc.routing_policy();
        let mut unique_pins = std::collections::HashSet::new();
        for (i, expected_pin) in returned_pins.iter().enumerate().take(n) {
            let id_key = format!("cursor:acc-id-{i}");
            let lbl_key = format!("cursor:user{i}@example.com");
            let p_id = policy
                .account_machine_pins
                .get(&id_key)
                .unwrap_or_else(|| panic!("missing namespaced id pin {id_key}"));
            let p_lbl = policy
                .account_machine_pins
                .get(&lbl_key)
                .unwrap_or_else(|| panic!("missing namespaced label pin {lbl_key}"));
            assert_eq!(p_id, p_lbl);
            assert_eq!(p_id, expected_pin);
            unique_pins.insert(p_id.clone());
        }
        assert_eq!(
            unique_pins.len(),
            n,
            "并发 apply_account_isolation 必须无损保留全部 {n} 个独立机器码"
        );

        let bindings = aetherhub_store::proxy_nodes::list_bindings(&svc.db);
        let c1 = bindings
            .iter()
            .filter(|b| b.node_id == "auto-node-1")
            .count();
        let c2 = bindings
            .iter()
            .filter(|b| b.node_id == "auto-node-2")
            .count();
        assert_eq!(
            c1,
            n / 2,
            "并发 __auto__ 分配必须严格均衡：c1={c1}, c2={c2}"
        );
        assert_eq!(
            c2,
            n / 2,
            "并发 __auto__ 分配必须严格均衡：c1={c1}, c2={c2}"
        );

        crate::outbound::set_account_proxy_map(std::collections::BTreeMap::new());
        crate::outbound::set_account_machine_pins(HashMap::new());
    }
}
