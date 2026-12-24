//! `aetherhub-gateway` —— 本机 `127.0.0.1` 上的推理网关。
//!
//! 对外是 OpenAI / Anthropic / Responses 兼容口，对上游讲 Cursor 的
//! `aiserver.v1.InferenceService/Stream`（以及 ChatGPT / Kiro 各自的后端）。号从用户自己的
//! 账号（`aetherhub-accounts` 等）或本机 Cursor 登录态来。网关本身**不改 Cursor 一个字节**。
//!
//! 客户端入口只有一种：讲 OpenAI / Anthropic 方言的标准客户端（Claude Code、Codex、SDK、curl）。
//! Cursor IDE 的 Agent 面板**不经过**网关——面板走 `agent.v1` 到 api5，客户端没有任何指向
//! 127.0.0.1 的口子；要让面板换号付账是补丁（`aetherhub-sand` / `aetherhub-crsr`）的事，与网关无关。
//! 早先另开过一条 h2c 透传口给 `cursor-agent` CLI 与 Sand 改道用，两条链路都没有端到端验收过，
//! 2026-09 整条拆掉：网关只干一件事——拿号池的号，对本机客户端讲标准方言。
//!
//! 这是对 ARCHITECTURE §1.2「不做本地网关」的有意反转；边界仍按 §3.4：只向下依赖
//! `aetherhub-accounts` / `aetherhub-cursor` / `aetherhub-core`，不改任何现有 crate。它是 desktop 里第一个
//! 要跟着 Cursor 协议变化的模块，所以默认关闭、可整体拆卸——坏了只影响网关，切号与账号照常。
//!
//! 核心策略是**额度接力**而不是负载均衡：一个用户一台机器，任何时刻一个号就够；一直用当前号，
//! 额度到线才接力下一个。这样会话粘性天然成立、换号频率极低、不必解析 protobuf 做 sticky。
//!
//! 结构（依赖只向下）：
//!
//! ```text
//! service     编排：起停 / 设置 / 口令 / 状态（Tauri 只认它）
//! server      127.0.0.1 HTTP：/v1/chat/completions /v1/messages /v1/responses /v1/models
//!             /v1/images/generations（+ 别名）
//!   ├─ inbound    OpenAI Chat / Responses / Anthropic Messages ⇄ 统一表示（parse + SSE serialize）
//!   ├─ channel    通道注册表：`{通道}/{模型}` 选路，默认通道由用户指定；墓碑兜住不在了的前缀
//!   ├─ channel_store  用户建的通道（平台 + 前缀 + 挑进来的号）落库
//!   ├─ platform   能建通道的平台：前缀、别名、通道 id 的规矩
//!   ├─ models     客户端模型名 → Cursor 模型名（不映射的话 Claude Code 直连必 400）+ force_model
//!   ├─ lane       号从哪来：RelayLane 额度接力 + Source（Cursor 登录号 / aetherhub-accounts 托管号 /
//!   │             订阅号——每条通道自己一条 lane）
//!   ├─ ledger     请求账本：每次请求记一行（账号 / 模型 / token / 耗时），概览的「本地用量」
//!   ├─ upstream   推理后端 trait + CursorUpstream（server 用假后端可不联网全测）
//!   ├─ codex      第二个后端：ChatGPT 订阅号直连 chatgpt.com/backend-api/codex/responses
//!   │             （Responses 入站原样透传，其余方言桥接；协议纯函数在 codex::protocol）
//!   ├─ kiro / zcode / qoder  另几个订阅后端。Qoder 出站是 COSY 签名的 SSE，
//!   │             不经过 qodercli
//!   ├─ inference  InferenceService/Stream 客户端：请求构造 + Collector 流驱动 + 错误映射
//!   ├─ images     AiService/RunGenerateImage 客户端：一次一张的生图 + OpenAI images 形状
//!   ├─ media      异步媒体任务（生视频）登记簿
//!   ├─ normalized 统一中间表示（按 Anthropic Messages 建模）
//!   ├─ error      上游错误分类（每一类对应一种处置）
//!   ├─ connect    ConnectRPC 信封分帧 + HTTP/2 服务端流
//!   ├─ proto      aiserver.v1.Inference* 类型（scripts/gen-proto.py 从 bundle 机器生成）
//!   ├─ headers    aiserver IDE 请求头集合
//!   └─ identity   账号锚点 + 设备身份 + checksum（纯函数）
//! ```
//!
//! 以上全部已落地并对真上游验证（`examples/probe.rs` / `serve.rs`）。
//! Tauri 侧在 `apps/desktop/src-tauri/src/commands/gateway.rs` 与 `pages/GatewayPage.tsx`。
//!
//! 协议知识移植自上游私有仓库里线上验证过的 JS 实现：纯函数的测试向量由它直接跑出来，
//! 消息映射拿它的编码器字节做跨实现对拍，不凭记忆、不凭"理解"重写。有意偏离它的地方只有两处，
//! 都在代码注释里说明了理由：上游 OUTPUT_TOKEN_LIMIT 在已有输出时算 `finish=length` 而不是报错；
//! Anthropic user 消息里的 tool_result 在解析层拆成独立 tool 消息（JS 那边会把它们丢掉）。

pub mod antigravity;
pub mod bundle;
pub mod bundle_guard;
pub mod channel;
pub mod channel_store;
pub mod clash_verge;
pub mod claude;
pub mod codex;
pub mod connect;
pub mod cursor;
pub mod daily_tasks;
#[cfg(test)]
mod e2e_sim_tests;
pub mod error;
pub mod gemini_web;
pub mod grokbot;
pub mod headers;
pub mod identity;
pub mod images;
pub mod inbound;
pub mod inference;
pub mod keepalive;
pub mod kiro;
pub mod lane;
pub mod ledger;
pub mod media;
pub mod mesh;
pub mod models;
pub mod normalized;
pub mod outbound;
pub mod platform;
pub mod playground;
pub mod pricing;
pub mod priority;
pub mod proto;
#[cfg(test)]
mod proto_tests;
pub mod provider;
pub mod proxy_allocator;
pub mod proxy_quality;
pub mod qoder;
pub mod reqlog;
pub mod routes;
#[cfg(test)]
mod scope_tests;
pub mod server;
pub mod service;
pub mod sse;
pub mod sub_keys;
pub mod subscriptions;
pub mod upstream;
pub mod zcode;

pub use antigravity::AntigravityUpstream;
pub use bundle::{
    local_lan_ipv4s, BundleExportOptions, BundleExportResult, BundleFormat, BundleImportOptions,
    BundleImportResult, PlatformImportStats,
};
pub use bundle_guard::{AuditItemStatus, AuditedEntryPreview, BundleInspectResult};
pub use channel::{
    Capability, Channel, ChannelGate, ChannelId, ChannelRegistry, Channels, OpenGate,
};
pub use codex::{CodexConfig, CodexUpstream};
pub use error::{UpstreamError, UpstreamKind};
pub use headers::{ai_headers, HeaderList, RequestNonce};
pub use identity::DeviceIdentity;
pub use images::{GeneratedImage, ImageRequest};
pub use inference::{http_client, stream, StreamConfig};
pub use keepalive::{
    ChannelCircuitView, ChannelKeepaliveOverride, ChannelKeepalivePatch,
    ChannelKeepalivePolicyView, ChannelKeepaliveSpec, KeepaliveConfig, KeepaliveEvent,
    KeepalivePreset, KeepaliveStatus, KeepaliveStrategy, KeepaliveSweepReport, QuietHoursConfig,
};
pub use kiro::KiroUpstream;
pub use lane::{
    ChannelMembers, Credential, CursorLoginSource, Lane, LaneSnapshot, Member, Outcome, RelayLane,
    Roster, StaticLane, StoredAccountsSource, SubscriptionAccounts, SubscriptionSource,
};
pub use ledger::{
    BillingMeta, Ledger, ModelTokens, NamedUsage, RecentRequest, RequestRecord, Totals,
    UsageSummary, UsageWindow,
};
pub use media::{MediaJob, MediaJobs, VideoJob, VideoRequest, VideoStatus};
pub use normalized::{
    ChatRequest, Completion, Delta, FinishReason, ImageInput, InputBasis, Message, Reasoning, Role,
    Sampling, ToolCall, ToolChoice, ToolDef, ToolResult, Usage,
};
pub use outbound::{probe_exit_ip, ExitIpProbe, ProxyTestOutcome};
pub use priority::{build_routing_matrix, ModelChannelOption, ModelRoutingRow, RoutingPolicy};
pub use provider::doubao::DoubaoLocalProbe;
pub use provider::radar::{LocalClientImportOutcome, LocalClientRadarItem};
pub use server::Gateway;
pub use service::{
    normalize_bind_host, normalize_public_url, AccountIsolationOutcome, AutoPinOutcome,
    ChannelInput, ChannelPatch, ChannelSnapshot, ChannelView, GatewayService, GatewaySettings,
    GatewaySettingsPatch, GatewayStatus, PlatformAccountView, SettingsPatch, SubscriptionServices,
    UnifiedPlatformPool, UnifiedPoolAccount,
};
pub use sub_keys::{
    AuthError, AuthPrincipal, KeyRing, RuntimeSubKey, SubKeyCreated, SubKeyInput,
    SubKeyModelBreakdown, SubKeyPatch, SubKeyStatement, SubKeyStore, SubKeyView,
};
pub use upstream::{CursorUpstream, Upstream};
