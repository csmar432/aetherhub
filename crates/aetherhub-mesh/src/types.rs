//! Nexus Mesh 核心数据类型与模型。

use crate::e2e::{self, E2eError, Identity};
use serde::{Deserialize, Serialize};
use std::fmt;

/// 落盘的私钥（十六进制）。`Debug` 永远不打印它，日志和断言失败信息里不会漏。
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretHex(String);

impl fmt::Debug for SecretHex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// 本机的长期身份（落盘形态）。私钥随本地库保存，和库里其它凭证同一保护级别。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshIdentity {
    /// 公钥，十六进制。
    pub public: String,
    pub secret: SecretHex,
}

impl MeshIdentity {
    pub fn generate() -> Result<Self, E2eError> {
        Ok(Self::from_identity(&Identity::generate()?))
    }

    pub fn from_identity(id: &Identity) -> Self {
        Self {
            public: id.public_hex(),
            secret: SecretHex(id.secret_hex()),
        }
    }

    /// 还原成可用的密钥对。公钥与私钥对不上、格式不对都会报错。
    pub fn to_identity(&self) -> Result<Identity, E2eError> {
        Identity::from_hex(&self.secret.0, &self.public)
    }
}

fn prefix_up_to(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// 节点唯一身份标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NodeId(pub String);

impl NodeId {
    pub fn generate() -> Self {
        Self(format!("node_{}", uuid::Uuid::new_v4().simple()))
    }

    /// 由公钥决定的 id（见 [`e2e::node_id_of`]）。
    pub fn of_identity(id: &Identity) -> Self {
        Self(id.node_id())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 提取由公钥哈希决定的稳定短标识（前 8 位十六进制，不随设备改名变化）。
    pub fn short_id(&self) -> &str {
        let raw = self.0.strip_prefix("node_").unwrap_or(&self.0);
        prefix_up_to(raw, 8)
    }

    /// 稳定的节点路由前缀（如 `node_8f3a12bc`）。
    pub fn route_prefix(&self) -> String {
        format!("node_{}", self.short_id())
    }
}

impl std::fmt::Display for NodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// 节点在 Mesh 网络中的工作角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MeshRole {
    /// 关闭共享网络
    #[default]
    Disabled,
    /// 供给方模式：通过本机的干净宽带网络与闲置订阅为他人提供中继出口
    Provider,
    /// 消费方模式：使用 Mesh 网络的订阅节点资源进行推理
    Consumer,
    /// 对等对联模式：既使用受信任设备算力，也可选择性对等共享通道
    Peer,
}

/// 配对码默认最大使用次数。
pub const DEFAULT_PAIRING_MAX_USES: u32 = 1;
/// 配对码允许的最大使用次数上限。
pub const MAX_PAIRING_USES: u32 = 100;
/// 配对码最小有效期（60 秒）。
pub const MIN_PAIRING_TTL_SECS: u64 = 60;
/// 配对码默认有效期（600 秒 = 10 分钟）。
pub const DEFAULT_PAIRING_TTL_SECS: u64 = 600;
/// 配对码最大有效期（604800 秒 = 7 天）。
pub const MAX_PAIRING_TTL_SECS: u64 = 604_800;

/// 将配对码可用次数钳制在安全区间 `1..=100`。
pub fn clamp_pairing_max_uses(max_uses: u32) -> u32 {
    max_uses.clamp(1, MAX_PAIRING_USES)
}

/// 将配对码有效期钳制在安全区间 `60..=604_800`（1 分钟至 7 天）。
pub fn clamp_pairing_ttl_secs(ttl_secs: u64) -> u64 {
    ttl_secs.clamp(MIN_PAIRING_TTL_SECS, MAX_PAIRING_TTL_SECS)
}

fn default_pairing_max_uses() -> u32 {
    DEFAULT_PAIRING_MAX_USES
}

fn default_pairing_ttl_secs() -> u64 {
    DEFAULT_PAIRING_TTL_SECS
}

/// 配对码生成与登记可选参数（支持单次短效码与多人团队自定义 TTL 配对码）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingRegisterRequest {
    #[serde(default)]
    pub max_uses: Option<u32>,
    #[serde(default)]
    pub ttl_secs: Option<u64>,
}

/// 临时配对码信息 (`NX-XXXX-XXXX-XXXX-XXXX`，默认 10 分钟有效、单次作废；支持团队多次使用与自定义 TTL)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingCodeInfo {
    pub code: String,
    pub created_at: i64,
    pub expires_at: i64,
    #[serde(default = "default_pairing_max_uses")]
    pub max_uses: u32,
    #[serde(default = "default_pairing_max_uses")]
    pub uses_remaining: u32,
    #[serde(default = "default_pairing_ttl_secs")]
    pub ttl_secs: u64,
}

/// 已配对的受信任对等设备 (Trusted Peer)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshPeer {
    pub node_id: String,
    pub device_name: String,
    pub status: String, // "connected" | "connecting" | "offline"
    pub latency_ms: u32,
    pub is_self: bool,
    pub shared_channels: Vec<String>, // 本机授权给该设备的通道列表 (如 ["claude", "ollama"])
    pub remote_models: Vec<String>,   // 该设备向我公开的可用模型清单 (如 ["claude-sonnet-5"])
    /// 配对时钉住的对端公钥（十六进制）。请求只会加密给这把钥匙，Broker 换不掉它。
    /// 旧版配对留下的条目没有它，需要重新配对；本机自配（`is_self`）不需要。
    #[serde(default)]
    pub pubkey: String,
    /// 公钥指纹，给人核对用。
    #[serde(default)]
    pub fingerprint: String,
    pub paired_at: i64,
    pub last_seen_at: i64,
}

/// 远端对等设备类型别名（与 [`MeshPeer`] 等价）。
pub type RemotePeer = MeshPeer;

impl MeshPeer {
    /// 稳定的短节点标识（8 位十六进制，源自对端公钥哈希）。
    pub fn short_id(&self) -> &str {
        let raw = self.node_id.strip_prefix("node_").unwrap_or(&self.node_id);
        prefix_up_to(raw, 8)
    }

    /// 稳定的节点路由前缀（如 `node_8f3a12bc`，即使对端修改设备名称也保持不变）。
    pub fn route_prefix(&self) -> String {
        format!("node_{}", self.short_id())
    }

    /// 判断路由前缀（支持完整 `node_id`、短前缀 `node_8f3a12bc`、`mesh:<prefix>` 或设备名）是否匹配该节点。
    pub fn matches_prefix(&self, selector: &str) -> bool {
        let sel = selector.trim();
        if sel.is_empty() {
            return false;
        }
        let sel = if sel
            .as_bytes()
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"mesh:"))
        {
            &sel[5..]
        } else {
            sel
        };
        if sel.is_empty() {
            return false;
        }
        if self.node_id.eq_ignore_ascii_case(sel) {
            return true;
        }
        let peer_hex = self.node_id.strip_prefix("node_").unwrap_or(&self.node_id);
        if sel
            .as_bytes()
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"node_"))
        {
            let hex_prefix = &sel[5..];
            if hex_prefix.len() >= 6
                && hex_prefix.bytes().all(|b| b.is_ascii_hexdigit())
                && peer_hex.len() >= hex_prefix.len()
                && peer_hex[..hex_prefix.len()].eq_ignore_ascii_case(hex_prefix)
            {
                return true;
            }
        } else if sel.len() >= 6
            && sel.bytes().all(|b| b.is_ascii_hexdigit())
            && peer_hex.len() >= sel.len()
            && peer_hex[..sel.len()].eq_ignore_ascii_case(sel)
        {
            return true;
        }
        !self.device_name.is_empty() && self.device_name.eq_ignore_ascii_case(sel)
    }
}

/// 出借方授权过的使用方设备。只认公钥：名字是对方自己报的，仅供显示。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorizedPeer {
    /// 使用方公钥（十六进制）。
    pub pubkey: String,
    pub device_name: String,
    /// 它被授权调用的通道（配对当时出借方开着的通道）。
    pub channels: Vec<String>,
    pub paired_at: i64,
    #[serde(default)]
    pub last_seen_at: i64,
}

/// 展示给界面的已授权设备。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorizedPeerInfo {
    pub pubkey: String,
    pub fingerprint: String,
    pub device_name: String,
    pub channels: Vec<String>,
    pub paired_at: i64,
    pub last_seen_at: i64,
}

impl AuthorizedPeer {
    pub fn info(&self) -> AuthorizedPeerInfo {
        AuthorizedPeerInfo {
            fingerprint: e2e::from_hex(&self.pubkey)
                .map(|b| e2e::fingerprint_of(&b))
                .unwrap_or_default(),
            pubkey: self.pubkey.clone(),
            device_name: self.device_name.clone(),
            channels: self.channels.clone(),
            paired_at: self.paired_at,
            last_seen_at: self.last_seen_at,
        }
    }
}

/// 本机托管的通道共享规则 (Host Channel)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostChannel {
    pub channel_id: String,
    pub label: String,
    pub tier: String, // "tier1_local" | "tier2_byok" | "tier3_residential"
    pub enabled: bool,
    /// 这条通道同时最多服务几路外部请求。超出的直接被拒，保护出借方的号不被一次打满。
    pub max_concurrency: usize,
    pub allowed_models: Vec<String>,
}

/// Mesh 网络配置项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshConfig {
    /// 启用角色
    pub role: MeshRole,
    /// 本节点 NodeId
    pub node_id: NodeId,
    /// 本机显示名称 (例如 "MacBook Pro", "家中台式机")
    #[serde(default = "default_device_name")]
    pub device_name: String,
    /// 协调中继服务器地址
    pub broker_url: String,
    /// 鉴权凭证 / 访问密钥 (可选)
    pub auth_token: Option<String>,
    /// 允许共享的账号平台 (例如 ["claude", "chatgpt"])
    pub share_platforms: Vec<String>,
    /// 没有单独规则的通道用的默认并发上限
    pub max_concurrency: usize,
    /// 严格域名白名单 (只有在此名单内的目标主机才允许由本地网卡发起出站连接)
    pub allowed_domains: Vec<String>,
    /// 用户明确勾选共享的具体账号 ID 列表
    #[serde(default)]
    pub shared_account_ids: Vec<String>,
    /// 私人圈子配对邀请码
    #[serde(default)]
    pub invite_code: Option<String>,
    /// 受信任的配对设备表
    #[serde(default)]
    pub peers: Vec<MeshPeer>,
    /// 本地通道开放规则
    #[serde(default = "default_host_channels")]
    pub host_channels: Vec<HostChannel>,
    /// 本机长期身份。首次启动时生成并落盘；`node_id` 由它决定。
    #[serde(default)]
    pub identity: Option<MeshIdentity>,
    /// 出借方授权过的使用方设备。
    #[serde(default)]
    pub authorized_peers: Vec<AuthorizedPeer>,
    /// 独立隧道端口；空（默认）= 经协调服务器的 HTTPS 入口升级建立隧道，只需要 443。
    /// 只有自建 Broker 单独开了隧道端口（`AETHERHUB_PORT_TUNNEL`）才需要填。
    #[serde(default)]
    pub tunnel_port: Option<u16>,
}

fn default_device_name() -> String {
    format!(
        "AetherHub-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    )
}

pub fn default_host_channels() -> Vec<HostChannel> {
    Vec::new()
}

impl Default for MeshConfig {
    fn default() -> Self {
        // 系统随机数不可用时本机根本没法安全联网，直接中止比带着一个假身份往下走好。
        let identity = Identity::generate().expect("系统随机数不可用，无法生成设备密钥");
        Self {
            role: MeshRole::Disabled,
            node_id: NodeId::of_identity(&identity),
            identity: Some(MeshIdentity::from_identity(&identity)),
            authorized_peers: Vec::new(),
            tunnel_port: None,
            device_name: default_device_name(),
            broker_url: "https://nexus.roviix.com".to_string(),
            auth_token: None,
            share_platforms: vec![
                "claude".to_string(),
                "chatgpt".to_string(),
                "cursor".to_string(),
            ],
            max_concurrency: 4,
            allowed_domains: vec![
                "api.claude.ai".to_string(),
                "claude.ai".to_string(),
                "api.anthropic.com".to_string(),
                "api.openai.com".to_string(),
                "chatgpt.com".to_string(),
                "api.x.ai".to_string(),
                "grok.com".to_string(),
                "api.kiro.ai".to_string(),
                "open.bigmodel.cn".to_string(),
                "*.cursor.sh".to_string(),
                "api2.cursor.sh".to_string(),
                "agent.global.api5.cursor.sh".to_string(),
                "cursor.sh".to_string(),
            ],
            shared_account_ids: Vec::new(),
            invite_code: None,
            peers: Vec::new(),
            host_channels: default_host_channels(),
        }
    }
}

/// 出借侧的运行时统计。只放真正量得到的数。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EgressMetrics {
    /// 累计放行的外部请求数
    pub total_requests_served: u64,
    /// 当前正在服务的外部请求数
    pub active_connections: usize,
    /// 因并发已满或白名单被拒的外部请求数
    pub rejected_connections: u64,
}

/// 供给方或消费方当前的运行状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshStatus {
    pub role: MeshRole,
    pub node_id: String,
    pub device_name: String,
    /// 出借隧道此刻是否真的连上了协调服务器并完成握手。
    pub connected: bool,
    pub broker_url: String,
    pub pairing_code: Option<String>,
    pub pairing_code_expires_in: Option<u64>,
    pub peers: Vec<MeshPeer>,
    pub host_channels: Vec<HostChannel>,
    pub metrics: EgressMetrics,
    /// 本机公钥指纹。配对时两边念一遍核对，确认没被中间人换钥匙。
    pub fingerprint: String,
    /// 出借方已授权的使用方设备。
    pub authorized_peers: Vec<AuthorizedPeerInfo>,
    /// 出借隧道是不是走 TLS。`false` 只会出现在本机回环调试时。
    pub tunnel_encrypted: bool,
    /// 隧道最近一次连不上 / 被拒绝的原因（连上之后清空）。
    pub tunnel_error: Option<String>,
}
