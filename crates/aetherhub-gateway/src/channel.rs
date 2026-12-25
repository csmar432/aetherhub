//! 通道（Channel）：网关里「一种号源」的实体。
//!
//! ```text
//! Channel = id + 平台 + 前缀集合 + 一队号 (Lane) + 一个后端 (Upstream) + 门禁 (ChannelGate)
//! ChannelRegistry = 若干通道 + 墓碑 + 用户指定的默认通道
//! ```
//!
//! 除了 Cursor（结构上的底）和 Mesh，通道都是**用户建的**：选一个平台、起一个前缀、挑几个号
//! （`channel_store`）。同一个平台可以建好几条，`id` 就是前缀里那一段（`claude-work/…`）。
//! 平台自己的前缀和别名（`claude/` `codex/` `xai/` …）落到这个平台排在最前的那条通道。
//!
//! 选路只有两条，对聊天 / 生图 / 生视频一致，不按模型名猜该走谁：
//! 1. 显式前缀 → 强制该通道，不看它有没有号；
//! 2. 裸名或空模型 → 用户设的默认通道。空模型再填该通道此刻目录里的第一个。
//!
//! 前缀对上的通道不存在（这个平台还没建通道、通道被删了、默认通道被删了）时落到**墓碑**：
//! 明确拒绝并说清楚怎么办，绝不悄悄改投另一条要花钱的通道。
//!
//! 对外目录的主键是 `{通道}/{模型}`（`claude-work/claude-sonnet-5`）。裸名还能打进来，是因为
//! 用户把某条通道设成默认之后，客户端可以继续写短名字。

use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{BoxFuture, Credential, Lane, Outcome};
use crate::normalized::{ChatRequest, Completion};
use crate::priority::RoutingPolicy;
use crate::upstream::{DeltaSink, Upstream};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// 通道 id。内置的几个是常量；用户建的通道 id 来自通道表，经 [`intern`] 变成 `'static`。
pub type ChannelId = &'static str;

pub const CURSOR: ChannelId = "cursor";
/// Cursor 的标准对话中转为什么是墓碑通道。保留通道 id 与旧路由，不再拿账号逐个撞一个
/// 已由上游整体关闭的低层入口；账号管理、切号和 CRSR 是独立链路。
pub const CURSOR_STREAM_UNAVAILABLE_REASON: &str =
    "Cursor 标准对话中转当前不可用：普通 Cursor 会话与 User API Key 票据无法调用低层 InferenceService/Stream；Grok Bot 只在官方有状态 harness 内验证可用，不能无损承载外部标准请求。账号管理、切号和 CRSR 不受影响，请把客户端路由改到其他通道。";
pub const CHATGPT: ChannelId = "chatgpt";
/// 本机 Grok Bot 原生反代通道（`grokbot/`，复用 Cursor 账号池，Opus 5.5 保真引擎）。
pub const GROKBOT: ChannelId = "grokbot";
/// 腾讯 WorkBuddy / CodeBuddy 独立号池通道（`workbuddy/`）。
pub const WORKBUDDY: ChannelId = "workbuddy";
/// 字节跳动豆包网页端独立号池通道（`doubao/`）。
pub const DOUBAO: ChannelId = "doubao";
/// GitHub Copilot 独立号池通道（`copilot/`）。
pub const COPILOT: ChannelId = "copilot";
/// 科大讯飞 Loomy 独立号池通道（`loomy/`）。
pub const LOOMY: ChannelId = "loomy";
/// 微服 QuWork 独立号池通道（`quwork/`）。
pub const QUWORK: ChannelId = "quwork";
/// 商汤小浣熊（Raccoon）独立号池通道（`raccoon/`）。
pub const RACCOON: ChannelId = "raccoon";
/// Kimi Code CLI 独立号池通道（`kimicode/`）。
pub const KIMICODE: ChannelId = "kimicode";
/// 华为云 CodeArts（码道）独立号池通道（`codearts/`）。
pub const CODEARTS: ChannelId = "codearts";
/// 字节跳动 Trae IDE（国际 + 国内 + SOLO）独立号池通道（`trae/`）。
pub const TRAE: ChannelId = "trae";
/// 美团 CatPaw（猫爪）独立号池通道（`catpaw/`）。
pub const CATPAW: ChannelId = "catpaw";
/// Amazon Quick（AWS Quick / QuickWork）独立号池通道（`amazon-quick/`）。
pub const AMAZON_QUICK: ChannelId = "amazon-quick";
/// 阿里通义 Qwen Code CLI 独立号池通道（`qwen-code/`）。
pub const QWEN_CODE: ChannelId = "qwen-code";
/// 心流 iFlow CLI 独立号池通道（`iflow/`）。
pub const IFLOW: ChannelId = "iflow";
/// 阿里云百炼 Coding Plan 独立号池通道（`bailian-coding/`）。
pub const BAILIAN_CODING: ChannelId = "bailian-coding";
/// OpenCode Zen 独立号池通道（`opencode-zen/`）。
pub const OPENCODE_ZEN: ChannelId = "opencode-zen";
pub const KIRO: ChannelId = "kiro";
pub const ZCODE: ChannelId = "zcode";
pub const QODER: ChannelId = "qoder";
/// Claude 订阅（OAuth / setup-token / Console API Key）。
pub const CLAUDE: ChannelId = "claude";
/// Google 反重力（Antigravity / AGY）统一网关。Cloud Code + OAuth。
pub const ANTIGRAVITY: ChannelId = "antigravity";
/// Gemini 网页协议。浏览器 Cookie 打 gemini.google.com，和反重力不是同一条通道。
pub const GEMINI_WEB: ChannelId = "gemini-web";
/// 用户自己的 API Key 供应商（`provider/`）。
pub const PROVIDER: ChannelId = "provider";
/// Nexus Mesh 去中心化共享网络（`mesh/`）。
pub const MESH: ChannelId = "mesh";

/// 内置的平台 / 通道 id（含几个写法上的别名：`glm` → `zcode`）。
///
/// 用户建的通道 id 不在这张表里——认它们要问 [`ChannelRegistry::canonical_id`]。
/// 别名前缀（`codex/` `xai/` `agy/` `google/`）只在请求前缀里认，不进这一张表。
pub fn parse_id(id: &str) -> Option<ChannelId> {
    match id.trim().to_ascii_lowercase().as_str() {
        "cursor" => Some(CURSOR),
        "chatgpt" => Some(CHATGPT),
        "grokbot" | "gb" | "sand" => Some(GROKBOT),
        "workbuddy" | "wb" | "codebuddy" => Some(WORKBUDDY),
        "doubao" | "db" => Some(DOUBAO),
        "copilot" | "gh-copilot" | "github-copilot" => Some(COPILOT),
        "loomy" | "xunfei" | "iflytek" => Some(LOOMY),
        "quwork" | "qurwork" => Some(QUWORK),
        "raccoon" | "xhx" | "xiaohuanxiong" | "sensetime" => Some(RACCOON),
        "kimicode" | "kimi-code" | "kimi-cli" => Some(KIMICODE),
        "codearts" | "madao" | "hw-codearts" => Some(CODEARTS),
        "trae" | "trae-cn" | "trae-sg" | "trae-solo" => Some(TRAE),
        "catpaw" | "catdesk" | "maozhua" => Some(CATPAW),
        "amazon-quick" | "amazon_quick" | "aws-quick" | "quickwork" | "quick" => Some(AMAZON_QUICK),
        "qwen-code" | "qwen_code" | "qwencode" => Some(QWEN_CODE),
        "iflow" | "iflow-cli" | "xinliu" => Some(IFLOW),
        "bailian-coding" | "bailian_coding" | "dashscope-coding" => Some(BAILIAN_CODING),
        "opencode-zen" | "opencode_zen" | "zen" => Some(OPENCODE_ZEN),
        "kiro" => Some(KIRO),
        "zcode" | "glm" => Some(ZCODE),
        "qoder" | "qoder-cn" => Some(QODER),
        "claude" => Some(CLAUDE),
        "antigravity" | "agy" | "google" => Some(ANTIGRAVITY),
        "gemini-web" | "gweb" => Some(GEMINI_WEB),
        "provider" => Some(PROVIDER),
        "mesh" | "p2p" => Some(MESH),
        _ => None,
    }
}

/// 设置里能填的通道 id，给报错用。
pub const KNOWN_IDS: &str = "cursor / chatgpt / grokbot / workbuddy / doubao / loomy / quwork / raccoon / kimicode / codearts / trae / catpaw / amazon-quick / qwen-code / iflow / bailian-coding / opencode-zen / kiro / zcode / qoder / claude / antigravity / provider / mesh";

/// 目录 / 接入用的主键：`{通道}/{模型}`。已经带了本通道前缀的原样返回，避免叠两层。
pub fn qualify(channel: &str, model: &str) -> String {
    let model = model.trim();
    if model.is_empty() {
        return channel.to_string();
    }
    let prefix = format!("{channel}/");
    if model.len() >= prefix.len() && model[..prefix.len()].eq_ignore_ascii_case(&prefix) {
        model.to_string()
    } else {
        format!("{channel}/{model}")
    }
}

/// 一条通道能做的事。选路按能力问门禁：一个模型名在聊天目录里不代表它能出图。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    Chat,
    Image,
    Video,
}

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Chat => "chat",
            Capability::Image => "image",
            Capability::Video => "video",
        }
    }
}

/// 一条通道此刻的门禁与目录。每个请求都会问一次，实现要便宜（一次 SQLite 读 / 一次内存读）。
pub trait ChannelGate: Send + Sync {
    /// 此刻有没有号能接。带前缀的显式请求不看这个。
    fn ready(&self) -> bool;
    /// 这个模型名（已剥路由前缀）在这个能力下归这条通道。静态目录 + 上游拉到的目录。
    fn owns(&self, cap: Capability, base_model: &str) -> bool;
    /// 对外报的模型清单（`/v1/models` 与模型广场）。
    fn models(&self, cap: Capability) -> Vec<String>;
    /// 媒体（生图 / 生视频）是否有号能接。默认同 `ready()`；Grok 覆写：免费档服务端零额度，
    /// 有号也不等于能出图。
    fn media_ready(&self) -> bool {
        self.ready()
    }
    /// 平台级不可用与「这一个号出不了」不同：调用方应在取号前直接回这个原因，不能罚号或接力。
    fn unavailable_reason(&self) -> Option<&'static str> {
        None
    }
    /// 不带前缀的名字也归我吗。只有供应商通道认：它的模型清单是用户亲手写的名字，
    /// 裸名对上就是指它；别的通道的裸名一律交给默认通道，不按名字猜。
    fn claims_bare(&self, base_model: &str) -> bool {
        let _ = base_model;
        false
    }
}

/// 永远开着、认一切的门禁——给 Cursor 用：它不靠目录把门，客户端叫得出的名字都往上送。
pub struct OpenGate;

impl ChannelGate for OpenGate {
    fn ready(&self) -> bool {
        true
    }

    fn owns(&self, _cap: Capability, _base_model: &str) -> bool {
        true
    }

    fn models(&self, _cap: Capability) -> Vec<String> {
        Vec::new()
    }
}

pub struct Channel {
    pub id: ChannelId,
    /// 号和后端来自哪个平台（`claude` / `chatgpt` / `provider` …）。内置通道的平台就是自己的 id；
    /// 用户建的通道 id 随用户起，平台才说明它是什么。
    pub platform: &'static str,
    /// 给人看的名字（状态快照、日志）。
    pub label: &'static str,
    /// `/v1/models` 的 `owned_by`。
    pub vendor: &'static str,
    /// 显式路由前缀（小写、带斜杠）。匹配到就强制走这条通道。
    pub prefixes: &'static [&'static str],
    pub lane: Arc<dyn Lane>,
    pub upstream: Arc<dyn Upstream>,
    pub gate: Arc<dyn ChannelGate>,
    /// 上游本身讲 Responses（ChatGPT / Grok）：入站是 Responses 时原始体透传、响应头要等上游。
    pub passthrough: bool,
}

impl Channel {
    /// 这个模型名带不带本通道的前缀；带就剥掉。
    pub fn strip_prefix<'m>(&self, model: &'m str) -> Option<&'m str> {
        let m = model.trim();
        for p in self.prefixes {
            // 按**字节**比：前缀全是 ASCII，但 `model` 直接来自客户端请求体，可能是任意
            // UTF-8。`m[..p.len()]` 在多字节字符中间切会 panic（`"中文模型"` 对 `"cursor/"`
            // 就正好切在第三个字之内），而那是一条只要发个中文模型名就能踩到的路。
            if m.len() >= p.len() && m.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes()) {
                // 前缀以 `/` 收尾，匹配上就保证 `p.len()` 落在字符边界上，这一刀是安全的。
                return Some(&m[p.len()..]);
            }
        }
        None
    }
}

/// Cursor 通道：测试与研究探针用的活跃形态。
pub fn cursor_channel(lane: Arc<dyn Lane>, upstream: Arc<dyn Upstream>) -> Channel {
    cursor_channel_with_gate(lane, upstream, Arc::new(OpenGate))
}

/// 「号池里有号出得了图吗」。
///
/// Cursor 的出图要账号自己带 Grok Bot（上游代号 sand）权限：实测付费号大多有、免费号没有
/// （见 `images` 模块开头第 4 条）。一个都没有就别把出图模型摆出来——一个点下去必然失败的
/// 模型，用户只会以为是我们坏了，而他能做的只有去挨个试号。
pub trait ImageCapableAccounts: Send + Sync {
    fn any_image_capable(&self) -> bool;
}

/// 生产用的墓碑形态：`cursor/…` 与已有默认/客户端路由仍确定落在 Cursor，不会静默改投
/// 另一条付费通道；聊天在取号之前稳定返回 503。生图是另一条 AiService RPC，不由这个
/// Stream 判决代替它下结论，仍保留原目录和执行路径。
///
/// `images` 给 `None` 就一律认为出得了图（测试、研究探针）。
pub fn unavailable_cursor_channel(
    lane: Arc<dyn Lane>,
    upstream: Arc<dyn Upstream>,
    images: Option<Arc<dyn ImageCapableAccounts>>,
) -> Channel {
    cursor_channel_with_gate(
        lane,
        upstream,
        Arc::new(CursorStreamUnavailableGate { images }),
    )
}

struct CursorStreamUnavailableGate {
    images: Option<Arc<dyn ImageCapableAccounts>>,
}

impl ChannelGate for CursorStreamUnavailableGate {
    fn ready(&self) -> bool {
        false
    }

    fn owns(&self, _cap: Capability, _base_model: &str) -> bool {
        true
    }

    fn models(&self, cap: Capability) -> Vec<String> {
        // 对话目录是空的（上游关了 Stream）；出图那条还在，而且只在真有号出得了图时才报。
        if cap == Capability::Image && self.media_ready() {
            return crate::models::IMAGE_MODELS
                .iter()
                .map(|(id, _)| (*id).to_string())
                .collect();
        }
        Vec::new()
    }

    fn media_ready(&self) -> bool {
        self.images
            .as_ref()
            .is_none_or(|accounts| accounts.any_image_capable())
    }

    fn unavailable_reason(&self) -> Option<&'static str> {
        Some(CURSOR_STREAM_UNAVAILABLE_REASON)
    }
}

fn cursor_channel_with_gate(
    lane: Arc<dyn Lane>,
    upstream: Arc<dyn Upstream>,
    gate: Arc<dyn ChannelGate>,
) -> Channel {
    Channel {
        id: CURSOR,
        platform: CURSOR,
        label: "Cursor",
        vendor: "cursor",
        prefixes: &["cursor/"],
        lane,
        upstream,
        gate,
        passthrough: false,
    }
}

// ---------- 用户建的通道：把运行时的名字变成 `'static` ----------

/// 把一个运行时的字符串变成 `&'static str`，同样的内容只留一份。
///
/// 通道的 id / 名字 / 前缀在整个网关里都是 `&'static str`（选路、账本、快照、日志到处在用）。
/// 用户建的通道名字来自通道表，建 / 改 / 删都是用户亲手点的、一辈子几十次，所以按内容去重后
/// 留在进程里的总量就是「用过的不同名字」那几十个短串——比把 `'static` 改成 `Arc<str>`
/// 让半个 crate 跟着改动划算。
pub fn intern(s: &str) -> &'static str {
    static POOL: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut pool = POOL
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .expect("intern pool");
    if let Some(hit) = pool.get(s).copied() {
        return hit;
    }
    let leaked: &'static str = Box::leak(s.to_string().into_boxed_str());
    pool.insert(leaked);
    leaked
}

/// 同 [`intern`]，给一整组前缀用。
pub fn intern_prefixes(list: &[String]) -> &'static [&'static str] {
    static POOL: OnceLock<Mutex<HashMap<Vec<String>, &'static [&'static str]>>> = OnceLock::new();
    let key: Vec<String> = list.to_vec();
    let mut pool = POOL
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .expect("intern prefixes");
    if let Some(hit) = pool.get(&key).copied() {
        return hit;
    }
    let items: Vec<&'static str> = list.iter().map(|s| intern(s)).collect();
    let leaked: &'static [&'static str] = Box::leak(items.into_boxed_slice());
    pool.insert(key, leaked);
    leaked
}

// ---------- 墓碑：前缀还认得，但这条通道不在了 ----------

/// 一块墓碑：占住一组前缀，任何请求都明确拒绝。三种来路——
///
/// - 这个平台还没建通道：`kiro/…` 不能落到默认通道上去，得说「先建一条 Kiro 通道」；
/// - 通道被删了：客户端配置里还写着 `claude-work/…`，同理；
/// - 默认通道被删了：裸名不能随便找一条别的通道接。
///
/// 墓碑不进快照、不进目录，只在选路时出现。
pub fn tombstone_channel(
    id: &str,
    platform: &str,
    label: &str,
    prefixes: &'static [&'static str],
    reason: &str,
) -> Channel {
    let reason = intern(reason);
    Channel {
        id: intern(id),
        platform: intern(platform),
        label: intern(label),
        vendor: "nexus",
        prefixes,
        lane: Arc::new(RefusingLane { reason }),
        upstream: Arc::new(RefusingUpstream { reason }),
        gate: Arc::new(TombstoneGate { reason }),
        passthrough: false,
    }
}

struct TombstoneGate {
    reason: &'static str,
}

impl ChannelGate for TombstoneGate {
    fn ready(&self) -> bool {
        false
    }

    fn owns(&self, _cap: Capability, _base_model: &str) -> bool {
        false
    }

    fn models(&self, _cap: Capability) -> Vec<String> {
        Vec::new()
    }

    fn media_ready(&self) -> bool {
        false
    }

    fn unavailable_reason(&self) -> Option<&'static str> {
        Some(self.reason)
    }
}

/// 生图 / 生视频的路径不问门禁的停用原因（Cursor 的生图在对话停用之后仍然能用），
/// 所以墓碑的号队自己也得拒绝。
struct RefusingLane {
    reason: &'static str,
}

impl Lane for RefusingLane {
    fn acquire<'a>(&'a self, _model: &'a str) -> BoxFuture<'a, Result<Credential, UpstreamError>> {
        let reason = self.reason;
        Box::pin(async move { Err(UpstreamError::new(UpstreamKind::Upstream, 503, reason)) })
    }

    fn acquire_label<'a>(
        &'a self,
        _label: &'a str,
    ) -> BoxFuture<'a, Result<Credential, UpstreamError>> {
        let reason = self.reason;
        Box::pin(async move { Err(UpstreamError::new(UpstreamKind::Upstream, 503, reason)) })
    }

    fn report(&self, _credential: &Credential, _model: &str, _outcome: Outcome<'_>) {}
}

struct RefusingUpstream {
    reason: &'static str,
}

impl Upstream for RefusingUpstream {
    fn stream<'a>(
        &'a self,
        _credential: &'a Credential,
        _request: &'a ChatRequest,
        _on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        let reason = self.reason;
        Box::pin(async move { Err(UpstreamError::new(UpstreamKind::Upstream, 503, reason)) })
    }
}

/// 默认通道不存在（被删了，或设置里写的是一条从没建过的）时，裸名落到这里。
pub const MISSING_DEFAULT_REASON: &str =
    "默认通道已经不在了：在「通道」页把一条通道设为默认，或在模型名前写上通道前缀（例如 claude/…）。";

/// 一次选路的结果。
pub struct Resolved<'a> {
    pub channel: &'a Channel,
    /// 剥掉路由前缀后的模型名（原样大小写）。
    pub base_model: String,
    /// 是显式前缀选中的。
    pub forced: bool,
}

pub struct ChannelRegistry {
    channels: Vec<Channel>,
    /// 墓碑：只在选路时按前缀认，不进 `get` / `iter` / 快照。
    fallbacks: Vec<Channel>,
    /// 默认通道不存在时裸名落到这里。
    missing_default: Channel,
    /// 用户指定的默认通道。和注册表分开一把锁，改设置不用重建通道、也不用重启网关。
    default_id: Arc<RwLock<String>>,
    /// 多厂商模型路由与优先级策略。和服务层共用同一把锁，改了下一发立刻生效。
    routing_policy: Arc<RwLock<RoutingPolicy>>,
}

impl ChannelRegistry {
    /// 第一条是 Cursor（结构上的底），出厂默认也是它；用户之后可以改。
    pub fn new(cursor: Channel) -> Self {
        Self {
            channels: vec![cursor],
            fallbacks: Vec::new(),
            missing_default: tombstone_channel(
                "default",
                "default",
                "默认通道",
                &[],
                MISSING_DEFAULT_REASON,
            ),
            default_id: Arc::new(RwLock::new(CURSOR.to_string())),
            routing_policy: Arc::new(RwLock::new(RoutingPolicy::default())),
        }
    }

    /// 跟服务层共用同一把默认通道锁：设置一改，正在听的网关下一发就照新的走。
    pub fn share_default(mut self, slot: Arc<RwLock<String>>) -> Self {
        self.default_id = slot;
        self
    }

    /// 跟服务层共用同一把多厂商路由优先级策略锁。
    pub fn share_routing_policy(mut self, slot: Arc<RwLock<RoutingPolicy>>) -> Self {
        self.routing_policy = slot;
        self
    }

    pub fn routing_policy(&self) -> RoutingPolicy {
        self.routing_policy.read().expect("routing policy").clone()
    }

    pub fn with(mut self, channel: Channel) -> Self {
        debug_assert!(
            !self.channels.iter().any(|c| c.id == channel.id),
            "通道 id 重复：{}",
            channel.id
        );
        self.channels.push(channel);
        self
    }

    /// 加一块墓碑（见 [`tombstone_channel`]）。前缀和真通道撞了的不加：真通道优先。
    pub fn with_fallback(mut self, tombstone: Channel) -> Self {
        let clash = |p: &str| {
            self.channels
                .iter()
                .chain(self.fallbacks.iter())
                .any(|c| c.prefixes.iter().any(|q| q.eq_ignore_ascii_case(p)))
        };
        let prefixes: Vec<String> = tombstone
            .prefixes
            .iter()
            .filter(|p| !clash(p))
            .map(|p| p.to_string())
            .collect();
        if prefixes.is_empty() {
            return self;
        }
        let tombstone = Channel {
            prefixes: intern_prefixes(&prefixes),
            ..tombstone
        };
        self.fallbacks.push(tombstone);
        self
    }

    pub fn default_id(&self) -> String {
        self.default_id.read().expect("default channel").clone()
    }

    /// 把一个用户给的名字认成这张表里的通道 id：先按原样比，再按平台别名（`glm` → `zcode`）比。
    pub fn canonical_id(&self, id: &str) -> Option<ChannelId> {
        let raw = id.trim().to_ascii_lowercase();
        if let Some(ch) = self.get(&raw) {
            return Some(ch.id);
        }
        parse_id(&raw)
            .and_then(|alias| self.get(alias))
            .map(|ch| ch.id)
    }

    pub fn set_default(&self, id: &str) -> Result<(), String> {
        let Some(found) = self.canonical_id(id) else {
            return Err(format!("没有这条通道：{}", id.trim()));
        };
        *self.default_id.write().expect("default channel") = found.to_string();
        Ok(())
    }

    pub fn default_channel(&self) -> &Channel {
        let id = self.default_id();
        self.get(&id).unwrap_or(&self.missing_default)
    }

    pub fn get(&self, id: &str) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Channel> {
        self.channels.iter()
    }

    /// Cursor 之外的通道（用户建的、Mesh）。墓碑不在里面。
    pub fn extras(&self) -> impl Iterator<Item = &Channel> {
        self.channels.iter().skip(1)
    }

    /// 这个平台排在最前的那条通道：平台自己的前缀和别名落到它。
    pub fn first_of_platform(&self, platform: &str) -> Option<&Channel> {
        self.channels.iter().find(|c| c.platform == platform)
    }

    /// `head/…` 这样写的模型名有没有通道（或墓碑）认领。给「这是不是通道前缀」类的判断用。
    pub fn claims_prefix(&self, head: &str) -> bool {
        let p = format!("{}/", head.trim());
        self.channels
            .iter()
            .chain(self.fallbacks.iter())
            .any(|c| c.prefixes.iter().any(|q| q.eq_ignore_ascii_case(&p)))
    }

    pub fn resolve(&self, model: &str, cap: Capability) -> Resolved<'_> {
        let model = model.trim();
        let policy = self.routing_policy();
        for ch in self.channels.iter().chain(self.fallbacks.iter()) {
            if let Some(rest) = ch.strip_prefix(model) {
                let rest = rest.trim();
                let base = if rest.is_empty() {
                    fallback_model(ch, cap)
                } else {
                    policy.apply_alias(rest).to_string()
                };
                return Resolved {
                    channel: ch,
                    base_model: base,
                    forced: true,
                };
            }
        }
        let default = self.default_channel();
        if !model.is_empty() && cap == Capability::Chat {
            // Mesh 明确匹配了对端节点指纹/设备名的请求，无论默认通道是否停用都应当直接放行并路由至 Mesh，
            // 避免被默认通道的墓碑误杀拦截。
            if let Some(mesh_ch) = self
                .channels
                .iter()
                .find(|ch| ch.id == MESH && ch.gate.claims_bare(model))
            {
                return Resolved {
                    channel: mesh_ch,
                    base_model: model.to_string(),
                    forced: false,
                };
            }

            // 用户保留的默认通道若是平台级墓碑，裸模型也必须确定落回它：否则供应商对同名
            // 模型的兼容认领会先抢占请求，造成静默外送和意外计费。显式 `provider/…` 已在上面
            // 命中，不受影响；默认通道可用时继续保留旧版裸供应商模型兼容。
            if default.gate.unavailable_reason().is_none() {
                if let Some(ch) = self.channels.iter().find(|ch| ch.gate.claims_bare(model)) {
                    return Resolved {
                        channel: ch,
                        base_model: model.to_string(),
                        forced: false,
                    };
                }
            }
        }
        let ch = default;
        let base = if model.is_empty() {
            fallback_model(ch, cap)
        } else {
            model.to_string()
        };
        Resolved {
            channel: ch,
            base_model: base,
            forced: false,
        }
    }

    /// 多厂商优先级选路：返回按优先级从高到低排列的候选通道链（供统一单 Key 路由与跨通道故障转移）。
    ///
    /// - 显式带前缀（例如 `claude/claude-sonnet-4-6`）：严格返回唯一指定通道，绝不跨通道转移；
    /// - 裸模型名且 `unified_bare_routing = true`：收集所有就绪且认领/支持该模型的通道，按
    ///   `model_priorities > channel_order > default_channel > 注册顺序` 排列；
    /// - 若无多源命中或关闭了统一路由，回退至单通道 [`Self::resolve`]。
    pub fn resolve_candidates(&self, model: &str, cap: Capability) -> Vec<Resolved<'_>> {
        let model = model.trim();
        let policy = self.routing_policy();
        for ch in self.channels.iter().chain(self.fallbacks.iter()) {
            if let Some(rest) = ch.strip_prefix(model) {
                let rest = rest.trim();
                let base = if rest.is_empty() {
                    fallback_model(ch, cap)
                } else {
                    policy.apply_alias(rest).to_string()
                };
                return vec![Resolved {
                    channel: ch,
                    base_model: base,
                    forced: true,
                }];
            }
        }
        if !policy.unified_bare_routing || model.is_empty() || cap != Capability::Chat {
            return vec![self.resolve(model, cap)];
        }
        // Mesh 对端节点指纹匹配优先直达，不参与普通多厂商排序。
        if let Some(mesh_ch) = self
            .channels
            .iter()
            .find(|ch| ch.id == MESH && ch.gate.claims_bare(model))
        {
            return vec![Resolved {
                channel: mesh_ch,
                base_model: model.to_string(),
                forced: false,
            }];
        }
        let default_id = self.default_id();
        let mut matched: Vec<&Channel> = self
            .channels
            .iter()
            .filter(|ch| {
                ch.id != MESH
                    && ch.gate.unavailable_reason().is_none()
                    && ch.gate.ready()
                    && (ch.gate.claims_bare(model)
                        || (!ch.gate.models(cap).is_empty() && ch.gate.owns(cap, model)))
            })
            .collect();
        if matched.is_empty() {
            return vec![self.resolve(model, cap)];
        }
        policy.sort_channels(model, &default_id, &mut matched);
        matched
            .into_iter()
            .map(|ch| Resolved {
                channel: ch,
                base_model: model.to_string(),
                forced: false,
            })
            .collect()
    }
}

/// 网关正在用的那张通道表。
///
/// 用户建 / 删通道时整张换掉：在途的请求手里拿着旧表跑完，下一发照新表走，网关不用重启、
/// 端口不用重绑（重绑可能被别的程序抢走端口，客户端里抄过的地址就失效了）。
/// 号队是跨表共享的 `Arc`，换表不丢「当前号 / 冷却」这些接力状态。
#[derive(Clone)]
pub struct Channels(Arc<RwLock<Arc<ChannelRegistry>>>);

impl Channels {
    pub fn new(registry: ChannelRegistry) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(registry))))
    }

    /// 此刻这张表。拿到的是一份快照：之后换表不影响它。
    pub fn load(&self) -> Arc<ChannelRegistry> {
        self.0.read().expect("channel registry").clone()
    }

    pub fn store(&self, registry: ChannelRegistry) {
        *self.0.write().expect("channel registry") = Arc::new(registry);
    }
}

impl From<ChannelRegistry> for Channels {
    fn from(registry: ChannelRegistry) -> Self {
        Self::new(registry)
    }
}

fn fallback_model(ch: &Channel, cap: Capability) -> String {
    if let Some(id) = ch.gate.models(cap).into_iter().next() {
        return id;
    }
    match cap {
        Capability::Chat | Capability::Image => "auto".into(),
        Capability::Video => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeviceIdentity;
    use crate::lane::{Credential, StaticLane};
    use crate::upstream::CursorUpstream;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FixedGate {
        ready: AtomicBool,
        media: AtomicBool,
        chat: Vec<&'static str>,
        image: Vec<&'static str>,
    }

    impl ChannelGate for FixedGate {
        fn ready(&self) -> bool {
            self.ready.load(Ordering::Relaxed)
        }
        fn owns(&self, cap: Capability, m: &str) -> bool {
            let list = match cap {
                Capability::Chat => &self.chat,
                Capability::Image => &self.image,
                Capability::Video => return false,
            };
            list.iter().any(|x| x.eq_ignore_ascii_case(m))
        }
        fn models(&self, cap: Capability) -> Vec<String> {
            match cap {
                Capability::Chat => self.chat.iter().map(|s| s.to_string()).collect(),
                Capability::Image => self.image.iter().map(|s| s.to_string()).collect(),
                Capability::Video => vec![],
            }
        }
        fn media_ready(&self) -> bool {
            self.media.load(Ordering::Relaxed)
        }
    }

    struct BareClaimGate;

    impl ChannelGate for BareClaimGate {
        fn ready(&self) -> bool {
            true
        }
        fn owns(&self, cap: Capability, model: &str) -> bool {
            cap == Capability::Chat && model.eq_ignore_ascii_case("m")
        }
        fn models(&self, cap: Capability) -> Vec<String> {
            if cap == Capability::Chat {
                vec!["m".to_string()]
            } else {
                Vec::new()
            }
        }
        fn claims_bare(&self, model: &str) -> bool {
            self.owns(Capability::Chat, model)
        }
    }

    fn lane() -> Arc<dyn Lane> {
        Arc::new(StaticLane::new(Credential {
            label: "l".into(),
            access_token: "t".into(),
            identity: DeviceIdentity::derived("t"),
        }))
    }

    fn channel(
        id: ChannelId,
        prefixes: &'static [&'static str],
        gate: Arc<dyn ChannelGate>,
    ) -> Channel {
        Channel {
            id,
            platform: id,
            label: id,
            vendor: id,
            prefixes,
            lane: lane(),
            upstream: Arc::new(CursorUpstream::new(Default::default())),
            gate,
            passthrough: false,
        }
    }

    fn registry(ready: bool, media: bool) -> ChannelRegistry {
        let gate = Arc::new(FixedGate {
            ready: AtomicBool::new(ready),
            media: AtomicBool::new(media),
            chat: vec!["gpt-5.4"],
            image: vec!["gpt-image-1"],
        });
        ChannelRegistry::new(channel(CURSOR, &["cursor/"], Arc::new(OpenGate))).with(channel(
            CHATGPT,
            &["chatgpt/", "codex/"],
            gate,
        ))
    }

    #[test]
    fn prefix_forces_the_channel_even_without_accounts() {
        let r = registry(false, false);
        let got = r.resolve("codex/gpt-5.4", Capability::Chat);
        assert_eq!(got.channel.id, CHATGPT);
        assert!(got.forced);
        assert_eq!(got.base_model, "gpt-5.4");
        assert_eq!(
            r.resolve("cursor/gpt-5.4", Capability::Chat).channel.id,
            CURSOR
        );
    }

    #[test]
    fn unavailable_default_precedes_bare_claims_but_not_explicit_prefixes() {
        let unavailable = ChannelRegistry::new(unavailable_cursor_channel(
            lane(),
            Arc::new(CursorUpstream::new(Default::default())),
            None,
        ))
        .with(channel(PROVIDER, &["provider/"], Arc::new(BareClaimGate)));
        let bare = unavailable.resolve("m", Capability::Chat);
        assert_eq!(bare.channel.id, CURSOR);
        assert_eq!(bare.base_model, "m");
        assert!(!bare.forced);
        let explicit = unavailable.resolve("provider/m", Capability::Chat);
        assert_eq!(explicit.channel.id, PROVIDER);
        assert_eq!(explicit.base_model, "m");
        assert!(explicit.forced);

        let available = ChannelRegistry::new(channel(CURSOR, &["cursor/"], Arc::new(OpenGate)))
            .with(channel(PROVIDER, &["provider/"], Arc::new(BareClaimGate)));
        assert_eq!(
            available.resolve("m", Capability::Chat).channel.id,
            PROVIDER
        );
    }

    /// `model` 整个来自客户端请求体，可能是任意 UTF-8。按字节切前缀时若切在多字节字符中间
    /// 会 panic，而这条路发一个中文模型名就能踩到。
    #[test]
    fn a_multibyte_model_name_does_not_panic() {
        let r = registry(true, true);
        for name in ["中文模型", "модель", "🙂", "モデル", "codex/中文模型"] {
            let got = r.resolve(name, Capability::Chat);
            // 只有最后那个带前缀的才该被强制到 ChatGPT；其余是裸名，走默认通道。
            let expect_forced = name.starts_with("codex/");
            assert_eq!(got.forced, expect_forced, "{name}");
            assert_eq!(
                got.channel.id,
                if expect_forced { CHATGPT } else { CURSOR },
                "{name}"
            );
        }
    }

    #[test]
    fn bare_names_go_to_the_user_default_not_whoever_owns_them() {
        let r = registry(true, true);
        assert_eq!(r.resolve("gpt-5.4", Capability::Chat).channel.id, CURSOR);
        assert_eq!(
            r.resolve("gpt-image-1", Capability::Image).channel.id,
            CURSOR
        );
        r.set_default(CHATGPT).unwrap();
        assert_eq!(r.resolve("gpt-5.4", Capability::Chat).channel.id, CHATGPT);
        assert_eq!(
            r.resolve("claude-sonnet-5", Capability::Chat).channel.id,
            CHATGPT
        );
        assert_eq!(r.resolve("", Capability::Chat).base_model, "gpt-5.4");
        assert_eq!(
            r.resolve("cursor/claude-sonnet-5", Capability::Chat)
                .channel
                .id,
            CURSOR
        );
    }

    fn user_channel(id: &str, platform: &'static str, prefixes: &[&str]) -> Channel {
        let prefixes: Vec<String> = prefixes.iter().map(|p| p.to_string()).collect();
        Channel {
            id: intern(id),
            platform,
            label: intern(id),
            vendor: platform,
            prefixes: intern_prefixes(&prefixes),
            lane: lane(),
            upstream: Arc::new(CursorUpstream::new(Default::default())),
            gate: Arc::new(OpenGate),
            passthrough: false,
        }
    }

    #[test]
    fn user_channels_route_by_their_own_prefix_and_platform_aliases_go_to_the_first() {
        let r = ChannelRegistry::new(channel(CURSOR, &["cursor/"], Arc::new(OpenGate)))
            .with(user_channel(
                "claude-work",
                CLAUDE,
                &["claude-work/", "claude/"],
            ))
            .with(user_channel("claude-home", CLAUDE, &["claude-home/"]))
            .with_fallback(tombstone_channel(
                KIRO,
                KIRO,
                "Kiro",
                &["kiro/"],
                "还没有 Kiro 通道",
            ));
        let got = r.resolve("claude-home/claude-sonnet-5", Capability::Chat);
        assert_eq!(got.channel.id, "claude-home");
        assert_eq!(got.base_model, "claude-sonnet-5");
        assert_eq!(
            r.resolve("claude/claude-sonnet-5", Capability::Chat)
                .channel
                .id,
            "claude-work",
            "平台前缀落到排在最前的那条"
        );
        assert_eq!(r.first_of_platform(CLAUDE).unwrap().id, "claude-work");
        assert!(r.first_of_platform(KIRO).is_none(), "墓碑不算通道");

        let dead = r.resolve("kiro/claude-sonnet-4.5", Capability::Chat);
        assert_eq!(
            dead.channel.gate.unavailable_reason(),
            Some("还没有 Kiro 通道")
        );
        assert!(dead.forced, "前缀认得，不落到默认通道");
        assert!(r.get(KIRO).is_none(), "墓碑不进 get");
        assert!(r.claims_prefix("kiro"));
        assert!(r.claims_prefix("Claude-Work"));
        assert!(!r.claims_prefix("openrouter"));
        assert_eq!(r.extras().count(), 2);
    }

    #[test]
    fn a_tombstone_never_shadows_a_real_channel() {
        let r = ChannelRegistry::new(channel(CURSOR, &["cursor/"], Arc::new(OpenGate)))
            .with(user_channel("kiro", KIRO, &["kiro/"]))
            .with_fallback(tombstone_channel(KIRO, KIRO, "Kiro", &["kiro/"], "gone"));
        assert_eq!(r.resolve("kiro/x", Capability::Chat).channel.id, "kiro");
        assert!(r
            .resolve("kiro/x", Capability::Chat)
            .channel
            .gate
            .unavailable_reason()
            .is_none());
    }

    #[test]
    fn a_missing_default_refuses_bare_names_instead_of_picking_another_channel() {
        let r = ChannelRegistry::new(channel(CURSOR, &["cursor/"], Arc::new(OpenGate)))
            .with(user_channel("claude", CLAUDE, &["claude/"]))
            .with(channel(PROVIDER, &["provider/"], Arc::new(BareClaimGate)));
        *r.default_id.write().unwrap() = "claude-deleted".into();
        let got = r.resolve("m", Capability::Chat);
        assert_eq!(
            got.channel.gate.unavailable_reason(),
            Some(MISSING_DEFAULT_REASON)
        );
        assert!(!got.forced);
        assert!(r.set_default("nope").is_err());
        r.set_default(" Claude ").unwrap();
        assert_eq!(r.default_id(), "claude");
        assert_eq!(
            r.resolve("m", Capability::Chat).channel.id,
            PROVIDER,
            "默认通道可用时供应商照旧认领裸名"
        );
    }

    #[test]
    fn the_shared_slot_swaps_whole_tables() {
        let slot = Channels::new(registry(true, false));
        let before = slot.load();
        slot.store(
            ChannelRegistry::new(channel(CURSOR, &["cursor/"], Arc::new(OpenGate)))
                .with(user_channel("claude", CLAUDE, &["claude/"])),
        );
        assert!(before.get(CHATGPT).is_some(), "手里的旧表不受影响");
        assert!(slot.load().get(CHATGPT).is_none());
        assert!(slot.load().get("claude").is_some());
    }

    #[test]
    fn interning_returns_the_same_slice_for_the_same_text() {
        let a = intern(&String::from("claude-work"));
        let b = intern("claude-work");
        assert!(std::ptr::eq(a, b));
        let p = intern_prefixes(&["x/".to_string()]);
        let q = intern_prefixes(&["x/".to_string()]);
        assert!(std::ptr::eq(p, q));
    }

    #[test]
    fn qualify_does_not_double_the_channel_prefix() {
        assert_eq!(qualify(CURSOR, "claude-opus-5"), "cursor/claude-opus-5");
        assert_eq!(
            qualify(CURSOR, "cursor/claude-opus-5"),
            "cursor/claude-opus-5"
        );
        assert_eq!(qualify("chatgpt", ""), "chatgpt");
    }

    #[test]
    fn parse_id_recognizes_qwen_code_and_iflow_aliases() {
        for raw in ["qwen-code", "qwen_code", "qwencode", "QWEN-CODE"] {
            assert_eq!(parse_id(raw), Some(QWEN_CODE));
        }
        for raw in ["iflow", "iflow-cli", "xinliu", "IFLOW-CLI"] {
            assert_eq!(parse_id(raw), Some(IFLOW));
        }
        assert!(KNOWN_IDS.contains("qwen-code"));
        assert!(KNOWN_IDS.contains("iflow"));
    }

    #[test]
    fn parse_id_recognizes_bailian_coding_and_opencode_zen_aliases() {
        for raw in [
            "bailian-coding",
            "bailian_coding",
            "dashscope-coding",
            "BAILIAN-CODING",
        ] {
            assert_eq!(parse_id(raw), Some(BAILIAN_CODING));
        }
        assert_eq!(parse_id("bailian"), None);
        for raw in ["opencode-zen", "opencode_zen", "zen", "OPENCODE-ZEN"] {
            assert_eq!(parse_id(raw), Some(OPENCODE_ZEN));
        }
        assert!(KNOWN_IDS.contains("bailian-coding"));
        assert!(KNOWN_IDS.contains("opencode-zen"));
    }
}
