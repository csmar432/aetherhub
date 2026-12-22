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
use nexus_accounts::AccountsService;
use nexus_antigravity::AntigravityService;
use nexus_chatgpt::ChatGptService;
use nexus_claude::ClaudeService;
use nexus_core::{AppError, ErrorCode, Result, Secret};
use nexus_gemini_web::GeminiWebService;
use nexus_grok::GrokService;
use nexus_kiro::KiroService;
use nexus_qoder::QoderService;
use nexus_store::keys::SecretRef;
use nexus_store::{settings, Db, SecretStore};
use nexus_zcode::ZcodeService;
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
    pub grok: Arc<GrokService>,
    pub kiro: Arc<KiroService>,
    pub zcode: Arc<ZcodeService>,
    pub qoder: Arc<QoderService>,
    pub claude: Arc<ClaudeService>,
    pub antigravity: Arc<AntigravityService>,
    pub gemini_web: Arc<GeminiWebService>,
    pub mesh: Arc<nexus_mesh::MeshService>,
}

pub struct GatewayService {
    pub(crate) db: Arc<Db>,
    pub(crate) secrets: Arc<dyn SecretStore>,
    /// 订阅号服务。它们的号只有网关这一个用途，进不进队看账号自己的开关，不走 `roster`。
    pub(crate) chatgpt: Arc<ChatGptService>,
    pub(crate) grok: Arc<GrokService>,
    pub(crate) kiro: Arc<KiroService>,
    pub(crate) zcode: Arc<ZcodeService>,
    pub(crate) qoder: Arc<QoderService>,
    pub(crate) claude: Arc<ClaudeService>,
    pub(crate) antigravity: Arc<AntigravityService>,
    pub(crate) gemini_web: Arc<GeminiWebService>,
    mesh: Arc<nexus_mesh::MeshService>,
    mesh_lane: Arc<dyn crate::lane::Lane>,
    /// 哪些号进接力队。跨启停都是同一份，落库。
    roster: Arc<Roster>,
    /// Cursor 正登着的号。设置页改目录时换读者，接力队还是这一份。
    cursor_login: Arc<CursorLoginSource>,
    /// 托管的 Cursor 号。号队已经通过 `StoredAccountsSource` 用着它；这里再留一份，
    /// 是因为出图门禁要问「有没有号带 Grok Bot 权限」。
    pub(crate) accounts: Arc<AccountsService>,
    /// Cursor 通道的接力队。接力状态（当前号、冷却）跨启停保留。
    lane: Arc<RelayLane>,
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
}

impl GatewayService {
    /// 把出站代理同步给网关自己与全部 8 个上游账号/平台服务。
    fn propagate_proxy(&self, proxy: Option<String>) {
        let _ = crate::outbound::set_outbound_proxy(proxy.clone());
        self.chatgpt.set_proxy(proxy.clone());
        self.grok.set_proxy(proxy.clone());
        self.kiro.set_proxy(proxy.clone());
        self.antigravity.set_proxy(proxy.clone());
        self.qoder.set_proxy(proxy.clone());
        self.accounts.set_proxy(proxy.clone());
        self.claude.set_proxy(proxy.clone());
        nexus_gemini_web::set_outbound_proxy(proxy);
        self.sync_account_proxies();
    }

    /// 将持久化在 `nexus_store::proxy_nodes` 里的「账号 → 代理节点」映射同步到出站客户端池。
    /// 除了按 `account.id` 索引外，同时把各平台账号的 `label` / `email` / `account_ref` 别名写入查找表，
    /// 以精确命中 `codex` / `antigravity` / `grok` 等通道传入 `http_client_for_account` 的 `scope_key`。
    pub fn sync_account_proxies(&self) {
        let mut map = nexus_store::proxy_nodes::resolved_proxy_map(&self.db);
        let mut add_alias = |platform: &str, id: &str, alias: &str| {
            let key = format!("{platform}:{id}");
            let Some(url) = map.get(&key).cloned() else {
                return;
            };
            let a = alias.trim().to_ascii_lowercase();
            if a.is_empty() {
                return;
            }
            map.insert(format!("{platform}:{a}"), url.clone());
            if platform == "chatgpt" {
                map.insert(format!("codex:{a}"), url.clone());
            }
            map.entry(a).or_insert(url);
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
        if let Ok(list) = self.grok.list() {
            for a in list {
                let id = a.id.to_string();
                add_alias("grok", &id, &a.label());
                add_alias("grok", &id, &a.account_ref);
                if let Some(ref em) = a.email {
                    add_alias("grok", &id, em);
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
        crate::outbound::set_account_proxy_map(map);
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
        cursor: Arc<nexus_cursor::Cursor>,
        accounts: Arc<AccountsService>,
        chatgpt: Arc<ChatGptService>,
    ) -> Self {
        let grok = Arc::new(GrokService::new(db.clone(), secrets.clone()));
        let kiro = Arc::new(KiroService::new(db.clone(), secrets.clone()));
        let zcode = Arc::new(ZcodeService::new(db.clone(), secrets.clone()));
        let qoder = Arc::new(QoderService::new(db.clone(), secrets.clone()));
        let claude = Arc::new(ClaudeService::new(db.clone(), secrets.clone()));
        let antigravity = Arc::new(AntigravityService::new(db.clone(), secrets.clone()));
        let gemini_web = Arc::new(GeminiWebService::new(db.clone(), secrets.clone()));
        let mesh_cfg =
            nexus_store::settings::get_or(&db, "mesh.config", nexus_mesh::MeshConfig::default());
        let db_mesh = db.clone();
        let on_mesh_save: nexus_mesh::MeshSaveHook = Arc::new(move |cfg| {
            if let Err(e) = nexus_store::settings::set(&db_mesh, "mesh.config", cfg) {
                tracing::warn!(error = ?e, "Failed to persist mesh config to sqlite");
            }
        });
        let mesh = Arc::new(nexus_mesh::MeshService::with_persistence(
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
                grok,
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
        cursor: Arc<nexus_cursor::Cursor>,
        accounts: Arc<AccountsService>,
        subs: SubscriptionServices,
    ) -> Self {
        let SubscriptionServices {
            chatgpt,
            grok,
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
        let routing_policy = Arc::new(RwLock::new(read_routing_policy(&db)));
        // 通道表在第一次要时才装（见 `channels` 字段）；Mesh 钩子和服务层拿的是同一个槽。
        let channels: Arc<OnceLock<Channels>> = Arc::new(OnceLock::new());

        // 注册 Mesh 真实调用执行钩子（外部对等节点经隧道调本机通道时触发真实推理）。
        // 出借的是用户建的通道：按通道 id 在当前通道表里找号队和后端，平台不用一个个列。
        let mesh_for_hook = mesh.clone();
        let channels_hook = channels.clone();
        let ledger_hook = ledger.clone();
        let mesh_invoke_hook: nexus_mesh::tunnel::client::MeshInvokeHook = Arc::new(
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
                                        let _ =
                                            tx.try_send(nexus_mesh::protocol::TunnelFrame::Delta {
                                                stream_id,
                                                text: t,
                                                is_thinking: false,
                                            });
                                    }
                                    crate::normalized::Delta::Thinking(t) => {
                                        let _ =
                                            tx.try_send(nexus_mesh::protocol::TunnelFrame::Delta {
                                                stream_id,
                                                text: t,
                                                is_thinking: true,
                                            });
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
                                                .map(|tc| nexus_mesh::protocol::ToolCallWire {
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
                                        .send(nexus_mesh::protocol::TunnelFrame::Finish {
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
                            .send(nexus_mesh::protocol::TunnelFrame::Error {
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
        let mesh_bidi_hook: nexus_mesh::tunnel::MeshBidiHook =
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
        let mesh_catalog_hook: nexus_mesh::MeshCatalogHook = Arc::new(move |channel_id| {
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
            grok,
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
            channel::GROK => self.grok.clone(),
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

    /// 平台出厂的那条通道（id、前缀都是平台的），号队用给的这一条。
    fn platform_channel(&self, platform_id: &str, lane: &ChannelLane) -> Option<Channel> {
        let dyn_lane = lane.as_lane();
        let ch = match (platform_id, lane) {
            (channel::CHATGPT, _) => subscriptions::chatgpt_channel(dyn_lane, self.chatgpt.clone()),
            (channel::GROK, _) => subscriptions::grok_channel(dyn_lane, self.grok.clone()),
            (channel::KIRO, _) => subscriptions::kiro_channel(dyn_lane, self.kiro.clone()),
            (channel::ZCODE, _) => subscriptions::zcode_channel(dyn_lane, self.zcode.clone()),
            (channel::QODER, _) => subscriptions::qoder_channel(dyn_lane, self.qoder.clone()),
            (channel::CLAUDE, _) => subscriptions::claude_channel(dyn_lane, self.claude.clone()),
            (channel::ANTIGRAVITY, _) => {
                subscriptions::antigravity_channel(dyn_lane, self.antigravity.clone())
            }
            (channel::GEMINI_WEB, _) => {
                subscriptions::gemini_web_channel(dyn_lane, self.gemini_web.clone())
            }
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
        let own: Vec<String> = stored.iter().map(|c| format!("{}/", c.id)).collect();
        let mut seen: Vec<&str> = Vec::new();
        for ch in &stored {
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
        // 内置开箱即用通道：本机 Grok Bot 原生反代 + WorkBuddy 独立号池 + 豆包独立号池。
        // 只要对应号池有可用账号就自动就绪，自动汇入统一单 Key 多厂商优先级网关，无需手动建通道。
        if reg.get(channel::GROKBOT).is_none() {
            reg = reg.with(Channel {
                id: channel::GROKBOT,
                platform: channel::GROKBOT,
                label: "Grok Bot 反代",
                vendor: "grokbot",
                prefixes: crate::grokbot::ROUTE_PREFIXES,
                lane: self.lane.clone(),
                upstream: Arc::new(crate::grokbot::GrokBotUpstream::default()),
                gate: Arc::new(crate::grokbot::GrokBotGate::new(self.accounts.clone())),
                passthrough: false,
            });
        }
        if reg.get(channel::WORKBUDDY).is_none() {
            reg = reg.with(provider::workbuddy_pool_channel(
                self.db.clone(),
                self.secrets.clone(),
            ));
        }
        if reg.get(channel::DOUBAO).is_none() {
            reg = reg.with(provider::doubao_pool_channel(
                self.db.clone(),
                self.secrets.clone(),
            ));
        }
        for p in PLATFORMS {
            if seen.contains(&p.id) {
                continue;
            }
            let reason = if p.id == channel::PROVIDER {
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

    /// 通道视角的快照：谁在队里、能不能接、报哪些模型。只列用户建的通道（Cursor 在 `lane` 里，
    /// Mesh 远端节点由 Mesh 自己报）。
    fn channel_snapshots(&self) -> Vec<ChannelSnapshot> {
        let reg = self.view();
        self.store
            .list()
            .into_iter()
            .filter_map(|stored| {
                let ch = reg.get(&stored.id)?;
                let lane = self.lane_for(&stored)?;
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
            .collect()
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
            return Ok(nexus_store::key_providers::list(&self.db)?
                .into_iter()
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
            && (current == channel::CURSOR || self.store.get(&current).is_none());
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
        for ch in self
            .store
            .list()
            .into_iter()
            .filter(|c| c.platform == platform_id)
        {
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
        let key = label.trim().to_lowercase();
        for ch in self
            .store
            .list()
            .into_iter()
            .filter(|c| c.platform == platform_id)
        {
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
        self.status()
    }

    /// 账号页「重置接力状态」：这个平台的每条通道都清掉耗尽 / 冷却。
    pub fn platform_reset_lane(&self, platform_id: &str) -> Result<GatewayStatus> {
        for ch in self
            .store
            .list()
            .into_iter()
            .filter(|c| c.platform == platform_id)
        {
            if let Some(lane) = self.lane_for(&ch) {
                lane.reset();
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
                channel::GROK => "xAI",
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
                    let (series_id, variant) = if let Some(base) = id.strip_suffix("-thinking") {
                        (base.to_string(), "thinking".to_string())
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
                    channel::GROK => Some("免费档没有额度，付费档按订阅计。"),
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

    /// 用户建的一条通道：手动指定当前号（按账号标签）。供应商通道：把这一家排到它所有模型的最前面。
    pub fn channel_set_current(&self, channel: &str, label: &str) -> Result<GatewayStatus> {
        self.channel_lane(channel)?.set_current(label);
        self.status()
    }

    /// 用户建的一条通道：清掉耗尽 / 冷却记录。
    pub fn channel_reset_lane(&self, channel: &str) -> Result<GatewayStatus> {
        self.channel_lane(channel)?.reset();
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
        self.routing_policy
            .read()
            .expect("routing policy")
            .clone()
    }

    /// 保存并热更新多厂商模型路由与优先级策略（无需重启网关，下一发请求立刻生效）。
    pub fn set_routing_policy(&self, policy: RoutingPolicy) -> Result<RoutingPolicy> {
        let cleaned = policy.cleaned();
        settings::set(&self.db, SETTING_ROUTING_POLICY, &cleaned)?;
        *self.routing_policy.write().expect("routing policy") = cleaned.clone();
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
        provider::batch_import_workbuddy(&self.db, self.secrets.as_ref(), lines, base_url, models)
    }

    /// 批量导入豆包号池账号，导入后立即可被 `doubao/` 及统一多厂商网关调度。
    pub fn batch_import_doubao_pool(
        &self,
        lines: &str,
        models: Option<Vec<String>>,
    ) -> provider::PoolBatchImportResult {
        provider::batch_import_doubao(&self.db, self.secrets.as_ref(), lines, models)
    }

    /// 批量导入高性价比划算渠道预设（DeepSeek / 硅基流动 / OpenRouter / 智谱 / 百炼 / 火山方舟 / Kimi）。
    pub fn batch_import_preset_provider(
        &self,
        preset_id: &str,
        lines: &str,
        models: Option<Vec<String>>,
    ) -> provider::PoolBatchImportResult {
        provider::batch_import_preset_provider(
            &self.db,
            self.secrets.as_ref(),
            preset_id,
            lines,
            models,
        )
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
        self.status()
    }

    /// 设置页改了 Cursor 目录之后立刻换读者。网关不用重启：下一请求读新库。
    pub fn retarget_cursor(&self, cursor: nexus_cursor::Cursor) {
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

        // 开网关时顺手拉一次各通道的模型目录与额度（有号才会真去拉）。失败无所谓——
        // 静态清单照旧能用，目录是为了新模型不用改代码就对客可见。
        if subscriptions::channel_ready(self.chatgpt.as_ref()) {
            let chatgpt = self.chatgpt.clone();
            tokio::spawn(async move {
                match chatgpt.refresh_models_any().await {
                    Ok(list) => tracing::info!(count = list.len(), "Codex 模型目录已更新"),
                    Err(err) => tracing::info!(%err, "拉 Codex 模型目录失败，沿用现有清单"),
                }
            });
        }
        if subscriptions::channel_ready(self.grok.as_ref()) {
            let grok = self.grok.clone();
            tokio::spawn(async move {
                match grok.refresh_models_any().await {
                    Ok(list) => tracing::info!(count = list.len(), "Grok 模型目录已更新"),
                    Err(err) => tracing::info!(%err, "拉 Grok 模型目录失败，沿用现有清单"),
                }
                if let Ok(list) = grok.list() {
                    for a in list.into_iter().filter(|a| a.usable()) {
                        grok.ensure_quota_fresh(&a.id).await;
                    }
                }
            });
        }
        *self.running.lock().expect("running") = Some(Running {
            addr: bound,
            started_at: SystemTime::now(),
            settings,
            stop: Some(stop_tx),
            task,
        });
        self.status()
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
        self.status()
    }

    pub async fn test_proxy(&self, proxy_url: &str) -> Result<crate::outbound::ProxyTestOutcome> {
        crate::outbound::test_outbound_proxy(proxy_url)
            .await
            .map_err(AppError::invalid)
    }

    pub fn list_proxy_nodes(&self) -> Vec<nexus_store::proxy_nodes::ProxyNode> {
        nexus_store::proxy_nodes::list_nodes(&self.db)
    }

    pub fn upsert_proxy_node(
        &self,
        mut input: nexus_store::proxy_nodes::ProxyNodeInput,
    ) -> Result<nexus_store::proxy_nodes::ProxyNode> {
        let normalized = crate::outbound::normalize_proxy_url(Some(&input.url))
            .map_err(AppError::invalid)?
            .ok_or_else(|| AppError::invalid("代理地址不能为空。"))?;
        input.url = normalized;
        let saved = nexus_store::proxy_nodes::upsert_node(&self.db, input)?;
        self.sync_account_proxies();
        Ok(saved)
    }

    pub fn delete_proxy_node(&self, node_id: &str) -> Result<bool> {
        let removed = nexus_store::proxy_nodes::delete_node(&self.db, node_id)?;
        if removed {
            self.sync_account_proxies();
        }
        Ok(removed)
    }

    pub fn list_account_proxy_bindings(
        &self,
    ) -> Vec<nexus_store::proxy_nodes::AccountProxyBinding> {
        nexus_store::proxy_nodes::list_bindings(&self.db)
    }

    pub fn bind_account_proxy(
        &self,
        platform: &str,
        account_id: &str,
        node_id: Option<&str>,
    ) -> Result<Vec<nexus_store::proxy_nodes::AccountProxyBinding>> {
        let bindings =
            nexus_store::proxy_nodes::bind_account(&self.db, platform, account_id, node_id)?;
        self.sync_account_proxies();
        Ok(bindings)
    }

    /// 按平台收集现有账号 ID 并均衡分配到启用中的代理节点。
    pub fn auto_assign_account_proxies(
        &self,
        platform: &str,
        mode: nexus_store::proxy_nodes::AutoAssignMode,
    ) -> Result<nexus_store::proxy_nodes::AutoAssignOutcome> {
        let plat = platform.trim().to_ascii_lowercase();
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
            "grok" => self
                .grok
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
                .map(|a| a.id.to_string())
                .collect(),
            other => {
                return Err(AppError::invalid(format!(
                    "不支持按平台自动分配代理节点：{other}"
                )))
            }
        };
        let canonical = if plat == "codex" { "chatgpt" } else { &plat };
        let outcome =
            nexus_store::proxy_nodes::auto_assign_accounts(&self.db, canonical, &ids, mode)?;
        self.sync_account_proxies();
        Ok(outcome)
    }

    pub fn status(&self) -> Result<GatewayStatus> {
        let settings = self.settings();
        let running = self.running.lock().expect("running");
        let (info, restart_needed) = match running.as_ref() {
            Some(r) => (
                Some(RunningInfo {
                    addr: r.addr.to_string(),
                    base_url: client_base_url(r.addr),
                    started_at: nexus_core::clock::iso_from_millis(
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
    use nexus_cursor::Cursor;
    use nexus_store::MemorySecrets;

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
        use nexus_store::key_providers::{self, ApiFormat, AuthField, KeyProviderInput};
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
        use nexus_accounts::model::NewAccount;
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
}
