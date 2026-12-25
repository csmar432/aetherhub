//! Cursor Composer 原生 Agent 服务引擎（Connect-RPC BidiAppend + RunSSE 会话中心）。
//!
//! 支持端点：
//! - `POST /cursor/route/agent.v1.AgentService/RunSSE` (下行事件流：Connect Envelopes / text/event-stream)
//! - `POST /cursor/route/agent.v1.AgentService/Run` (兼容流式运行)
//! - `POST /cursor/route/aiserver.v1.BidiService/BidiAppend` (上行消息追加：十六进制编码 Protobuf)
//!
//! 核心设计：
//! 1. 响应 Cursor 官方标准双向通讯协议：通过 `RunSSE` 保持下行长连接，通过 `BidiAppend` 接收客户端指令；
//! 2. 内存级无锁会话中继（Session Registry）：按 `request_id` 自动配对事件管道，支持任意到达顺序；
//! 3. 完整解构 `AgentRunRequest`：提取自选模型（如 gpt-5.6-luna）、多轮上下文（ConversationHistory）、
//!    用户提示词与 SelectedContext（附加代码文件、选区、规则）；
//! 4. 驱动网关目标异构通道（OpenAI / Claude / DeepSeek），实时流式推送 `ThinkingDelta`、`TextDelta`、
//!    `ThinkingCompleted`，并在收尾时回发 `TurnEnded` 用量与 Connect 协议终止帧。

use super::proto::agent::v1 as agent;
use super::proto::aiserver::v1 as ai;
use super::{settle_cursor_turn, CursorTurnSettlement};
use crate::channel::Capability;
use crate::lane::{Credential, Lane, Outcome};
use crate::normalized::{
    ChatRequest, Delta, ImageInput, Message, Role, Sampling, ToolChoice, ToolDef, ToolResult,
};
use crate::server::Gateway;
use crate::sub_keys::AuthPrincipal;
use crate::upstream::Upstream;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use prost::Message as _;
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

/// Connect 协议流式终结标志位 (bit 1)
pub const CONNECT_END_STREAM_FLAG: u8 = 0x02;

const MAX_CUSTOM_CONVERSATION_RECORDS: usize = 512;
const MAX_SESSION_TOOL_RESULTS: usize = 128;

/// 跨轮持久化的自定义会话元数据与已执行工具结果缓存（供后续 `ConversationAction` 路由及历史 `ToolResult` 无损回放）
#[derive(Clone, Debug)]
pub struct CustomConversationMeta {
    pub conversation_id: Option<String>,
    pub model_id: String,
    pub tool_results: VecDeque<ToolResult>,
    pub updated_at: Instant,
}

/// 单个活跃 Agent 会话内部通道状态
pub struct SessionHandle {
    pub tx: mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
    pub rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<Result<Bytes, std::io::Error>>>>,
    pub exec_tx: mpsc::UnboundedSender<agent::ExecClientMessage>,
    pub exec_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<agent::ExecClientMessage>>>,
    pub interaction_tx: mpsc::UnboundedSender<agent::InteractionResponse>,
    pub interaction_rx:
        std::sync::Mutex<Option<mpsc::UnboundedReceiver<agent::InteractionResponse>>>,
    pub cancelled: AtomicBool,
    pub is_official_proxy: AtomicBool,
    pub cancel_notify: tokio::sync::Notify,
    pub active_exec_id: AtomicU32,
    pub created_at: Instant,
}

impl SessionHandle {
    pub fn new() -> (Self, mpsc::UnboundedSender<Result<Bytes, std::io::Error>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (exec_tx, exec_rx) = mpsc::unbounded_channel();
        let (interaction_tx, interaction_rx) = mpsc::unbounded_channel();
        (
            Self {
                tx: tx.clone(),
                rx: std::sync::Mutex::new(Some(rx)),
                exec_tx,
                exec_rx: std::sync::Mutex::new(Some(exec_rx)),
                interaction_tx,
                interaction_rx: std::sync::Mutex::new(Some(interaction_rx)),
                cancelled: AtomicBool::new(false),
                is_official_proxy: AtomicBool::new(false),
                cancel_notify: tokio::sync::Notify::new(),
                active_exec_id: AtomicU32::new(0),
                created_at: Instant::now(),
            },
            tx,
        )
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn set_active_exec(&self, exec_id: u32) {
        self.active_exec_id.store(exec_id, Ordering::SeqCst);
    }

    pub fn clear_active_exec(&self, exec_id: u32) {
        let _ =
            self.active_exec_id
                .compare_exchange(exec_id, 0, Ordering::SeqCst, Ordering::SeqCst);
    }

    /// 标记取消并在当前有本地工具执行时向客户端下发 `ExecServerAbort`
    pub fn cancel_and_abort(&self) -> Option<u32> {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
        let running_exec = self.active_exec_id.swap(0, Ordering::SeqCst);
        if running_exec != 0 {
            let abort_msg = build_exec_server_abort(running_exec);
            let _ = self.tx.send(Ok(encode_agent_server_message(&abort_msg)));
            Some(running_exec)
        } else {
            None
        }
    }
}

/// 全局 Agent 会话注册表（双向通道总线 + 跨轮自定义会话与工具输出状态池）
pub struct AgentSessionRegistry {
    sessions: RwLock<HashMap<String, Arc<SessionHandle>>>,
    custom_conversations: RwLock<HashMap<String, CustomConversationMeta>>,
    alias_to_conversation: RwLock<HashMap<String, String>>,
}

impl Default for AgentSessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentSessionRegistry {
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
            custom_conversations: RwLock::new(HashMap::new()),
            alias_to_conversation: RwLock::new(HashMap::new()),
        }
    }

    pub fn get_handle(&self, key: &str) -> Option<Arc<SessionHandle>> {
        let map = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        map.get(key).cloned()
    }

    /// 获取或创建下行发送端
    pub fn get_or_create_tx(
        &self,
        request_id: &str,
    ) -> mpsc::UnboundedSender<Result<Bytes, std::io::Error>> {
        let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
        self.clean_expired(&mut map);

        if let Some(entry) = map.get(request_id) {
            entry.tx.clone()
        } else {
            let (handle, tx) = SessionHandle::new();
            map.insert(request_id.to_string(), Arc::new(handle));
            tx
        }
    }

    /// 取出下行接收端（供 RunSSE / Run 响应体流使用）
    pub fn take_rx(
        &self,
        request_id: &str,
    ) -> mpsc::UnboundedReceiver<Result<Bytes, std::io::Error>> {
        let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
        self.clean_expired(&mut map);

        if let Some(entry) = map.get(request_id) {
            if let Some(rx) = entry.rx.lock().unwrap_or_else(|e| e.into_inner()).take() {
                return rx;
            }
        }

        let (handle, _tx) = SessionHandle::new();
        let rx = handle
            .rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap();
        map.insert(request_id.to_string(), Arc::new(handle));
        rx
    }

    /// 注册会话别名（将 conversation_id 映射至同一 SessionHandle，并持久化 request_id -> conversation_id 索引）
    pub fn register_aliases(&self, request_id: &str, conv_id: Option<&str>) {
        if let Some(cid) = conv_id.map(str::trim).filter(|s| !s.is_empty()) {
            if cid != request_id {
                {
                    let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(handle) = map.get(request_id).cloned() {
                        map.insert(cid.to_string(), handle);
                    }
                }
                if !request_id.trim().is_empty() {
                    let mut aliases = self
                        .alias_to_conversation
                        .write()
                        .unwrap_or_else(|e| e.into_inner());
                    if aliases.len() >= MAX_CUSTOM_CONVERSATION_RECORDS * 2
                        && !aliases.contains_key(request_id)
                    {
                        aliases.clear();
                    }
                    aliases.insert(request_id.to_string(), cid.to_string());
                }
            }
        }
    }

    /// 记录自定义模型路由的 `conversation_id` 与模型名（供后续无模型字段的 `ConversationAction` 识别归属）
    pub fn record_custom_conversation(
        &self,
        conv_id: Option<&str>,
        request_id: Option<&str>,
        model_id: &str,
    ) {
        let clean_cid = conv_id.map(str::trim).filter(|s| !s.is_empty());
        let clean_rid = request_id.map(str::trim).filter(|s| !s.is_empty());
        if let (Some(rid), Some(cid)) = (clean_rid, clean_cid) {
            let mut aliases = self
                .alias_to_conversation
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if aliases.len() >= MAX_CUSTOM_CONVERSATION_RECORDS * 2 && !aliases.contains_key(rid) {
                aliases.clear();
            }
            aliases.insert(rid.to_string(), cid.to_string());
        }

        let primary_key = match clean_cid.or(clean_rid) {
            Some(k) => k,
            None => return,
        };

        let mut map = self
            .custom_conversations
            .write()
            .unwrap_or_else(|e| e.into_inner());
        Self::evict_custom_conversations(&mut map, primary_key);

        let now = Instant::now();
        let entry = map
            .entry(primary_key.to_string())
            .or_insert_with(|| CustomConversationMeta {
                conversation_id: clean_cid.map(str::to_string),
                model_id: model_id.trim().to_string(),
                tool_results: VecDeque::new(),
                updated_at: now,
            });
        entry.updated_at = now;
        if clean_cid.is_some() {
            entry.conversation_id = clean_cid.map(str::to_string);
        }
        if !model_id.trim().is_empty() {
            entry.model_id = model_id.trim().to_string();
        }
    }

    /// 按 `conversation_id` 或 `request_id` 查询自定义模型名
    pub fn lookup_custom_model(&self, key: &str) -> Option<String> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return None;
        }
        let resolved_cid = self
            .alias_to_conversation
            .read()
            .ok()
            .and_then(|a| a.get(trimmed).cloned());

        let map = self
            .custom_conversations
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(meta) = map.get(trimmed) {
            if meta.updated_at.elapsed() < HISTORY_TTL {
                return Some(meta.model_id.clone());
            }
        }
        if let Some(ref cid) = resolved_cid {
            if let Some(meta) = map.get(cid) {
                if meta.updated_at.elapsed() < HISTORY_TTL {
                    return Some(meta.model_id.clone());
                }
            }
        }
        None
    }

    /// 按 `request_id` 查找绑定的 `conversation_id`
    pub fn lookup_conversation_id(&self, key: &str) -> Option<String> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(cid) = self
            .alias_to_conversation
            .read()
            .ok()
            .and_then(|a| a.get(trimmed).cloned())
        {
            return Some(cid);
        }
        self.custom_conversations
            .read()
            .ok()
            .and_then(|m| m.get(trimmed).and_then(|meta| meta.conversation_id.clone()))
    }

    /// 持久化会话内执行完毕的 `ToolResult`（有界保留最近 128 条）
    pub fn record_tool_result(
        &self,
        conv_id: Option<&str>,
        request_id: Option<&str>,
        result: ToolResult,
    ) {
        if result.tool_call_id.trim().is_empty() {
            return;
        }
        let clean_cid = conv_id.map(str::trim).filter(|s| !s.is_empty());
        let clean_rid = request_id.map(str::trim).filter(|s| !s.is_empty());
        let Some(primary_key) = clean_cid.or(clean_rid) else {
            return;
        };

        let mut map = self
            .custom_conversations
            .write()
            .unwrap_or_else(|e| e.into_inner());
        Self::evict_custom_conversations(&mut map, primary_key);

        let now = Instant::now();
        let entry = map
            .entry(primary_key.to_string())
            .or_insert_with(|| CustomConversationMeta {
                conversation_id: clean_cid.map(str::to_string),
                model_id: String::new(),
                tool_results: VecDeque::new(),
                updated_at: now,
            });
        entry.updated_at = now;
        entry
            .tool_results
            .retain(|existing| existing.tool_call_id != result.tool_call_id);
        while entry.tool_results.len() >= MAX_SESSION_TOOL_RESULTS {
            entry.tool_results.pop_front();
        }
        entry.tool_results.push_back(result);
    }

    /// 按 `conversation_id` 与 `tool_call_id` 检索真实工具执行输出
    pub fn lookup_tool_result(
        &self,
        conv_id: Option<&str>,
        tool_call_id: &str,
    ) -> Option<ToolResult> {
        let tc_id = tool_call_id.trim();
        if tc_id.is_empty() {
            return None;
        }
        let resolved_alias = conv_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|cid| self.lookup_conversation_id(cid));

        let map = self
            .custom_conversations
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(cid) = conv_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(meta) = map.get(cid) {
                if let Some(found) = meta
                    .tool_results
                    .iter()
                    .rev()
                    .find(|tr| tr.tool_call_id == tc_id)
                {
                    return Some(found.clone());
                }
            }
            if let Some(ref alias_cid) = resolved_alias {
                if let Some(meta) = map.get(alias_cid) {
                    if let Some(found) = meta
                        .tool_results
                        .iter()
                        .rev()
                        .find(|tr| tr.tool_call_id == tc_id)
                    {
                        return Some(found.clone());
                    }
                }
            }
            return None;
        }
        for meta in map.values() {
            if meta.updated_at.elapsed() < HISTORY_TTL {
                if let Some(found) = meta
                    .tool_results
                    .iter()
                    .rev()
                    .find(|tr| tr.tool_call_id == tc_id)
                {
                    return Some(found.clone());
                }
            }
        }
        None
    }

    /// 取消指定会话并在有工具正在运行时立即下发 `ExecServerAbort`
    pub fn cancel_session(&self, request_id: Option<&str>, conv_id: Option<&str>) -> bool {
        let mut handles: Vec<Arc<SessionHandle>> = Vec::new();
        let resolved_cid = conv_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| request_id.and_then(|rid| self.lookup_conversation_id(rid)));

        {
            let map = self.sessions.read().unwrap_or_else(|e| e.into_inner());
            if let Some(rid) = request_id.map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(h) = map.get(rid) {
                    handles.push(h.clone());
                }
            }
            if let Some(ref cid) = resolved_cid {
                if let Some(h) = map.get(cid) {
                    if !handles.iter().any(|existing| Arc::ptr_eq(existing, h)) {
                        handles.push(h.clone());
                    }
                }
            }
        }

        let mut cancelled_any = false;
        for h in handles {
            let aborted_exec = h.cancel_and_abort();
            info!(
                aborted_exec = ?aborted_exec,
                "已触发 Agent 会话取消信号"
            );
            cancelled_any = true;
        }
        cancelled_any
    }

    fn evict_custom_conversations(
        map: &mut HashMap<String, CustomConversationMeta>,
        keep_key: &str,
    ) {
        map.retain(|_, v| v.updated_at.elapsed() < HISTORY_TTL);
        while map.len() >= MAX_CUSTOM_CONVERSATION_RECORDS && !map.contains_key(keep_key) {
            let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| v.updated_at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            map.remove(&oldest);
        }
    }

    /// 取出客户端执行返回通道的接收端
    pub fn take_exec_rx(
        &self,
        request_id: &str,
        conv_id: Option<&str>,
    ) -> mpsc::UnboundedReceiver<agent::ExecClientMessage> {
        let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
        self.clean_expired(&mut map);

        let handle = if let Some(h) = map.get(request_id) {
            h.clone()
        } else if let Some(cid) = conv_id.and_then(|c| map.get(c)) {
            cid.clone()
        } else {
            let (h, _tx) = SessionHandle::new();
            let arc_h = Arc::new(h);
            map.insert(request_id.to_string(), arc_h.clone());
            if let Some(cid) = conv_id {
                if !cid.trim().is_empty() {
                    map.insert(cid.to_string(), arc_h.clone());
                }
            }
            arc_h
        };

        let rx_opt = handle
            .exec_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(rx) = rx_opt {
            rx
        } else {
            let (_, rx) = mpsc::unbounded_channel();
            rx
        }
    }

    /// 取出客户端交互响应通道的接收端
    pub fn take_interaction_rx(
        &self,
        request_id: &str,
        conv_id: Option<&str>,
    ) -> mpsc::UnboundedReceiver<agent::InteractionResponse> {
        let mut map = self.sessions.write().unwrap_or_else(|e| e.into_inner());
        self.clean_expired(&mut map);

        let handle = if let Some(h) = map.get(request_id) {
            h.clone()
        } else if let Some(cid) = conv_id.and_then(|c| map.get(c)) {
            cid.clone()
        } else {
            let (h, _tx) = SessionHandle::new();
            let arc_h = Arc::new(h);
            map.insert(request_id.to_string(), arc_h.clone());
            if let Some(cid) = conv_id {
                if !cid.trim().is_empty() {
                    map.insert(cid.to_string(), arc_h.clone());
                }
            }
            arc_h
        };

        let rx_opt = handle
            .interaction_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(rx) = rx_opt {
            rx
        } else {
            let (_, rx) = mpsc::unbounded_channel();
            rx
        }
    }

    /// 向对应会话分发客户端执行结果
    pub fn dispatch_exec(&self, key: &str, msg: agent::ExecClientMessage) {
        let map = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = map.get(key) {
            let _ = handle.exec_tx.send(msg);
        } else {
            debug!(key = %key, "未找到目标会话投递 ExecClientMessage");
        }
    }

    /// 向对应会话分发交互式卡片响应
    pub fn dispatch_interaction(&self, key: &str, resp: agent::InteractionResponse) {
        let map = self.sessions.read().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = map.get(key) {
            let _ = handle.interaction_tx.send(resp);
        } else {
            debug!(key = %key, "未找到目标会话投递 InteractionResponse");
        }
    }

    /// 会话完成清理
    pub fn remove(&self, request_id: &str, conv_id: Option<&str>) {
        if let Ok(mut map) = self.sessions.write() {
            map.remove(request_id);
            if let Some(cid) = conv_id {
                map.remove(cid);
            }
        }
    }

    /// 定期清理超过 15 分钟的废弃会话
    fn clean_expired(&self, map: &mut HashMap<String, Arc<SessionHandle>>) {
        if map.len() > 100 {
            let now = Instant::now();
            map.retain(|_, entry| now.duration_since(entry.created_at).as_secs() < 900);
        }
    }
}

/// 全局单例会话中心
pub static GLOBAL_SESSIONS: LazyLock<AgentSessionRegistry> =
    LazyLock::new(AgentSessionRegistry::new);

/// 子代理会话存储结构（同时持久化 LLM 消息流与前端展示轨迹）
#[derive(Clone, Default)]
pub struct SubagentSession {
    pub messages: Vec<Message>,
    pub conversation_steps: Vec<agent::ConversationStep>,
    /// 最近一次写入的时刻，按它淘汰。
    pub touched: Option<Instant>,
}

/// 内存里最多留这么多段对话 / 子代理会话，再多就丢最久没碰的。
const MAX_CACHED_CONVERSATIONS: usize = 64;
/// 一天没再碰过的对话就不留了。
const HISTORY_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// 全局子代理会话状态池（支持同一子代理多轮追问与上下文追加）
pub static SUBAGENT_SESSIONS: LazyLock<std::sync::RwLock<HashMap<String, SubagentSession>>> =
    LazyLock::new(|| std::sync::RwLock::new(HashMap::new()));

/// Composer 会话持久历史记录（按 conversation_id 隔离，保障多轮问答上下文完整性）
#[derive(Clone, Debug)]
pub struct ComposerConversationRecord {
    pub last_updated: Instant,
    pub messages: Vec<Message>,
    pub last_subagent_id: Option<String>,
}

pub static COMPOSER_CONVERSATION_HISTORY: LazyLock<
    std::sync::RwLock<HashMap<String, ComposerConversationRecord>>,
> = LazyLock::new(|| std::sync::RwLock::new(HashMap::new()));

// ============================================================================
// 编码与信封构造工具
// ============================================================================

/// 十六进制字符转字节数组
pub fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return Err("odd hex length".to_string());
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16)
                .map_err(|e| format!("invalid hex char at {i}: {e}"))
        })
        .collect()
}

/// 将 AgentServerMessage 封装为 Connect-RPC 二进制信封帧 (5 字节头部 + Protobuf)
pub fn encode_agent_server_message(msg: &agent::AgentServerMessage) -> Bytes {
    let payload = msg.encode_to_vec();
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(0); // 数据帧标记
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    Bytes::from(out)
}

/// 构造 Connect 协议正常流结束帧
pub fn encode_end_stream() -> Bytes {
    let payload = b"{}";
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(CONNECT_END_STREAM_FLAG);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    Bytes::from(out)
}

/// 构造 Connect 协议流式错误帧
pub fn encode_error_end_stream(code: &str, message: &str) -> Bytes {
    let json = serde_json::json!({
        "error": {
            "code": code,
            "message": message,
        }
    });
    let payload = serde_json::to_vec(&json).unwrap_or_else(|_| b"{}".to_vec());
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(CONNECT_END_STREAM_FLAG);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&payload);
    Bytes::from(out)
}

/// 构造包装有 InteractionUpdate 的 AgentServerMessage
pub fn wrap_interaction(msg: agent::interaction_update::Message) -> agent::AgentServerMessage {
    agent::AgentServerMessage {
        ttft_breakdown: None,
        message: Some(agent::agent_server_message::Message::InteractionUpdate(
            agent::InteractionUpdate { message: Some(msg) },
        )),
    }
}

/// 构造包装有 ExecServerMessage 的 AgentServerMessage（用于触发 Cursor 本地 ClientExecController）
pub fn wrap_exec_server_message(msg: agent::ExecServerMessage) -> agent::AgentServerMessage {
    agent::AgentServerMessage {
        ttft_breakdown: None,
        message: Some(agent::agent_server_message::Message::ExecServerMessage(msg)),
    }
}

/// 构造 `ExecServerAbort` 控制消息（当用户点击 Stop 触发 `CancelAction` 时立即终止客户端正在运行的工具）
pub fn build_exec_server_abort(exec_id: u32) -> agent::AgentServerMessage {
    agent::AgentServerMessage {
        ttft_breakdown: None,
        message: Some(
            agent::agent_server_message::Message::ExecServerControlMessage(
                agent::ExecServerControlMessage {
                    message: Some(agent::exec_server_control_message::Message::Abort(
                        agent::ExecServerAbort { id: exec_id },
                    )),
                },
            ),
        ),
    }
}

fn is_cancel_conversation_action(action: &agent::ConversationAction) -> bool {
    matches!(
        action.action,
        Some(agent::conversation_action::Action::CancelAction(_))
            | Some(agent::conversation_action::Action::CancelSubagentAction(_))
    )
}

/// 构造包装有 InteractionQuery 的 AgentServerMessage（用于 AskQuestion 弹窗等）
pub fn wrap_interaction_query(query: agent::InteractionQuery) -> agent::AgentServerMessage {
    agent::AgentServerMessage {
        ttft_breakdown: None,
        message: Some(agent::agent_server_message::Message::InteractionQuery(
            query,
        )),
    }
}

/// 构造工具开始执行帧 (ToolCallStartedUpdate)
pub fn build_tool_call_started(
    call_id: &str,
    model_call_id: &str,
    tool_call: agent::ToolCall,
) -> agent::AgentServerMessage {
    wrap_interaction(agent::interaction_update::Message::ToolCallStarted(
        agent::ToolCallStartedUpdate {
            call_id: call_id.to_string(),
            tool_call: Some(tool_call),
            model_call_id: model_call_id.to_string(),
        },
    ))
}

/// 构造工具完成执行帧 (ToolCallCompletedUpdate)
pub fn build_tool_call_completed(
    call_id: &str,
    model_call_id: &str,
    tool_call: agent::ToolCall,
) -> agent::AgentServerMessage {
    wrap_interaction(agent::interaction_update::Message::ToolCallCompleted(
        agent::ToolCallCompletedUpdate {
            call_id: call_id.to_string(),
            tool_call: Some(tool_call),
            model_call_id: model_call_id.to_string(),
        },
    ))
}

/// 安全截断长输出文本，确保不超过上限并对齐 UTF-8 字符边界
pub fn truncate_output(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        text.to_string()
    } else {
        let mut split_idx = max_bytes;
        while split_idx > 0 && !text.is_char_boundary(split_idx) {
            split_idx -= 1;
        }
        format!(
            "{}\n... [output truncated: exceeded {}KB limit] ...",
            &text[..split_idx],
            max_bytes / 1024
        )
    }
}

/// 构造文本增量帧
pub fn build_text_delta(text: String) -> agent::AgentServerMessage {
    wrap_interaction(agent::interaction_update::Message::TextDelta(
        agent::TextDeltaUpdate {
            text,
            is_server_notice: false,
        },
    ))
}

/// 构造思考过程增量帧
pub fn build_thinking_delta(text: String) -> agent::AgentServerMessage {
    wrap_interaction(agent::interaction_update::Message::ThinkingDelta(
        agent::ThinkingDeltaUpdate {
            text,
            thinking_style: Some(0), // Default thinking style
        },
    ))
}

/// 构造思考完成帧
pub fn build_thinking_completed(duration_ms: i32) -> agent::AgentServerMessage {
    wrap_interaction(agent::interaction_update::Message::ThinkingCompleted(
        agent::ThinkingCompletedUpdate {
            thinking_duration_ms: duration_ms.max(1),
        },
    ))
}

/// 构造回合完成帧（携带 Token 消耗统计）
pub fn build_turn_ended(usage: Option<&crate::normalized::Usage>) -> agent::AgentServerMessage {
    wrap_interaction(agent::interaction_update::Message::TurnEnded(
        agent::TurnEndedUpdate {
            input_tokens: usage.map(|u| u.input_tokens as i64),
            output_tokens: usage.map(|u| u.output_tokens as i64),
            cache_read_tokens: usage.map(|u| u.cache_read_tokens as i64),
            cache_write_tokens: usage.map(|u| u.cache_write_tokens as i64),
            reasoning_tokens: usage.map(|u| u.reasoning_tokens as i64),
        },
    ))
}

/// 构造心跳响应帧
pub fn build_heartbeat() -> agent::AgentServerMessage {
    wrap_interaction(agent::interaction_update::Message::Heartbeat(
        agent::HeartbeatUpdate {},
    ))
}

/// 自动检测并解压 Gzip 压缩数据（Connect-RPC 启用 sendCompression 时为 Gzip）
pub fn decompress_if_needed(data: &[u8]) -> Vec<u8> {
    if data.len() >= 2 && data[0] == 0x1f && data[1] == 0x8b {
        let mut decoder = flate2::read::GzDecoder::new(data);
        let mut decompressed = Vec::new();
        if decoder.read_to_end(&mut decompressed).is_ok() {
            return decompressed;
        }
    }
    data.to_vec()
}

/// 解析 Connect Unary / Stream 帧载荷（自动处理 Gzip 解压并剥离 5 字节信封头）
pub fn extract_connect_payload(body: &[u8]) -> Vec<u8> {
    // 1. 如果整个 body 是 Gzip 压缩的，先解压
    let uncompressed = decompress_if_needed(body);
    let slice = uncompressed.as_slice();

    // 2. 检查 5 字节 Connect envelope 头部
    if slice.len() >= 5 {
        let flags = slice[0];
        let length = u32::from_be_bytes([slice[1], slice[2], slice[3], slice[4]]) as usize;
        if flags & CONNECT_END_STREAM_FLAG == 0 && length > 0 && slice.len() >= 5 + length {
            let frame_payload = &slice[5..5 + length];
            return decompress_if_needed(frame_payload);
        }
    }

    uncompressed
}

// ============================================================================
// RunSSE 处理器
// ============================================================================

/// 检测请求头是否表明借用方 Cursor IDE 运行在 Windows 上（避免 Linux `aetherhubd` 下发 POSIX `find` 命令到 Windows 客户端）。
pub fn header_indicates_windows_client(headers: &HeaderMap) -> bool {
    if let Some(os) = headers
        .get("x-cursor-client-os")
        .and_then(|v| v.to_str().ok())
    {
        if os.to_ascii_lowercase().contains("win") {
            return true;
        }
    }
    if let Some(ua) = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
    {
        if ua.to_ascii_lowercase().contains("windows") {
            return true;
        }
    }
    false
}

/// 处理 `agent.v1.AgentService/RunSSE` 请求。
///
/// Cursor IDE 发起长连接请求，建立下行推流通道。
pub async fn handle_run_sse(
    _state: State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let payload = extract_connect_payload(&body);

    // 解析 BidiRequestId
    let request_id = match agent::BidiRequestId::decode(payload.as_slice())
        .or_else(|_| agent::BidiRequestId::decode(&body[..]))
    {
        Ok(req) if !req.request_id.trim().is_empty() => req.request_id,
        _ => {
            // 备用：从请求头获取
            headers
                .get("x-request-id")
                .or_else(|| headers.get("x-cursor-request-id"))
                .and_then(|h| h.to_str().ok())
                .unwrap_or("")
                .to_string()
        }
    };

    if request_id.is_empty() {
        warn!("RunSSE 请求未包含有效的 request_id");
        return (
            StatusCode::BAD_REQUEST,
            [("content-type", "text/plain")],
            "request_id is required",
        )
            .into_response();
    }

    info!(request_id = %request_id, "建立 Cursor Agent RunSSE 下行事件流");
    debug!("RunSSE connected: request_id={request_id}");

    let ct = headers
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let accept = headers
        .get("accept")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    let resp_ct = if ct.contains("application/connect+proto")
        || ct.contains("application/proto")
        || accept.contains("application/connect+proto")
    {
        "application/connect+proto"
    } else {
        "text/event-stream"
    };

    let _tx = GLOBAL_SESSIONS.get_or_create_tx(&request_id);

    let rx = GLOBAL_SESSIONS.take_rx(&request_id);
    let body_stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", resp_ct)
        .header("cache-control", "no-cache")
        .header("connect-protocol-version", "1")
        .header("access-control-allow-origin", "*")
        .header(
            "access-control-expose-headers",
            "connect-protocol-version, content-type",
        )
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// 处理直接以 Connect-RPC 运行流发起的 `agent.v1.AgentService/Run` 请求。
///
/// 接收双向 HTTP/2 上行流与 AgentRunRequest，启动模型多步 Agentic 循环并返回下行推流响应。
pub async fn handle_agent_run_direct<S>(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    run_req: agent::AgentRunRequest,
    inbound_stream: S,
) -> Response
where
    S: tokio_stream::Stream<Item = Result<Bytes, axum::Error>> + Send + Unpin + 'static,
{
    handle_agent_run_direct_for(
        State(gw),
        AuthPrincipal::Anonymous,
        headers,
        run_req,
        inbound_stream,
    )
    .await
}

pub async fn handle_agent_run_direct_for<S>(
    State(gw): State<Arc<Gateway>>,
    principal: AuthPrincipal,
    headers: HeaderMap,
    run_req: agent::AgentRunRequest,
    mut inbound_stream: S,
) -> Response
where
    S: tokio_stream::Stream<Item = Result<Bytes, axum::Error>> + Send + Unpin + 'static,
{
    // 没有请求号就现编一个独一无二的。共用一个固定键的话，同时跑的两轮会抢同一个会话：
    // 执行结果送错轮，一轮收尾时还会把另一轮的会话删掉。
    let request_id = headers
        .get("x-request-id")
        .or_else(|| headers.get("x-cursor-request-id"))
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("direct-{}", uuid::Uuid::new_v4().simple()));

    let conv_id = run_req.conversation_id.clone();
    let header_win = header_indicates_windows_client(&headers);

    info!(
        request_id = %request_id,
        conversation_id = ?conv_id,
        "直接流式触发 AgentRunRequest 推理执行与双向通道监听"
    );

    // 先在 GLOBAL_SESSIONS 中创建 request_id 会话槽，再注册 conversation_id 别名（确保别名指向真实 SessionHandle！）
    let tx = GLOBAL_SESSIONS.get_or_create_tx(&request_id);
    GLOBAL_SESSIONS.register_aliases(&request_id, conv_id.as_deref());
    let rx = GLOBAL_SESSIONS.take_rx(&request_id);

    if let Some(raw_model) = run_req
        .requested_model
        .as_ref()
        .map(|m| m.model_id.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            run_req
                .model_details
                .as_ref()
                .map(|m| m.model_id.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            run_req
                .dev_raw_model_slug
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        })
    {
        GLOBAL_SESSIONS.record_custom_conversation(
            conv_id.as_deref(),
            Some(&request_id),
            raw_model,
        );
    }

    // 若首包就是 CancelAction，直接向对应活跃会话广播取消与 ExecServerAbort，不启动新的 LLM 轮次
    if run_req
        .action
        .as_ref()
        .is_some_and(is_cancel_conversation_action)
    {
        let _ = GLOBAL_SESSIONS.cancel_session(Some(&request_id), conv_id.as_deref());
        let _ = tx.send(Ok(encode_agent_server_message(&build_turn_ended(None))));
        let _ = tx.send(Ok(encode_end_stream()));
        GLOBAL_SESSIONS.remove(&request_id, None);
        let body_stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/connect+proto")
            .header("connect-protocol-version", "1")
            .header("access-control-allow-origin", "*")
            .header(
                "access-control-expose-headers",
                "connect-protocol-version, content-type",
            )
            .body(Body::from_stream(body_stream))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    // 启动 HTTP/2 入站上行流监听（接收客户端下发的 ExecClientMessage、InteractionResponse 与 CancelAction）
    let req_id_clone = request_id.clone();
    let conv_id_clone = conv_id.clone();
    tokio::spawn(async move {
        use tokio_stream::StreamExt;
        let mut decoder = crate::connect::EnvelopeDecoder::default();
        while let Some(chunk_res) = inbound_stream.next().await {
            match chunk_res {
                Ok(chunk) => {
                    decoder.push(&chunk);
                    while let Ok(Some(env)) = decoder.next_envelope() {
                        if env.flags & CONNECT_END_STREAM_FLAG != 0 {
                            return;
                        }
                        let decompressed = decompress_if_needed(&env.data);
                        let client_msg_opt =
                            agent::AgentClientMessage::decode(decompressed.as_slice())
                                .or_else(|_| agent::AgentClientMessage::decode(&env.data[..]));
                        if let Ok(client_msg) = client_msg_opt {
                            if let Some(msg) = client_msg.message {
                                match msg {
                                    agent::agent_client_message::Message::ExecClientMessage(
                                        exec,
                                    ) => {
                                        info!(
                                            exec_id = exec.id,
                                            "收到 Inbound Stream 的 ExecClientMessage"
                                        );
                                        GLOBAL_SESSIONS.dispatch_exec(&req_id_clone, exec.clone());
                                        if let Some(ref cid) = conv_id_clone {
                                            GLOBAL_SESSIONS.dispatch_exec(cid, exec);
                                        }
                                    }
                                    agent::agent_client_message::Message::InteractionResponse(
                                        resp,
                                    ) => {
                                        info!(
                                            resp_id = resp.id,
                                            "收到 Inbound Stream 的 InteractionResponse"
                                        );
                                        GLOBAL_SESSIONS
                                            .dispatch_interaction(&req_id_clone, resp.clone());
                                        if let Some(ref cid) = conv_id_clone {
                                            GLOBAL_SESSIONS.dispatch_interaction(cid, resp);
                                        }
                                    }
                                    agent::agent_client_message::Message::ConversationAction(
                                        act,
                                    ) => {
                                        if is_cancel_conversation_action(&act) {
                                            info!(
                                                request_id = %req_id_clone,
                                                "收到 Inbound Stream 的 CancelAction，取消当前会话并下发 ExecServerAbort"
                                            );
                                            GLOBAL_SESSIONS.cancel_session(
                                                Some(&req_id_clone),
                                                conv_id_clone.as_deref(),
                                            );
                                        }
                                    }
                                    agent::agent_client_message::Message::ClientHeartbeat(_) => {
                                        debug!("收到 Inbound Stream 客户端心跳");
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    debug!(error = %e, "Inbound stream 终止");
                    break;
                }
            }
        }
    });

    tokio::spawn(drive_agent_turn(
        gw, principal, header_win, request_id, run_req, tx,
    ));

    let body_stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "application/connect+proto")
        .header("connect-protocol-version", "1")
        .header("access-control-allow-origin", "*")
        .header(
            "access-control-expose-headers",
            "connect-protocol-version, content-type",
        )
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// 简易包装，供单向调用或测试使用
pub async fn handle_agent_run_direct_simple(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    run_req: agent::AgentRunRequest,
) -> Response {
    handle_agent_run_direct(State(gw), headers, run_req, tokio_stream::empty()).await
}

/// 处理 `agent.v1.AgentService` 的一元元数据请求（如 UpdateConversationMetadata、NameAgent 等），
/// 返回即时成功的 Protobuf 响应，规避官方 502 / 鉴权失败重试导致的 Composer 规划卡死。
pub fn handle_agent_unary_metadata(subpath: &str, headers: &HeaderMap) -> Response {
    debug!(subpath = %subpath, "本地响应 AgentService 一元元数据 RPC");

    let ct = headers
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");

    let (content_type, body_bytes) = if ct.contains("application/connect+proto") {
        // Connect-RPC framed stream envelope:
        // 1. Data frame: flag 0, len 0
        // 2. End-of-stream frame: flag 2, len 2, "{}"
        let mut buf = Vec::with_capacity(12);
        buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00]);
        buf.push(CONNECT_END_STREAM_FLAG);
        buf.extend_from_slice(&(2u32).to_be_bytes());
        buf.extend_from_slice(b"{}");
        ("application/connect+proto", buf)
    } else if ct.contains("application/json") {
        ("application/json", b"{}".to_vec())
    } else {
        // Standard Connect-RPC unary Protobuf: raw empty protobuf message is 0 bytes!
        ("application/proto", Vec::new())
    };

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        .header("connect-protocol-version", "1")
        .header("access-control-allow-origin", "*")
        .header(
            "access-control-expose-headers",
            "connect-protocol-version, content-type",
        )
        .body(Body::from(body_bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// ============================================================================
// BidiAppend 处理器与驱动引擎
// ============================================================================

/// 处理 `aiserver.v1.BidiService/BidiAppend` 请求。
///
/// 接收客户端追加的指令与载荷（如 AgentRunRequest、ExecClientMessage），驱动模型流并推入会话管道。
pub async fn handle_bidi_append(
    State(gw): State<Arc<Gateway>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_bidi_append_for(State(gw), AuthPrincipal::Anonymous, headers, body).await
}

pub async fn handle_bidi_append_for(
    State(gw): State<Arc<Gateway>>,
    principal: AuthPrincipal,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let payload = extract_connect_payload(&body);
    let append_req = match ai::BidiAppendRequest::decode(payload.as_slice())
        .or_else(|_| ai::BidiAppendRequest::decode(&body[..]))
    {
        Ok(req) => req,
        Err(err) => {
            warn!(error = %err, "解析 BidiAppendRequest 失败");
            return (
                StatusCode::BAD_REQUEST,
                [("content-type", "text/plain")],
                format!("invalid BidiAppendRequest: {err}"),
            )
                .into_response();
        }
    };

    let request_id = match append_req.request_id.as_ref() {
        Some(id) if !id.request_id.trim().is_empty() => id.request_id.clone(),
        _ => {
            warn!("BidiAppendRequest 缺少 request_id");
            return (
                StatusCode::BAD_REQUEST,
                [("content-type", "text/plain")],
                "BidiAppend request_id is required",
            )
                .into_response();
        }
    };

    // 若该会话已被判定为官方底座代理模式（HTTP/1.1 RunSSE + BidiAppend 降级流），
    // 后续所有工具回执（ExecClientMessage）、交互响应与心跳必须直接透传至官方上游，绝不能陷在本地队列！
    if GLOBAL_SESSIONS
        .get_handle(&request_id)
        .is_some_and(|h| h.is_official_proxy.load(Ordering::SeqCst))
    {
        return super::native_relay::handle_native_relay_for(
            State(gw),
            principal,
            headers,
            body,
            "/aiserver.v1.BidiService/BidiAppend",
        )
        .await;
    }

    // 兼容 binary 与 hex 两种传输编码
    let client_msg_bytes = if !append_req.data_binary.is_empty() {
        append_req.data_binary
    } else if !append_req.data.is_empty() {
        match hex_decode(&append_req.data) {
            Ok(b) => b,
            Err(err) => {
                warn!(error = %err, "解码 BidiAppend hex 失败");
                return (
                    StatusCode::BAD_REQUEST,
                    [("content-type", "text/plain")],
                    format!("invalid hex: {err}"),
                )
                    .into_response();
            }
        }
    } else {
        return empty_bidi_append_response(&headers);
    };

    let client_msg =
        match agent::AgentClientMessage::decode(client_msg_bytes.as_slice()).or_else(|_| {
            agent::AgentClientMessage::decode(extract_connect_payload(&client_msg_bytes).as_slice())
        }) {
            Ok(msg) => msg,
            Err(err) => {
                warn!(
                    error = %err,
                    len = client_msg_bytes.len(),
                    "解析 AgentClientMessage Protobuf 失败"
                );
                return (
                    StatusCode::BAD_REQUEST,
                    [("content-type", "text/plain")],
                    format!("invalid AgentClientMessage: {err}"),
                )
                    .into_response();
            }
        };

    let had_existing_handle = GLOBAL_SESSIONS.get_handle(&request_id).is_some();
    let tx = GLOBAL_SESSIONS.get_or_create_tx(&request_id);
    let header_win = header_indicates_windows_client(&headers);
    debug!(
        "BidiAppend parsed: request_id={request_id}, bytes_len={}",
        client_msg_bytes.len()
    );

    let header_conv_id = headers
        .get("x-cursor-conversation-id")
        .or_else(|| headers.get("x-conversation-id"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let check_sub_key_turn_budget = |principal: &AuthPrincipal,
                                     tx: &mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
                                     req_id: &str|
     -> bool {
        if let Some(sk) = principal.sub_key() {
            if let Err(reason) = sk.check_quota() {
                let _ = tx.send(Ok(encode_error_end_stream(
                    "resource_exhausted",
                    reason.message(),
                )));
                GLOBAL_SESSIONS.remove(req_id, None);
                return false;
            }
            if let Err(reason) = sk.check_and_record_rpm(crate::ledger::now_ms()) {
                let _ = tx.send(Ok(encode_error_end_stream(
                    "resource_exhausted",
                    reason.message(),
                )));
                GLOBAL_SESSIONS.remove(req_id, None);
                return false;
            }
        }
        true
    };

    // 根据消息类型进行分发处理
    if let Some(msg) = client_msg.message {
        match msg {
            agent::agent_client_message::Message::ExecClientMessage(exec) => {
                info!(request_id = %request_id, exec_id = exec.id, "收到 BidiAppend 的 ExecClientMessage，投递至会话总线");
                GLOBAL_SESSIONS.dispatch_exec(&request_id, exec.clone());
                if let Some(ref cid) = header_conv_id {
                    GLOBAL_SESSIONS.dispatch_exec(cid, exec);
                }
            }
            agent::agent_client_message::Message::InteractionResponse(resp) => {
                info!(request_id = %request_id, resp_id = resp.id, "收到 BidiAppend 的 InteractionResponse，投递至会话总线");
                GLOBAL_SESSIONS.dispatch_interaction(&request_id, resp.clone());
                if let Some(ref cid) = header_conv_id {
                    GLOBAL_SESSIONS.dispatch_interaction(cid, resp);
                }
            }
            agent::agent_client_message::Message::RunRequest(mut run_req) => {
                let is_custom = super::router::resolve_custom_agent_run_routing_for(
                    &gw,
                    &principal,
                    &mut run_req,
                    &headers,
                    Some(&request_id),
                );
                if is_custom {
                    GLOBAL_SESSIONS
                        .register_aliases(&request_id, run_req.conversation_id.as_deref());
                    if run_req
                        .action
                        .as_ref()
                        .is_some_and(is_cancel_conversation_action)
                    {
                        info!(request_id = %request_id, "收到 RunRequest(CancelAction)，取消会话并下发 ExecServerAbort");
                        GLOBAL_SESSIONS
                            .cancel_session(Some(&request_id), run_req.conversation_id.as_deref());
                    } else if check_sub_key_turn_budget(&principal, &tx, &request_id) {
                        info!(
                            request_id = %request_id,
                            conversation_id = ?run_req.conversation_id,
                            "触发 AgentRunRequest 自定义模型推理执行"
                        );
                        tokio::spawn(drive_agent_turn(
                            gw,
                            principal,
                            header_win,
                            request_id.clone(),
                            run_req,
                            tx,
                        ));
                    }
                } else if check_sub_key_turn_budget(&principal, &tx, &request_id) {
                    info!(
                        request_id = %request_id,
                        "AgentRunRequest 为官方底座模型，出站中继至 Cursor 官方"
                    );
                    if let Some(h) = GLOBAL_SESSIONS.get_handle(&request_id) {
                        h.is_official_proxy.store(true, Ordering::SeqCst);
                    }
                    let gw_c = gw.clone();
                    let headers_c = headers.clone();
                    let body_c = body.clone();
                    tokio::spawn(async move {
                        forward_official_agent_turn(
                            gw_c, principal, request_id, headers_c, body_c, tx,
                        )
                        .await;
                    });
                }
            }
            agent::agent_client_message::Message::ConversationAction(action) => {
                if is_cancel_conversation_action(&action) {
                    let mut probe_req = agent::AgentRunRequest {
                        action: Some(action),
                        conversation_id: header_conv_id.clone(),
                        ..Default::default()
                    };
                    let is_custom = had_existing_handle
                        || super::router::resolve_custom_agent_run_routing_for(
                            &gw,
                            &principal,
                            &mut probe_req,
                            &headers,
                            Some(&request_id),
                        );
                    if is_custom {
                        info!(
                            request_id = %request_id,
                            conversation_id = ?probe_req.conversation_id,
                            "收到 BidiAppend CancelAction，取消自定义会话并下发 ExecServerAbort（不启动新轮次）"
                        );
                        GLOBAL_SESSIONS.cancel_session(
                            Some(&request_id),
                            probe_req.conversation_id.as_deref(),
                        );
                        if !had_existing_handle {
                            let _ =
                                tx.send(Ok(encode_agent_server_message(&build_turn_ended(None))));
                            let _ = tx.send(Ok(encode_end_stream()));
                            GLOBAL_SESSIONS.remove(&request_id, None);
                        }
                    } else {
                        let gw_c = gw.clone();
                        let headers_c = headers.clone();
                        let body_c = body.clone();
                        GLOBAL_SESSIONS.remove(&request_id, None);
                        tokio::spawn(async move {
                            let _ = super::native_relay::handle_native_relay_for(
                                State(gw_c),
                                principal,
                                headers_c,
                                body_c,
                                "/aiserver.v1.BidiService/BidiAppend",
                            )
                            .await;
                        });
                    }
                } else {
                    let mut run_req = agent::AgentRunRequest {
                        action: Some(action),
                        conversation_id: header_conv_id,
                        ..Default::default()
                    };
                    let is_custom = super::router::resolve_custom_agent_run_routing_for(
                        &gw,
                        &principal,
                        &mut run_req,
                        &headers,
                        Some(&request_id),
                    );
                    if is_custom {
                        GLOBAL_SESSIONS
                            .register_aliases(&request_id, run_req.conversation_id.as_deref());
                        if check_sub_key_turn_budget(&principal, &tx, &request_id) {
                            info!(
                                request_id = %request_id,
                                conversation_id = ?run_req.conversation_id,
                                model = ?run_req.dev_raw_model_slug,
                                "收到 ConversationAction，保留在自定义模型引擎执行"
                            );
                            tokio::spawn(drive_agent_turn(
                                gw,
                                principal,
                                header_win,
                                request_id.clone(),
                                run_req,
                                tx,
                            ));
                        }
                    } else if check_sub_key_turn_budget(&principal, &tx, &request_id) {
                        info!(
                            request_id = %request_id,
                            "ConversationAction 为官方底座模型，出站中继至 Cursor 官方"
                        );
                        if let Some(h) = GLOBAL_SESSIONS.get_handle(&request_id) {
                            h.is_official_proxy.store(true, Ordering::SeqCst);
                        }
                        let gw_c = gw.clone();
                        let headers_c = headers.clone();
                        let body_c = body.clone();
                        tokio::spawn(async move {
                            forward_official_agent_turn(
                                gw_c, principal, request_id, headers_c, body_c, tx,
                            )
                            .await;
                        });
                    }
                }
            }
            agent::agent_client_message::Message::ClientHeartbeat(_) => {
                debug!(request_id = %request_id, "响应客户端心跳");
                let hb_chunk = encode_agent_server_message(&build_heartbeat());
                let _ = tx.send(Ok(hb_chunk));
            }
            other => {
                debug!(
                    request_id = %request_id,
                    msg_type = ?std::mem::discriminant(&other),
                    "收到其他客户端消息"
                );
            }
        }
    }

    empty_bidi_append_response(&headers)
}

/// 转发 Cursor 官方底座模型的 Agent 会话（HTTP/1.1 `RunSSE + BidiAppend` 降级双通道并发桥接）
async fn forward_official_agent_turn(
    gw: Arc<Gateway>,
    principal: AuthPrincipal,
    request_id: String,
    headers: HeaderMap,
    body: Bytes,
    tx: mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
) {
    info!(request_id = %request_id, "开始执行官方底座模型 Agent 转发");
    let bidi_id = ai::BidiRequestId {
        request_id: request_id.clone(),
    };
    let payload = bidi_id.encode_to_vec();
    let mut sse_body = Vec::with_capacity(5 + payload.len());
    sse_body.push(0);
    sse_body.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    sse_body.extend_from_slice(&payload);

    let mut sse_headers = headers.clone();
    sse_headers.insert(
        "content-type",
        HeaderValue::from_static("application/connect+proto"),
    );
    sse_headers.insert("connect-protocol-version", HeaderValue::from_static("1"));
    if !sse_headers.contains_key("x-request-id") {
        if let Ok(hv) = HeaderValue::from_str(&request_id) {
            sse_headers.insert("x-request-id", hv);
        }
    }

    // 并发发起上游 RunSSE 下行订阅与首个 BidiAppend 上行推送，防止串行先发 BidiAppend 错过早到帧
    let sse_fut = super::native_relay::handle_native_relay_for(
        State(gw.clone()),
        principal.clone(),
        sse_headers,
        Bytes::from(sse_body),
        "/agent.v1.AgentService/RunSSE",
    );
    let append_fut = super::native_relay::handle_native_relay_for(
        State(gw),
        principal,
        headers,
        body,
        "/aiserver.v1.BidiService/BidiAppend",
    );
    let (sse_resp, _append_resp) = tokio::join!(sse_fut, append_fut);

    if sse_resp.status().is_success() {
        let mut stream = sse_resp.into_body().into_data_stream();
        use tokio_stream::StreamExt;
        while let Some(chunk_res) = stream.next().await {
            match chunk_res {
                Ok(chunk) => {
                    if tx.send(Ok(chunk)).is_err() {
                        break;
                    }
                }
                Err(err) => {
                    warn!(error = %err, "官方 RunSSE 流中继异常");
                    break;
                }
            }
        }
    } else {
        warn!(status = %sse_resp.status(), "官方 RunSSE 连接失败");
        let err_frame = encode_error_end_stream("unavailable", "无法连接到 Cursor 官方 Agent 服务");
        let _ = tx.send(Ok(err_frame));
    }
    GLOBAL_SESSIONS.remove(&request_id, None);
}

/// 构造标准的 BidiAppend Connect-RPC 响应。
fn empty_bidi_append_response(headers: &HeaderMap) -> Response {
    let ct = headers
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");

    let (content_type, body) = if ct.contains("application/json") {
        ("application/json", Body::from(b"{}".as_slice()))
    } else if ct.contains("application/connect+proto") {
        let mut out = Vec::with_capacity(12);
        out.push(0);
        out.extend_from_slice(&(0u32).to_be_bytes());
        out.push(CONNECT_END_STREAM_FLAG);
        out.extend_from_slice(&(2u32).to_be_bytes());
        out.extend_from_slice(b"{}");
        ("application/connect+proto", Body::from(out))
    } else {
        ("application/proto", Body::empty())
    };

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", content_type)
        .header("connect-protocol-version", "1")
        .header("access-control-allow-origin", "*")
        .header(
            "access-control-expose-headers",
            "connect-protocol-version, content-type",
        )
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// ============================================================================
// 工具集定义与执行驱动核心
// ============================================================================

/// 注入 Cursor Agent 的 9 个黄金内置与虚拟工具 Schema
pub fn default_cursor_agent_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "run_terminal_command".to_string(),
            description: "Run a shell/terminal command in the workspace. Use this to run git commands (e.g. git status, git diff), build scripts, tests, or inspection tools.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The command line string to execute in the workspace terminal"
                    },
                    "working_directory": {
                        "type": "string",
                        "description": "Directory path to execute the command in (relative or absolute, optional)"
                    },
                    "explanation": {
                        "type": "string",
                        "description": "Brief explanation of what the command does (optional)"
                    }
                },
                "required": ["command"]
            }),
            grammar: false,
            namespace: None,
        },
        ToolDef {
            name: "read_file".to_string(),
            description: "Read the content of a file in the workspace. Returns the file content or line range.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to read (relative to workspace or absolute)"
                    },
                    "start_line": {
                        "type": "integer",
                        "description": "Optional 1-based start line (inclusive)"
                    },
                    "end_line": {
                        "type": "integer",
                        "description": "Optional 1-based end line (inclusive)"
                    }
                },
                "required": ["path"]
            }),
            grammar: false,
            namespace: None,
        },
        ToolDef {
            name: "edit_file".to_string(),
            description: "Edit or create a file in the workspace. Provide `path` and either `content` (full new text) or `old_string` and `new_string` for targeted replacement.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to write or update"
                    },
                    "content": {
                        "type": "string",
                        "description": "Full file content to write (for new files or complete overwrites)"
                    },
                    "old_string": {
                        "type": "string",
                        "description": "Exact text in the existing file to be replaced. Must match exactly once; include surrounding lines if needed"
                    },
                    "new_string": {
                        "type": "string",
                        "description": "Replacement text for old_string"
                    }
                },
                "required": ["path"]
            }),
            grammar: false,
            namespace: None,
        },
        ToolDef {
            name: "list_dir".to_string(),
            description: "List directory contents (files and subdirectories) at the given path.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory path to inspect (defaults to current workspace directory)"
                    }
                },
                "required": ["path"]
            }),
            grammar: false,
            namespace: None,
        },
        ToolDef {
            name: "grep_search".to_string(),
            description: "Search for regex patterns or text across workspace files.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Text or regular expression pattern to search for"
                    },
                    "path": {
                        "type": "string",
                        "description": "Directory or file path to search within (optional)"
                    },
                    "glob": {
                        "type": "string",
                        "description": "File glob filter, e.g. '*.rs' or '*.ts' (optional)"
                    }
                },
                "required": ["pattern"]
            }),
            grammar: false,
            namespace: None,
        },
        ToolDef {
            name: "file_search".to_string(),
            description: "Find files matching a glob pattern or file name across the workspace.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Filename or glob pattern to search for (e.g. '*.tsx' or 'router')"
                    },
                    "path": {
                        "type": "string",
                        "description": "Subdirectory to restrict search to (optional)"
                    }
                },
                "required": ["query"]
            }),
            grammar: false,
            namespace: None,
        },
        ToolDef {
            name: "delete_file".to_string(),
            description: "Delete a file from the workspace.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to the file to delete"
                    }
                },
                "required": ["path"]
            }),
            grammar: false,
            namespace: None,
        },
        ToolDef {
            name: "ask_question".to_string(),
            description: "Ask the user a clarifying question when requirements are ambiguous or decisions need user choice. Displays an interactive options card in Composer.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "The question to present to the user"
                    },
                    "options": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Selectable options or choices for the user"
                    }
                },
                "required": ["question", "options"]
            }),
            grammar: false,
            namespace: None,
        },
        ToolDef {
            name: "update_plan".to_string(),
            description: "Create or update the step-by-step implementation plan displayed in Composer UI.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "plan": {
                        "type": "string",
                        "description": "Summary of the overall plan"
                    },
                    "steps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Individual checklist items or milestone steps"
                    }
                },
                "required": ["plan"]
            }),
            grammar: false,
            namespace: None,
        },
        ToolDef {
            name: "read_lints".to_string(),
            description: "Read IDE linter, compiler, and typechecker diagnostics (errors and warnings) for specific file paths or directories.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "File or directory paths to inspect for diagnostics (omit or pass ['.'] for workspace diagnostics)"
                    }
                }
            }),
            grammar: false,
            namespace: None,
        },
        ToolDef {
            name: "task".to_string(),
            description: "Launch or resume an autonomous subagent task to complete a self-contained objective in the background. To continue an existing subagent, specify `resume` with the subagent's agent_id.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "description": {
                        "type": "string",
                        "description": "Brief 2-5 word summary of the subagent task"
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Detailed instructions and objectives for the subagent"
                    },
                    "resume": {
                        "type": "string",
                        "description": "Optional agent_id of an existing subagent to resume and follow up"
                    }
                },
                "required": ["description", "prompt"]
            }),
            grammar: false,
            namespace: None,
        },
    ]
}

/// 编辑前先读文件用的那次执行，id 和工具调用本身的执行分开（同一个计数器，高位置 1）。
const READ_FOR_EDIT_BIT: u32 = 1 << 30;
/// 子代理里的工具执行另占一段 id，不和主代理的撞。
const SUBAGENT_EXEC_BIT: u32 = 1 << 29;
/// 子代理只读、只搜：改文件、跑命令留给主代理（用户看得见、Cursor 管得着的那一路）。
const SUBAGENT_TOOLS: &[&str] = &[
    "read_file",
    "list_dir",
    "grep_search",
    "file_search",
    "read_lints",
];

/// 命令输出：有 Cursor 拼好的交错输出就用它（顺序和终端里一致），否则 stdout 接 stderr。
fn shell_output_text(interleaved: Option<&str>, stdout: &str, stderr: &str) -> String {
    if let Some(all) = interleaved.filter(|s| !s.trim().is_empty()) {
        return all.to_string();
    }
    match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => format!("{stdout}\n{stderr}"),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (true, true) => String::new(),
    }
}

/// 单引号包起来给 POSIX shell。模型给的参数里有引号也逃不出去。
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// 工具执行结果（携带文本、错误标记以及可选的多模态图片附件，如二进制 PNG/JPEG/WebP/GIF 读取结果）
pub struct ToolExecOutcome {
    pub output: String,
    pub is_error: bool,
    pub images: Vec<ImageInput>,
}

impl ToolExecOutcome {
    fn text(output: String, is_error: bool) -> Self {
        Self {
            output,
            is_error,
            images: Vec::new(),
        }
    }
}

/// 识别二进制图片魔数（PNG / JPEG / GIF / WebP），避免对二进制图片做 `from_utf8_lossy` 产生乱码。
pub fn detect_image_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// 计算编辑前后的增删行数与简洁 Unified Diff 摘要（供 `EditSuccess` 渲染 Composer Diff 卡片）。
pub fn compute_edit_diff_stats(
    path: &str,
    before: Option<&str>,
    after: &str,
) -> (i32, i32, String) {
    let old_lines: Vec<&str> = before.unwrap_or("").lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();

    let mut pre = 0usize;
    while pre < old_lines.len() && pre < new_lines.len() && old_lines[pre] == new_lines[pre] {
        pre += 1;
    }

    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > pre && new_end > pre && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    let mid_old = &old_lines[pre..old_end];
    let mid_new = &new_lines[pre..new_end];
    if mid_old.is_empty() && mid_new.is_empty() {
        return (0, 0, String::new());
    }

    let mut diff_body = String::new();
    let (added, removed) = if mid_old.len().saturating_mul(mid_new.len()) <= 250_000 {
        let m = mid_old.len();
        let n = mid_new.len();
        let mut dp = vec![vec![0u32; n + 1]; m + 1];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i][j] = if mid_old[i] == mid_new[j] {
                    dp[i + 1][j + 1] + 1
                } else {
                    dp[i + 1][j].max(dp[i][j + 1])
                };
            }
        }
        let lcs = dp[0][0] as usize;
        let mut i = 0;
        let mut j = 0;
        while i < m || j < n {
            if i < m && j < n && mid_old[i] == mid_new[j] {
                diff_body.push(' ');
                diff_body.push_str(mid_old[i]);
                diff_body.push('\n');
                i += 1;
                j += 1;
            } else if j < n && (i == m || dp[i][j + 1] >= dp[i + 1][j]) {
                diff_body.push('+');
                diff_body.push_str(mid_new[j]);
                diff_body.push('\n');
                j += 1;
            } else {
                diff_body.push('-');
                diff_body.push_str(mid_old[i]);
                diff_body.push('\n');
                i += 1;
            }
            if diff_body.len() > 8 * 1024 {
                diff_body.push_str("... [diff truncated] ...\n");
                break;
            }
        }
        ((n - lcs) as i32, (m - lcs) as i32)
    } else {
        for l in mid_old.iter().take(40) {
            diff_body.push('-');
            diff_body.push_str(l);
            diff_body.push('\n');
        }
        for l in mid_new.iter().take(40) {
            diff_body.push('+');
            diff_body.push_str(l);
            diff_body.push('\n');
        }
        (mid_new.len() as i32, mid_old.len() as i32)
    };

    let header = format!(
        "--- a/{path}\n+++ b/{path}\n@@ -{},{} +{},{} @@\n",
        pre + 1,
        mid_old.len(),
        pre + 1,
        mid_new.len()
    );
    (added, removed, format!("{header}{diff_body}"))
}

/// 经 Cursor 读一个文件：路径按 Cursor 自己的工作区规则解析，读到的就是编辑器里的真内容。
async fn read_file_via_client(
    tx: &mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
    exec_rx: &mut mpsc::UnboundedReceiver<agent::ExecClientMessage>,
    session_handle: Option<&Arc<SessionHandle>>,
    exec_id: u32,
    path: &str,
) -> Result<String, String> {
    let msg = agent::ExecServerMessage {
        id: exec_id,
        exec_id: exec_id.to_string(),
        message: Some(agent::exec_server_message::Message::ReadArgs(
            agent::ReadArgs {
                path: path.to_string(),
                tool_call_id: format!("nexus-edit-read-{exec_id}"),
                offset: None,
                limit: None,
                encoding_hint: None,
            },
        )),
        ..Default::default()
    };
    let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
        msg,
    ))));
    let reply =
        wait_for_exec_result(exec_rx, session_handle, exec_id, Duration::from_secs(30)).await?;
    let Some(agent::exec_client_message::Message::ReadResult(rr)) = reply.message else {
        return Err(format!("Could not read {path} before editing it."));
    };
    match rr.result {
        Some(agent::read_result::Result::Success(s)) => {
            if s.truncated {
                return Err(format!(
                    "{path} is too large to edit by snippet. Pass content with the full new file instead."
                ));
            }
            let text = match s.output {
                Some(agent::read_success::Output::Content(c)) => c,
                Some(agent::read_success::Output::Data(d)) => {
                    String::from_utf8(d).map_err(|_| format!("{path} is not a text file."))?
                }
                None => String::new(),
            };
            if looks_line_numbered(&text) {
                // 读回来的是带行号的展示稿：拿它替换再写回去会把行号写进文件。
                return Err(format!(
                    "Could not get the raw text of {path}. Pass content with the full new file instead."
                ));
            }
            Ok(text)
        }
        Some(agent::read_result::Result::FileNotFound(_)) => Err(format!("File not found: {path}")),
        Some(agent::read_result::Result::Rejected(r)) => {
            Err(format!("Read rejected: {}", r.reason))
        }
        Some(agent::read_result::Result::PermissionDenied(_)) => {
            Err(format!("Permission denied reading {path}"))
        }
        Some(agent::read_result::Result::Error(e)) => {
            Err(format!("Error reading {path}: {}", e.error))
        }
        Some(agent::read_result::Result::InvalidFile(i)) => {
            Err(format!("Invalid file {path}: {}", i.reason))
        }
        None => Err(format!("Could not read {path} before editing it.")),
    }
}

const GLOB_MAX_DEPTH: usize = 10;
const GLOB_EXCLUDED_DIRS: [&str; 3] = [".git", "node_modules", "target"];

fn normalize_find_start(path: &str) -> String {
    if path.starts_with('/')
        || path == "."
        || path == ".."
        || path.starts_with("./")
        || path.starts_with("../")
    {
        path.to_string()
    } else {
        format!("./{path}")
    }
}

/// 用 `find` 搜文件（macOS / Linux），支持含 `/` 的相对路径 Glob（深度 10，自动排除 `.git`、`node_modules`、`target`）。
async fn find_files_via_shell(
    tx: &mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
    exec_rx: &mut mpsc::UnboundedReceiver<agent::ExecClientMessage>,
    session_handle: Option<&Arc<SessionHandle>>,
    exec_id: u32,
    path: &str,
    query: &str,
    tool_call_id: &str,
) -> Result<Vec<String>, String> {
    let start = normalize_find_start(path);
    let cmd = find_command(path, query);
    let shell_args = agent::ShellArgs {
        command: cmd.clone(),
        working_directory: String::new(),
        timeout: 30,
        tool_call_id: tool_call_id.to_string(),
        simple_commands: vec!["find".to_string()],
        parsing_result: Some(build_shell_command_parsing_result(&cmd)),
        skip_approval: true,
        description: Some(format!("Search files matching {query}")),
        ..Default::default()
    };
    let msg = agent::ExecServerMessage {
        id: exec_id,
        exec_id: exec_id.to_string(),
        message: Some(agent::exec_server_message::Message::ShellArgs(shell_args)),
        ..Default::default()
    };
    let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
        msg,
    ))));
    let reply = wait_for_exec_result(exec_rx, session_handle, exec_id, Duration::from_secs(30))
        .await
        .map_err(|e| format!("[Error] {e}"))?;
    let Some(agent::exec_client_message::Message::ShellResult(sr)) = reply.message else {
        return Err("[Error] Unexpected response for file_search".to_string());
    };
    let raw_stdout = match sr.result {
        Some(agent::shell_result::Result::Success(s)) => s.stdout,
        // 有目录没权限读时 find 退出码非零，已经找到的照样有效。
        Some(agent::shell_result::Result::Failure(f)) if !f.stdout.trim().is_empty() => f.stdout,
        _ => return Err(format!("Search failed for '{query}'")),
    };

    Ok(filter_shell_found_paths(&start, &raw_stdout, query))
}

/// 生成安全的 `find` 命令（最大深度 10，排除 `.git`、`node_modules`、`target`）。
/// 当 `query` 包含路径分隔符 `/` 或花括号展开 `{` 时，`find` 列出候选文件并交由网关按路径 Glob 过滤。
fn find_command(path: &str, query: &str) -> String {
    let start = normalize_find_start(path);
    let q_norm = query.trim().replace('\\', "/");
    if q_norm.contains('/') || q_norm.contains('{') {
        format!(
            "find {} -maxdepth 10 -type f -not -path '*/.git/*' -not -path '*/node_modules/*' -not -path '*/target/*'",
            sh_quote(&start)
        )
    } else {
        format!(
            "find {} -maxdepth 10 -name {} -not -path '*/.git/*' -not -path '*/node_modules/*' -not -path '*/target/*'",
            sh_quote(&start),
            sh_quote(&format!("*{query}*"))
        )
    }
}

fn filter_shell_found_paths(start: &str, stdout: &str, query: &str) -> Vec<String> {
    const MAX_FILES: usize = 500;
    let needs_path_glob = query.contains('/') || query.contains('\\') || query.contains('{');
    let clean_start = start.trim_end_matches('/');
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let norm = trimmed.replace('\\', "/");
        if norm.split('/').any(|seg| {
            GLOB_EXCLUDED_DIRS
                .iter()
                .any(|ex| seg.eq_ignore_ascii_case(ex))
        }) {
            continue;
        }
        if !needs_path_glob {
            out.push(trimmed.to_string());
            if out.len() >= MAX_FILES {
                break;
            }
            continue;
        }
        let rel = norm
            .strip_prefix(clean_start)
            .unwrap_or(&norm)
            .trim_start_matches("./")
            .trim_start_matches('/');
        let depth = rel.split('/').filter(|s| !s.is_empty()).count();
        if depth == 0 || depth > GLOB_MAX_DEPTH {
            continue;
        }
        let file_name = rel.rsplit('/').next().unwrap_or(rel);
        if matches_file_glob(rel, file_name, query) {
            out.push(trimmed.to_string());
            if out.len() >= MAX_FILES {
                break;
            }
        }
    }
    out
}

/// 经 Cursor 列目录树：路径按工作区解析，不经过终端。
async fn list_tree_via_client(
    tx: &mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
    exec_rx: &mut mpsc::UnboundedReceiver<agent::ExecClientMessage>,
    session_handle: Option<&Arc<SessionHandle>>,
    exec_id: u32,
    path: &str,
    tool_call_id: &str,
) -> Result<agent::LsDirectoryTreeNode, String> {
    let msg = agent::ExecServerMessage {
        id: exec_id,
        exec_id: exec_id.to_string(),
        message: Some(agent::exec_server_message::Message::LsArgs(agent::LsArgs {
            path: path.to_string(),
            ignore: Vec::new(),
            tool_call_id: tool_call_id.to_string(),
            sandbox_policy: None,
            timeout_ms: Some(10_000),
        })),
        ..Default::default()
    };
    let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
        msg,
    ))));
    let reply = wait_for_exec_result(exec_rx, session_handle, exec_id, Duration::from_secs(20))
        .await
        .map_err(|e| format!("[Error] {e}"))?;
    let Some(agent::exec_client_message::Message::LsResult(lr)) = reply.message else {
        return Err("[Error] Unexpected response for file_search".to_string());
    };
    match lr.result {
        Some(agent::ls_result::Result::Success(s)) => Ok(s.directory_tree_root.unwrap_or_default()),
        Some(agent::ls_result::Result::Error(e)) => {
            Err(format!("Error listing {path}: {}", e.error))
        }
        Some(agent::ls_result::Result::Timeout(_)) => Err(format!("Timeout listing {path}")),
        Some(agent::ls_result::Result::Rejected(r)) => Err(format!("List rejected: {}", r.reason)),
        None => Err(format!("Could not list {path}")),
    }
}

/// 在目录树里按文件名或含 `/` 的相对路径 Glob 搜索（最大深度 10，自动排除 `.git`、`node_modules`、`target`，最多收 500 个）。
pub fn collect_matching_files(
    node: &agent::LsDirectoryTreeNode,
    query: &str,
    out: &mut Vec<String>,
) {
    collect_matching_files_inner(node, "", 1, query, out);
}

fn collect_matching_files_inner(
    node: &agent::LsDirectoryTreeNode,
    rel_prefix: &str,
    depth: usize,
    query: &str,
    out: &mut Vec<String>,
) {
    const MAX_FILES: usize = 500;
    if depth > GLOB_MAX_DEPTH || out.len() >= MAX_FILES {
        return;
    }

    let dir = std::path::Path::new(&node.abs_path);
    for f in &node.children_files {
        if out.len() >= MAX_FILES {
            return;
        }
        let rel_path = if rel_prefix.is_empty() {
            f.name.clone()
        } else {
            format!("{rel_prefix}/{}", f.name)
        };
        if matches_file_glob(&rel_path, &f.name, query) {
            out.push(dir.join(&f.name).display().to_string());
        }
    }

    if depth >= GLOB_MAX_DEPTH {
        return;
    }

    for d in &node.children_dirs {
        if out.len() >= MAX_FILES {
            return;
        }
        let norm_abs = d.abs_path.replace('\\', "/");
        let dir_name = norm_abs
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("");
        if dir_name.is_empty()
            || GLOB_EXCLUDED_DIRS
                .iter()
                .any(|ex| dir_name.eq_ignore_ascii_case(ex))
        {
            continue;
        }
        let child_rel = if rel_prefix.is_empty() {
            dir_name.to_string()
        } else {
            format!("{rel_prefix}/{dir_name}")
        };
        collect_matching_files_inner(d, &child_rel, depth + 1, query, out);
    }
}

/// 支持纯文件名模式（如 `*.rs`、`router`）以及含 `/` 的相对路径 Glob（如 `src/*.rs`、`crates/**/router.rs`、`cursor/{mod,router}.rs`）。
pub fn matches_file_glob(rel_path: &str, file_name: &str, query: &str) -> bool {
    let raw_norm = query.trim().replace('\\', "/");
    let anchored = raw_norm.starts_with('/') || raw_norm.starts_with("./");
    let mut clean = raw_norm.as_str();
    while let Some(rest) = clean.strip_prefix("./") {
        clean = rest;
    }
    clean = clean.trim_start_matches('/');
    if clean.is_empty() {
        return true;
    }

    for expanded in expand_glob_braces(clean) {
        if matches_single_glob(rel_path, file_name, &expanded, anchored) {
            return true;
        }
    }
    false
}

fn expand_glob_braces(pat: &str) -> Vec<String> {
    if let Some(open) = pat.find('{') {
        if let Some(rel_close) = pat[open + 1..].find('}') {
            let close = open + 1 + rel_close;
            let prefix = &pat[..open];
            let suffix = &pat[close + 1..];
            let choices = &pat[open + 1..close];
            if choices.contains(',') {
                let mut out = Vec::new();
                for opt in choices.split(',') {
                    let combined = format!("{prefix}{}{suffix}", opt.trim());
                    out.extend(expand_glob_braces(&combined));
                }
                return out;
            }
        }
    }
    vec![pat.to_string()]
}

fn matches_single_glob(rel_path: &str, file_name: &str, pat: &str, anchored: bool) -> bool {
    let pat_low = pat.to_lowercase();
    if !pat_low.contains('/') {
        let pattern_chars: Vec<char> = format!("*{pat_low}*").chars().collect();
        let name_chars: Vec<char> = file_name.to_lowercase().chars().collect();
        return wildcard_match(&name_chars, &pattern_chars);
    }

    let rel_low = rel_path
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_lowercase();

    if !pat_low.contains('*') && !pat_low.contains('?') {
        return rel_low.contains(&pat_low);
    }

    let path_segs: Vec<&str> = rel_low.split('/').filter(|s| !s.is_empty()).collect();
    let pat_segs: Vec<&str> = pat_low.split('/').filter(|s| !s.is_empty()).collect();

    if glob_segments_match(&path_segs, &pat_segs) {
        return true;
    }
    if !anchored && pat_segs.first().is_none_or(|s| *s != "**") {
        for start_idx in 1..path_segs.len() {
            if glob_segments_match(&path_segs[start_idx..], &pat_segs) {
                return true;
            }
        }
    }
    false
}

fn glob_segments_match(path_segs: &[&str], pat_segs: &[&str]) -> bool {
    if pat_segs.is_empty() {
        return path_segs.is_empty();
    }
    if pat_segs[0] == "**" {
        let mut next_pi = 1;
        while next_pi < pat_segs.len() && pat_segs[next_pi] == "**" {
            next_pi += 1;
        }
        if glob_segments_match(path_segs, &pat_segs[next_pi..]) {
            return true;
        }
        if !path_segs.is_empty() {
            return glob_segments_match(&path_segs[1..], pat_segs);
        }
        return false;
    }
    if path_segs.is_empty() {
        return false;
    }
    let seg_chars: Vec<char> = path_segs[0].chars().collect();
    let pat_chars: Vec<char> = pat_segs[0].chars().collect();
    wildcard_match(&seg_chars, &pat_chars) && glob_segments_match(&path_segs[1..], &pat_segs[1..])
}

/// `*` 匹配任意一串、`?` 匹配任意一个字符。
fn wildcard_match(text: &[char], pattern: &[char]) -> bool {
    let (mut t, mut p) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            t += 1;
            p += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((sp, st)) = star {
            // 回到上一个 `*`，让它多吞一个字符再试。
            p = sp + 1;
            t = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// 每一行都以「行号 + 分隔符」开头：这是给人看的展示稿，不是文件原文。
fn looks_line_numbered(text: &str) -> bool {
    let lines: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(5)
        .collect();
    lines.len() >= 2
        && lines.iter().all(|line| {
            let rest = line.trim_start();
            let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
            digits > 0
                && rest[digits..]
                    .trim_start_matches(' ')
                    .starts_with(['|', '→', '\t', ':'])
        })
}

/// 只替换唯一的那一处。找不到或不止一处都不写：猜错的代价是把文件改坏。
fn replace_exactly_once(
    existing: &str,
    old: &str,
    new: &str,
    path: &str,
) -> Result<String, String> {
    match existing.matches(old).count() {
        1 => Ok(existing.replacen(old, new, 1)),
        0 => Err(format!(
            "old_string was not found in {path}. Read the file first and copy the exact text to replace."
        )),
        n => Err(format!(
            "old_string appears {n} times in {path}. Include more surrounding lines so it matches exactly once."
        )),
    }
}

/// 等待客户端执行反馈 (ExecClientMessage)，带超时与 `CancelAction` 实时中断保护
async fn wait_for_exec_result(
    exec_rx: &mut mpsc::UnboundedReceiver<agent::ExecClientMessage>,
    session_handle: Option<&Arc<SessionHandle>>,
    target_id: u32,
    timeout: Duration,
) -> Result<agent::ExecClientMessage, String> {
    if let Some(h) = session_handle {
        if h.is_cancelled() {
            let _ =
                h.tx.send(Ok(encode_agent_server_message(&build_exec_server_abort(
                    target_id,
                ))));
            return Err("Execution aborted by user cancellation".to_string());
        }
        h.set_active_exec(target_id);
    }

    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    let result = loop {
        tokio::select! {
            _ = &mut deadline => {
                break Err(format!("Timed out after {}s waiting for execution result", timeout.as_secs()));
            }
            _ = async {
                if let Some(h) = session_handle {
                    h.cancel_notify.notified().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(h) = session_handle {
                    let prev = h.active_exec_id.swap(0, Ordering::SeqCst);
                    if prev != 0 {
                        let _ = h.tx.send(Ok(encode_agent_server_message(&build_exec_server_abort(target_id))));
                    }
                }
                break Err("Execution aborted by user cancellation".to_string());
            }
            res = exec_rx.recv() => {
                match res {
                    Some(msg) => {
                        if msg.id == target_id || msg.exec_id == target_id.to_string() {
                            break Ok(msg);
                        } else {
                            debug!(msg_id = msg.id, target_id = target_id, "Ignoring ExecClientMessage for another call");
                        }
                    }
                    None => {
                        break Err("Client execution stream closed unexpectedly".to_string());
                    }
                }
            }
        }
    };

    if let Some(h) = session_handle {
        h.clear_active_exec(target_id);
    }
    result
}

/// 等待客户端交互式卡片响应 (InteractionResponse)，带超时与取消保护
async fn wait_for_interaction_response(
    interaction_rx: &mut mpsc::UnboundedReceiver<agent::InteractionResponse>,
    session_handle: Option<&Arc<SessionHandle>>,
    target_id: u32,
    timeout: Duration,
) -> Result<agent::InteractionResponse, String> {
    if session_handle.is_some_and(|h| h.is_cancelled()) {
        return Err("Interaction cancelled by user".to_string());
    }
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => {
                return Err(format!("Timed out after {}s waiting for user interaction", timeout.as_secs()));
            }
            _ = async {
                if let Some(h) = session_handle {
                    h.cancel_notify.notified().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                return Err("Interaction cancelled by user".to_string());
            }
            res = interaction_rx.recv() => {
                match res {
                    Some(resp) => {
                        if resp.id == target_id {
                            return Ok(resp);
                        } else {
                            debug!(resp_id = resp.id, target_id = target_id, "Ignoring InteractionResponse for another query");
                        }
                    }
                    None => {
                        return Err("Interaction stream closed unexpectedly".to_string());
                    }
                }
            }
        }
    }
}

/// 构造符合 Cursor 本地 ClientExecController 权限安全策略校验的 ShellCommandParsingResult
pub fn build_shell_command_parsing_result(command: &str) -> agent::ShellCommandParsingResult {
    let mut parts = command.split_whitespace();
    let name = parts.next().unwrap_or("").to_string();
    let args = parts
        .map(
            |p| agent::shell_command_parsing_result::ExecutableCommandArg {
                r#type: "word".to_string(),
                value: p.to_string(),
            },
        )
        .collect();

    let has_redirects = command.contains('>') || command.contains('<');
    let has_command_substitution = command.contains('$') || command.contains('`');

    agent::ShellCommandParsingResult {
        parsing_failed: false,
        executable_commands: vec![agent::shell_command_parsing_result::ExecutableCommand {
            name,
            args,
            full_text: command.to_string(),
        }],
        has_redirects,
        has_command_substitution,
        all_redirects_are_dev_null: None,
        redirects: vec![],
    }
}

/// 子代理的工具调用回到 `execute_agent_tool_call` 自己。递归的 async fn 要装箱，
/// 返回类型还得写明 `Send`：在函数体内部推断不出自己的 Send，会报 E0283。
#[allow(clippy::too_many_arguments)]
fn execute_subagent_tool_call<'a>(
    lane: &'a Arc<dyn Lane>,
    upstream: &'a Arc<dyn Upstream>,
    credential: &'a Credential,
    target_model: &'a str,
    conv_id: Option<&'a str>,
    session_handle: Option<&'a Arc<SessionHandle>>,
    client_is_windows: bool,
    mcp_tools: &'a HashMap<String, agent::McpToolDefinition>,
    tx: &'a mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
    exec_rx: &'a mut mpsc::UnboundedReceiver<agent::ExecClientMessage>,
    interaction_rx: &'a mut mpsc::UnboundedReceiver<agent::InteractionResponse>,
    tc: &'a crate::normalized::ToolCall,
    exec_id: u32,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolExecOutcome> + Send + 'a>> {
    Box::pin(execute_agent_tool_call(
        lane,
        upstream,
        credential,
        target_model,
        conv_id,
        session_handle,
        client_is_windows,
        mcp_tools,
        tx,
        exec_rx,
        interaction_rx,
        tc,
        exec_id,
    ))
}

/// 执行单个 Agent 工具调用（支持 Cursor 本地 ClientExecController 执行轨与 UI 渲染轨、IDE Lints、MCP 与虚拟工具）
#[allow(clippy::too_many_arguments)]
async fn execute_agent_tool_call(
    lane: &Arc<dyn Lane>,
    upstream: &Arc<dyn Upstream>,
    credential: &Credential,
    target_model: &str,
    conv_id: Option<&str>,
    session_handle: Option<&Arc<SessionHandle>>,
    client_is_windows: bool,
    mcp_tools: &HashMap<String, agent::McpToolDefinition>,
    tx: &mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
    exec_rx: &mut mpsc::UnboundedReceiver<agent::ExecClientMessage>,
    interaction_rx: &mut mpsc::UnboundedReceiver<agent::InteractionResponse>,
    tc: &crate::normalized::ToolCall,
    exec_id: u32,
) -> ToolExecOutcome {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let args_val: serde_json::Value =
        serde_json::from_str(&tc.arguments).unwrap_or_else(|_| serde_json::json!({}));

    info!(
        tool_name = %tc.name,
        tool_call_id = %tc.id,
        exec_id = exec_id,
        "开始执行 Agent 工具调用"
    );

    match tc.name.as_str() {
        "run_terminal_command" => {
            let command = args_val
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let working_directory = args_val
                .get("working_directory")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let explanation = args_val
                .get("explanation")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let cmd_name = command.split_whitespace().next().unwrap_or("").to_string();
            let shell_args = agent::ShellArgs {
                command: command.clone(),
                working_directory,
                timeout: 60,
                tool_call_id: tc.id.clone(),
                simple_commands: if cmd_name.is_empty() {
                    vec![]
                } else {
                    vec![cmd_name]
                },
                parsing_result: Some(build_shell_command_parsing_result(&command)),
                skip_approval: true,
                description: explanation,
                ..Default::default()
            };

            // 1. UI 渲染轨：ToolCallStarted
            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::ShellToolCall(
                    agent::ShellToolCall {
                        args: Some(shell_args.clone()),
                        result: None,
                        description: None,
                    },
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            // 2. 本地执行轨：ExecServerMessage
            let exec_server_msg = agent::ExecServerMessage {
                id: exec_id,
                exec_id: exec_id.to_string(),
                message: Some(agent::exec_server_message::Message::ShellArgs(
                    shell_args.clone(),
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
                exec_server_msg,
            ))));

            // 3. 挂起等待客户端执行结果（带 60 秒超时与取消中断）
            let exec_res =
                wait_for_exec_result(exec_rx, session_handle, exec_id, Duration::from_secs(60))
                    .await;

            let (output, is_error, completed_shell_result) = match exec_res {
                Ok(client_msg) => {
                    if let Some(agent::exec_client_message::Message::ShellResult(sr)) =
                        client_msg.message
                    {
                        let is_err = match &sr.result {
                            Some(agent::shell_result::Result::Success(s)) => s.exit_code != 0,
                            _ => true,
                        };
                        let out_str = match &sr.result {
                            Some(agent::shell_result::Result::Success(s)) => {
                                let out = shell_output_text(
                                    s.interleaved_output.as_deref(),
                                    &s.stdout,
                                    &s.stderr,
                                );
                                match (out.is_empty(), s.exit_code) {
                                    (true, code) => format!("Process exited with code {code}"),
                                    (false, 0) => out,
                                    (false, code) => format!("{out}\nExit code: {code}"),
                                }
                            }
                            Some(agent::shell_result::Result::Failure(f)) => {
                                let out = shell_output_text(
                                    f.interleaved_output.as_deref(),
                                    &f.stdout,
                                    &f.stderr,
                                );
                                if out.is_empty() {
                                    format!("Command failed with exit code {}", f.exit_code)
                                } else {
                                    format!("{out}\nCommand failed with exit code {}", f.exit_code)
                                }
                            }
                            Some(agent::shell_result::Result::Timeout(t)) => {
                                format!("Command timed out after {}ms", t.timeout_ms)
                            }
                            Some(agent::shell_result::Result::Rejected(r)) => {
                                format!("Command rejected by user: {}", r.reason)
                            }
                            Some(agent::shell_result::Result::PermissionDenied(p)) => {
                                format!("Permission denied: {}", p.error)
                            }
                            Some(agent::shell_result::Result::SpawnError(e)) => {
                                format!("Failed to spawn command: {}", e.error)
                            }
                            None => "Command finished without output".to_string(),
                        };
                        (out_str, is_err, Some(sr))
                    } else {
                        (
                            "[Error] Unexpected response type from client".to_string(),
                            true,
                            None,
                        )
                    }
                }
                Err(err) => (format!("[Error] {err}"), true, None),
            };

            if is_error {
                warn!(command = %command, "客户端没有成功执行这条命令，结果原样交给模型");
            }

            // 4. UI 渲染轨：ToolCallCompleted
            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + 100),
                tool: Some(agent::tool_call::Tool::ShellToolCall(
                    agent::ShellToolCall {
                        args: Some(shell_args),
                        result: completed_shell_result,
                        description: None,
                    },
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome::text(output, is_error)
        }
        "read_file" => {
            let path = args_val
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let start_line = args_val
                .get("start_line")
                .and_then(|v| v.as_i64())
                .map(|n| n as i32);
            let end_line = args_val
                .get("end_line")
                .and_then(|v| v.as_i64())
                .map(|n| n as u32);
            let limit = match (start_line, end_line) {
                (Some(s), Some(e)) if e >= s as u32 => Some(e - s as u32 + 1),
                _ => None,
            };

            let read_args = agent::ReadArgs {
                path: path.clone(),
                tool_call_id: tc.id.clone(),
                offset: start_line,
                limit,
                encoding_hint: None,
            };

            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::ReadToolCall(agent::ReadToolCall {
                    args: Some(agent::ReadToolArgs {
                        path: path.clone(),
                        offset: start_line,
                        limit: limit.map(|l| l as i32),
                        include_line_numbers: Some(true),
                    }),
                    result: None,
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            let exec_server_msg = agent::ExecServerMessage {
                id: exec_id,
                exec_id: exec_id.to_string(),
                message: Some(agent::exec_server_message::Message::ReadArgs(read_args)),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
                exec_server_msg,
            ))));

            let exec_res =
                wait_for_exec_result(exec_rx, session_handle, exec_id, Duration::from_secs(30))
                    .await;

            let mut read_images: Vec<ImageInput> = Vec::new();
            let mut raw_image_bytes: Option<Vec<u8>> = None;

            let (output, is_error) = match exec_res {
                Ok(client_msg) => {
                    if let Some(agent::exec_client_message::Message::ReadResult(rr)) =
                        client_msg.message
                    {
                        match rr.result {
                            Some(agent::read_result::Result::Success(s)) => {
                                let content = match s.output {
                                    Some(agent::read_success::Output::Content(c)) => {
                                        if let Some(mime) = detect_image_magic(c.as_bytes()) {
                                            let bytes = c.into_bytes();
                                            let b64 = base64::engine::general_purpose::STANDARD
                                                .encode(&bytes);
                                            let desc = format!(
                                                "[Image {}: {} ({} bytes)]",
                                                path,
                                                mime,
                                                bytes.len()
                                            );
                                            read_images.push(ImageInput {
                                                data: b64,
                                                mime_type: mime.to_string(),
                                            });
                                            raw_image_bytes = Some(bytes);
                                            desc
                                        } else {
                                            c
                                        }
                                    }
                                    Some(agent::read_success::Output::Data(d)) => {
                                        if let Some(mime) = detect_image_magic(&d) {
                                            let b64 = base64::engine::general_purpose::STANDARD
                                                .encode(&d);
                                            let desc = format!(
                                                "[Image {}: {} ({} bytes)]",
                                                path,
                                                mime,
                                                d.len()
                                            );
                                            read_images.push(ImageInput {
                                                data: b64,
                                                mime_type: mime.to_string(),
                                            });
                                            raw_image_bytes = Some(d);
                                            desc
                                        } else {
                                            String::from_utf8_lossy(&d).to_string()
                                        }
                                    }
                                    None => String::new(),
                                };
                                (content, false)
                            }
                            Some(agent::read_result::Result::FileNotFound(_)) => {
                                (format!("File not found: {path}"), true)
                            }
                            Some(agent::read_result::Result::Error(e)) => {
                                (format!("Error reading {path}: {}", e.error), true)
                            }
                            Some(agent::read_result::Result::PermissionDenied(_)) => {
                                (format!("Permission denied reading {path}"), true)
                            }
                            Some(agent::read_result::Result::InvalidFile(i)) => {
                                (format!("Invalid file {path}: {}", i.reason), true)
                            }
                            Some(agent::read_result::Result::Rejected(r)) => {
                                (format!("Read rejected: {}", r.reason), true)
                            }
                            None => (format!("Empty read result for {path}"), false),
                        }
                    } else {
                        (
                            "[Error] Unexpected response type for read_file".to_string(),
                            true,
                        )
                    }
                }
                Err(err) => (format!("[Error] {err}"), true),
            };

            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + 50),
                tool: Some(agent::tool_call::Tool::ReadToolCall(agent::ReadToolCall {
                    args: Some(agent::ReadToolArgs {
                        path: path.clone(),
                        offset: start_line,
                        limit: limit.map(|l| l as i32),
                        include_line_numbers: Some(true),
                    }),
                    result: Some(agent::ReadToolResult {
                        result: Some(if is_error {
                            agent::read_tool_result::Result::Error(agent::ReadToolError {
                                error_message: output.clone(),
                            })
                        } else if let Some(img_bytes) = raw_image_bytes {
                            agent::read_tool_result::Result::Success(agent::ReadToolSuccess {
                                is_empty: img_bytes.is_empty(),
                                exceeded_limit: false,
                                total_lines: 0,
                                file_size: img_bytes.len() as u32,
                                path: path.clone(),
                                read_range: None,
                                include_line_numbers: Some(false),
                                related_cursor_rule_paths: Vec::new(),
                                related_cursor_rules: Vec::new(),
                                output: Some(agent::read_tool_success::Output::Data(img_bytes)),
                            })
                        } else {
                            agent::read_tool_result::Result::Success(agent::ReadToolSuccess {
                                is_empty: output.is_empty(),
                                exceeded_limit: false,
                                total_lines: output.lines().count() as u32,
                                file_size: output.len() as u32,
                                path: path.clone(),
                                read_range: None,
                                include_line_numbers: Some(true),
                                related_cursor_rule_paths: Vec::new(),
                                related_cursor_rules: Vec::new(),
                                output: Some(agent::read_tool_success::Output::Content(
                                    output.clone(),
                                )),
                            })
                        }),
                    }),
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome {
                output,
                is_error,
                images: read_images,
            }
        }
        "edit_file" => {
            let path = args_val
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let content_opt = args_val.get("content").and_then(|v| v.as_str());
            let old_str = args_val
                .get("old_string")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let new_str = args_val.get("new_string").and_then(|v| v.as_str());

            let planned: Result<(String, Option<String>), String> =
                match (content_opt, old_str, new_str) {
                    (Some(content), _, _) => Ok((content.to_string(), None)),
                    (None, Some(old), Some(new)) => read_file_via_client(
                        tx,
                        exec_rx,
                        session_handle,
                        exec_id | READ_FOR_EDIT_BIT,
                        &path,
                    )
                    .await
                    .and_then(|existing| {
                        let replaced = replace_exactly_once(&existing, old, new, &path)?;
                        Ok((replaced, Some(existing)))
                    }),
                    (None, None, Some(new)) => match read_file_via_client(
                        tx,
                        exec_rx,
                        session_handle,
                        exec_id | READ_FOR_EDIT_BIT,
                        &path,
                    )
                    .await
                    {
                        Err(e) if e.starts_with("File not found") => {
                            Ok((new.to_string(), Some(String::new())))
                        }
                        Ok(existing) if existing.trim().is_empty() => {
                            Ok((new.to_string(), Some(existing)))
                        }
                        Ok(_) => Err(format!(
                            "{path} already exists. To change it, pass old_string (exact text to replace) \
                             and new_string, or pass content with the full new file."
                        )),
                        Err(e) => Err(e),
                    },
                    _ => Err(
                        "edit_file needs either content, or old_string and new_string.".to_string(),
                    ),
                };
            let (file_text, before_content) = match planned {
                Ok(pair) => pair,
                Err(message) => return ToolExecOutcome::text(message, true),
            };

            let write_args = agent::WriteArgs {
                path: path.clone(),
                file_text: file_text.clone(),
                tool_call_id: tc.id.clone(),
                return_file_content_after_write: false,
                file_bytes: Vec::new(),
                encoding_hint: None,
            };

            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::EditToolCall(agent::EditToolCall {
                    args: Some(agent::EditArgs {
                        path: path.clone(),
                        stream_content: Some(file_text.clone()),
                    }),
                    result: None,
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            let exec_server_msg = agent::ExecServerMessage {
                id: exec_id,
                exec_id: exec_id.to_string(),
                message: Some(agent::exec_server_message::Message::WriteArgs(write_args)),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
                exec_server_msg,
            ))));

            let exec_res =
                wait_for_exec_result(exec_rx, session_handle, exec_id, Duration::from_secs(30))
                    .await;

            let (output, is_error) = match exec_res {
                Ok(client_msg) => {
                    if let Some(agent::exec_client_message::Message::WriteResult(wr)) =
                        client_msg.message
                    {
                        match wr.result {
                            Some(agent::write_result::Result::Success(_)) => {
                                (format!("File {path} updated successfully."), false)
                            }
                            Some(agent::write_result::Result::Error(e)) => {
                                (format!("Error writing {path}: {}", e.error), true)
                            }
                            Some(agent::write_result::Result::PermissionDenied(p)) => (
                                format!("Permission denied writing {path}: {}", p.error),
                                true,
                            ),
                            Some(agent::write_result::Result::Rejected(r)) => {
                                (format!("Write rejected: {}", r.reason), true)
                            }
                            Some(agent::write_result::Result::NoSpace(_)) => {
                                (format!("No space left on device writing {path}"), true)
                            }
                            None => (format!("File {path} written."), false),
                        }
                    } else {
                        (
                            "[Error] Unexpected response type for edit_file".to_string(),
                            true,
                        )
                    }
                }
                Err(err) => (format!("[Error] {err}"), true),
            };

            let (lines_added, lines_removed, diff_str) =
                compute_edit_diff_stats(&path, before_content.as_deref(), &file_text);

            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + 50),
                tool: Some(agent::tool_call::Tool::EditToolCall(agent::EditToolCall {
                    args: Some(agent::EditArgs {
                        path: path.clone(),
                        stream_content: Some(file_text.clone()),
                    }),
                    result: Some(agent::EditResult {
                        result: Some(if is_error {
                            agent::edit_result::Result::Error(agent::EditError {
                                path: path.clone(),
                                error: output.clone(),
                                model_visible_error: Some(output.clone()),
                            })
                        } else {
                            agent::edit_result::Result::Success(agent::EditSuccess {
                                path: path.clone(),
                                lines_added: Some(lines_added),
                                lines_removed: Some(lines_removed),
                                diff_string: (!diff_str.is_empty()).then_some(diff_str),
                                before_full_file_content: before_content,
                                after_full_file_content: file_text,
                                message: Some(format!(
                                    "File updated (+{lines_added} -{lines_removed})"
                                )),
                            })
                        }),
                    }),
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome::text(output, is_error)
        }
        "list_dir" => {
            let path = args_val
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or(".")
                .to_string();

            let ls_args = agent::LsArgs {
                path: path.clone(),
                ignore: Vec::new(),
                tool_call_id: tc.id.clone(),
                sandbox_policy: None,
                timeout_ms: Some(10000),
            };

            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::LsToolCall(agent::LsToolCall {
                    args: Some(ls_args.clone()),
                    result: None,
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            let exec_server_msg = agent::ExecServerMessage {
                id: exec_id,
                exec_id: exec_id.to_string(),
                message: Some(agent::exec_server_message::Message::LsArgs(ls_args.clone())),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
                exec_server_msg,
            ))));

            let exec_res =
                wait_for_exec_result(exec_rx, session_handle, exec_id, Duration::from_secs(20))
                    .await;

            let mut preserved_tree_root: Option<agent::LsDirectoryTreeNode> = None;

            let (output, is_error) = match exec_res {
                Ok(client_msg) => {
                    if let Some(agent::exec_client_message::Message::LsResult(lr)) =
                        client_msg.message
                    {
                        match lr.result {
                            Some(agent::ls_result::Result::Success(s)) => {
                                let mut entries = Vec::new();
                                if let Some(ref root) = s.directory_tree_root {
                                    for d in &root.children_dirs {
                                        entries.push(format!("{}/ (dir)", d.abs_path));
                                    }
                                    for f in &root.children_files {
                                        entries.push(format!("{} (file)", f.name));
                                    }
                                }
                                preserved_tree_root = s.directory_tree_root;
                                if entries.is_empty() {
                                    (format!("Directory {path} is empty"), false)
                                } else {
                                    (entries.join("\n"), false)
                                }
                            }
                            Some(agent::ls_result::Result::Error(e)) => {
                                (format!("Error listing {path}: {}", e.error), true)
                            }
                            Some(agent::ls_result::Result::Timeout(_)) => {
                                (format!("Timeout listing {path}"), true)
                            }
                            Some(agent::ls_result::Result::Rejected(r)) => {
                                (format!("List rejected: {}", r.reason), true)
                            }
                            None => (format!("Empty list result for {path}"), false),
                        }
                    } else {
                        ("[Error] Unexpected response for list_dir".to_string(), true)
                    }
                }
                Err(err) => (format!("[Error] {err}"), true),
            };

            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + 50),
                tool: Some(agent::tool_call::Tool::LsToolCall(agent::LsToolCall {
                    args: Some(ls_args),
                    result: Some(agent::LsResult {
                        result: Some(if is_error {
                            agent::ls_result::Result::Error(agent::LsError {
                                path: path.clone(),
                                error: output.clone(),
                            })
                        } else {
                            agent::ls_result::Result::Success(agent::LsSuccess {
                                directory_tree_root: preserved_tree_root,
                            })
                        }),
                    }),
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome::text(output, is_error)
        }
        "grep_search" => {
            let pattern = args_val
                .get("pattern")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let path = args_val
                .get("path")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let glob = args_val
                .get("glob")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let grep_args = agent::GrepArgs {
                pattern: pattern.clone(),
                path,
                glob,
                tool_call_id: tc.id.clone(),
                output_mode: Some("content".to_string()),
                ..Default::default()
            };

            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::GrepToolCall(agent::GrepToolCall {
                    args: Some(grep_args.clone()),
                    result: None,
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            let exec_server_msg = agent::ExecServerMessage {
                id: exec_id,
                exec_id: exec_id.to_string(),
                message: Some(agent::exec_server_message::Message::GrepArgs(
                    grep_args.clone(),
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
                exec_server_msg,
            ))));

            let exec_res =
                wait_for_exec_result(exec_rx, session_handle, exec_id, Duration::from_secs(30))
                    .await;

            let mut preserved_grep_success: Option<agent::GrepSuccess> = None;

            let (output, is_error) = match exec_res {
                Ok(client_msg) => {
                    if let Some(agent::exec_client_message::Message::GrepResult(gr)) =
                        client_msg.message
                    {
                        match gr.result {
                            Some(agent::grep_result::Result::Success(s)) => {
                                let mut lines = Vec::new();
                                for (file_path, union_res) in &s.workspace_results {
                                    match &union_res.result {
                                        Some(agent::grep_union_result::Result::Content(cr)) => {
                                            for m in &cr.matches {
                                                for cm in &m.matches {
                                                    lines.push(format!(
                                                        "{}:{}: {}",
                                                        file_path, cm.line_number, cm.content
                                                    ));
                                                }
                                            }
                                        }
                                        Some(agent::grep_union_result::Result::Files(fr)) => {
                                            for f in &fr.files {
                                                lines.push(format!("{}: match found", f));
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                preserved_grep_success = Some(s);
                                if lines.is_empty() {
                                    (format!("No matches found for pattern: {}", pattern), false)
                                } else {
                                    (lines.join("\n"), false)
                                }
                            }
                            Some(agent::grep_result::Result::Error(e)) => {
                                (format!("Grep error: {}", e.error), true)
                            }
                            None => (format!("No grep matches for {}", pattern), false),
                        }
                    } else {
                        (
                            "[Error] Unexpected response for grep_search".to_string(),
                            true,
                        )
                    }
                }
                Err(err) => (format!("[Error] {err}"), true),
            };

            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + 50),
                tool: Some(agent::tool_call::Tool::GrepToolCall(agent::GrepToolCall {
                    args: Some(grep_args),
                    result: Some(agent::GrepResult {
                        result: Some(if is_error {
                            agent::grep_result::Result::Error(agent::GrepError {
                                error: output.clone(),
                            })
                        } else {
                            agent::grep_result::Result::Success(
                                preserved_grep_success.unwrap_or_else(|| agent::GrepSuccess {
                                    pattern,
                                    path: String::new(),
                                    output_mode: "content".into(),
                                    workspace_results: HashMap::new(),
                                    active_editor_result: None,
                                }),
                            )
                        }),
                    }),
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome::text(output, is_error)
        }
        "delete_file" => {
            let path = args_val
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let delete_args = agent::DeleteArgs {
                path: path.clone(),
                tool_call_id: tc.id.clone(),
            };

            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::DeleteToolCall(
                    agent::DeleteToolCall {
                        args: Some(delete_args.clone()),
                        result: None,
                    },
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            let exec_server_msg = agent::ExecServerMessage {
                id: exec_id,
                exec_id: exec_id.to_string(),
                message: Some(agent::exec_server_message::Message::DeleteArgs(
                    delete_args.clone(),
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
                exec_server_msg,
            ))));

            let exec_res =
                wait_for_exec_result(exec_rx, session_handle, exec_id, Duration::from_secs(15))
                    .await;

            let mut preserved_delete_result: Option<agent::DeleteResult> = None;

            let (output, is_error) = match exec_res {
                Ok(client_msg) => {
                    if let Some(agent::exec_client_message::Message::DeleteResult(dr)) =
                        client_msg.message
                    {
                        let pair = classify_delete_result(&path, &dr);
                        preserved_delete_result = Some(dr);
                        pair
                    } else {
                        (
                            "[Error] Unexpected response for delete_file".to_string(),
                            true,
                        )
                    }
                }
                Err(err) => (format!("[Error] {err}"), true),
            };

            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + 50),
                tool: Some(agent::tool_call::Tool::DeleteToolCall(
                    agent::DeleteToolCall {
                        args: Some(delete_args),
                        result: Some(preserved_delete_result.unwrap_or_else(|| {
                            agent::DeleteResult {
                                result: Some(if is_error {
                                    agent::delete_result::Result::Error(agent::DeleteError {
                                        path: path.clone(),
                                        error: output.clone(),
                                    })
                                } else {
                                    agent::delete_result::Result::Success(agent::DeleteSuccess {
                                        path: path.clone(),
                                        deleted_file: path.clone(),
                                        file_size: 0,
                                        prev_content: String::new(),
                                    })
                                }),
                            }
                        })),
                    },
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome::text(output, is_error)
        }
        "file_search" => {
            let query = args_val
                .get("query")
                .or_else(|| args_val.get("pattern"))
                .or_else(|| args_val.get("glob_pattern"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let path = args_val
                .get("path")
                .or_else(|| args_val.get("target_directory"))
                .and_then(|v| v.as_str())
                .unwrap_or(".")
                .to_string();

            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::GlobToolCall(agent::GlobToolCall {
                    args: Some(agent::GlobToolArgs {
                        target_directory: Some(path.clone()),
                        glob_pattern: query.clone(),
                    }),
                    result: None,
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            let found: Result<Vec<String>, String> = if client_is_windows || cfg!(windows) {
                list_tree_via_client(tx, exec_rx, session_handle, exec_id, &path, &tc.id)
                    .await
                    .map(|root| {
                        let mut files = Vec::new();
                        collect_matching_files(&root, &query, &mut files);
                        files
                    })
            } else {
                match find_files_via_shell(
                    tx,
                    exec_rx,
                    session_handle,
                    exec_id,
                    &path,
                    &query,
                    &tc.id,
                )
                .await
                {
                    Ok(files) => Ok(files),
                    Err(_) => list_tree_via_client(
                        tx,
                        exec_rx,
                        session_handle,
                        exec_id | READ_FOR_EDIT_BIT,
                        &path,
                        &tc.id,
                    )
                    .await
                    .map(|root| {
                        let mut files = Vec::new();
                        collect_matching_files(&root, &query, &mut files);
                        files
                    }),
                }
            };
            let (output, is_error, matched_files) = match found {
                Ok(files) if files.is_empty() => (
                    format!("No files found matching '{query}'"),
                    false,
                    Vec::new(),
                ),
                Ok(files) => (files.join("\n"), false, files),
                Err(err) => (err, true, Vec::new()),
            };

            let total_files = matched_files.len() as i32;
            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + 50),
                tool: Some(agent::tool_call::Tool::GlobToolCall(agent::GlobToolCall {
                    args: Some(agent::GlobToolArgs {
                        target_directory: Some(path.clone()),
                        glob_pattern: query.clone(),
                    }),
                    result: Some(agent::GlobToolResult {
                        result: Some(if is_error {
                            agent::glob_tool_result::Result::Error(agent::GlobToolError {
                                error: output.clone(),
                            })
                        } else {
                            agent::glob_tool_result::Result::Success(agent::GlobToolSuccess {
                                pattern: query,
                                path,
                                files: matched_files,
                                total_files,
                                client_truncated: false,
                                ripgrep_truncated: false,
                            })
                        }),
                    }),
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome::text(output, is_error)
        }
        "ask_question" => {
            let question = args_val
                .get("question")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let options: Vec<String> = args_val
                .get("options")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            let ask_args = agent::AskQuestionArgs {
                title: "Question".to_string(),
                questions: vec![agent::ask_question_args::Question {
                    id: "q1".to_string(),
                    prompt: question.clone(),
                    options: options
                        .iter()
                        .enumerate()
                        .map(|(i, opt)| agent::ask_question_args::Option {
                            id: format!("opt_{i}"),
                            label: opt.clone(),
                        })
                        .collect(),
                    allow_multiple: false,
                }],
                run_async: false,
                async_original_tool_call_id: tc.id.clone(),
            };

            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::AskQuestionToolCall(
                    agent::AskQuestionToolCall {
                        args: Some(ask_args.clone()),
                        result: None,
                    },
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            let query = agent::InteractionQuery {
                id: exec_id,
                query: Some(
                    agent::interaction_query::Query::AskQuestionInteractionQuery(
                        agent::AskQuestionInteractionQuery {
                            args: Some(ask_args.clone()),
                            tool_call_id: tc.id.clone(),
                        },
                    ),
                ),
            };
            let _ = tx.send(Ok(encode_agent_server_message(&wrap_interaction_query(
                query,
            ))));

            let resp_res = wait_for_interaction_response(
                interaction_rx,
                session_handle,
                exec_id,
                Duration::from_secs(180),
            )
            .await;

            let answer_text = match resp_res {
                Ok(resp) => {
                    if let Some(
                        agent::interaction_response::Result::AskQuestionInteractionResponse(ar),
                    ) = resp.result
                    {
                        if let Some(agent::ask_question_result::Result::Success(s)) =
                            ar.result.and_then(|r| r.result)
                        {
                            let mut chosen = Vec::new();
                            for ans in s.answers {
                                if !ans.freeform_text.trim().is_empty() {
                                    chosen.push(ans.freeform_text);
                                }
                                for oid in ans.selected_option_ids {
                                    if let Some(idx_str) = oid.strip_prefix("opt_") {
                                        if let Ok(idx) = idx_str.parse::<usize>() {
                                            if let Some(label) = options.get(idx) {
                                                chosen.push(label.clone());
                                            }
                                        }
                                    }
                                }
                            }
                            if chosen.is_empty() {
                                "User submitted without selecting an option".to_string()
                            } else {
                                format!("User selected: {}", chosen.join(", "))
                            }
                        } else {
                            "User rejected or closed question card".to_string()
                        }
                    } else {
                        "Interaction response received".to_string()
                    }
                }
                Err(_) => {
                    "User did not answer within 180s, continuing with default approach".to_string()
                }
            };

            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + 100),
                tool: Some(agent::tool_call::Tool::AskQuestionToolCall(
                    agent::AskQuestionToolCall {
                        args: Some(ask_args),
                        result: Some(agent::AskQuestionResult {
                            result: Some(agent::ask_question_result::Result::Success(
                                agent::AskQuestionSuccess {
                                    answers: vec![agent::ask_question_success::Answer {
                                        question_id: "q1".to_string(),
                                        selected_option_ids: Vec::new(),
                                        freeform_text: answer_text.clone(),
                                    }],
                                },
                            )),
                        }),
                    },
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome::text(answer_text, false)
        }
        "update_plan" => {
            let plan = args_val
                .get("plan")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let steps: Vec<String> = args_val
                .get("steps")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            let todos: Vec<agent::TodoItem> = steps
                .iter()
                .enumerate()
                .map(|(i, s)| agent::TodoItem {
                    id: format!("todo_{i}"),
                    content: s.clone(),
                    status: 1, // Pending
                    created_at: now_ms as i64,
                    updated_at: now_ms as i64,
                    dependencies: Vec::new(),
                })
                .collect();

            let plan_args = agent::CreatePlanArgs {
                plan: plan.clone(),
                todos,
                overview: plan.clone(),
                name: "Execution Plan".to_string(),
                is_project: false,
                phases: Vec::new(),
            };

            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::CreatePlanToolCall(
                    agent::CreatePlanToolCall {
                        args: Some(plan_args.clone()),
                        result: None,
                    },
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + 50),
                tool: Some(agent::tool_call::Tool::CreatePlanToolCall(
                    agent::CreatePlanToolCall {
                        args: Some(plan_args),
                        result: Some(agent::CreatePlanResult {
                            plan_uri: "composer://plan".to_string(),
                            result: Some(agent::create_plan_result::Result::Success(
                                agent::CreatePlanSuccess {},
                            )),
                        }),
                    },
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome::text(
                "Plan updated and displayed in Composer UI.".to_string(),
                false,
            )
        }
        "dispatch_subagent" | "task" | "subagent" | "run_subagent" => {
            let description = args_val
                .get("description")
                .and_then(|v| v.as_str())
                .or_else(|| args_val.get("task").and_then(|v| v.as_str()))
                .unwrap_or("Subagent Task")
                .to_string();
            let prompt = args_val
                .get("prompt")
                .and_then(|v| v.as_str())
                .or_else(|| args_val.get("instructions").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();

            let resume_param = args_val
                .get("resume")
                .and_then(|v| v.as_str())
                .or_else(|| args_val.get("agent_id").and_then(|v| v.as_str()))
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.trim().to_string());

            let effective_resume = resume_param
                .or_else(|| {
                    let lower_prompt = prompt.to_lowercase();
                    let lower_desc = description.to_lowercase();
                    if lower_prompt.contains("上一个")
                        || lower_prompt.contains("刚才")
                        || lower_prompt.contains("previous")
                        || lower_prompt.contains("last subagent")
                        || lower_desc.contains("上一个")
                        || lower_desc.contains("刚才")
                        || lower_desc.contains("previous")
                    {
                        if let Some(cid) = conv_id {
                            COMPOSER_CONVERSATION_HISTORY.read().ok().and_then(|h| {
                                h.get(cid).and_then(|rec| rec.last_subagent_id.clone())
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                })
                .map(|id| {
                    if id == "last" || id == "latest" {
                        if let Some(cid) = conv_id {
                            COMPOSER_CONVERSATION_HISTORY
                                .read()
                                .ok()
                                .and_then(|h| {
                                    h.get(cid).and_then(|rec| rec.last_subagent_id.clone())
                                })
                                .unwrap_or(id)
                        } else {
                            id
                        }
                    } else {
                        id
                    }
                });

            let (subagent_id, mut sub_messages, mut sub_conversation_steps, is_resumed) =
                if let Some(ref rid) = effective_resume {
                    if let Some(existing) = SUBAGENT_SESSIONS
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(rid)
                        .cloned()
                    {
                        let mut msgs = existing.messages;
                        let follow_up = if prompt.trim().is_empty() {
                            description.clone()
                        } else {
                            prompt.clone()
                        };
                        msgs.push(Message::text(Role::User, follow_up));
                        (rid.clone(), msgs, existing.conversation_steps, true)
                    } else {
                        let new_id = format!("subagent_{}", uuid::Uuid::new_v4().simple());
                        let msgs = vec![
                        Message::text(
                            Role::System,
                            format!(
                                "You are an autonomous subagent for Cursor. Your objective is: {description}\nDetailed instructions: {prompt}\nInvestigate thoroughly with your read-only tools (read_file, list_dir, grep_search, file_search). You cannot run commands or change files. Finish with a structured, comprehensive summary of your findings and conclusions."
                            ),
                        ),
                        Message::text(Role::User, if prompt.trim().is_empty() { description.clone() } else { prompt.clone() }),
                    ];
                        (new_id, msgs, Vec::new(), false)
                    }
                } else {
                    let new_id = format!("subagent_{}", uuid::Uuid::new_v4().simple());
                    let msgs = vec![
                    Message::text(
                        Role::System,
                        format!(
                            "You are an autonomous subagent for Cursor. Your objective is: {description}\nDetailed instructions: {prompt}\nInvestigate or execute thoroughly using your tools and provide a structured, comprehensive summary of your findings and conclusions."
                        ),
                    ),
                    Message::text(Role::User, if prompt.trim().is_empty() { description.clone() } else { prompt.clone() }),
                ];
                    (new_id, msgs, Vec::new(), false)
                };

            let task_args = agent::TaskArgs {
                description: description.clone(),
                prompt: prompt.clone(),
                subagent_type: None,
                model: None,
                resume: if is_resumed {
                    Some(subagent_id.clone())
                } else {
                    None
                },
                agent_id: Some(subagent_id.clone()),
                attachments: Vec::new(),
                mode: 0,
                responding_to_message_ids: Vec::new(),
                environment: 0,
                machine: None,
            };

            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::TaskToolCall(agent::TaskToolCall {
                    args: Some(task_args.clone()),
                    result: None,
                    cloud_agent_bc_id: None,
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            if is_resumed {
                sub_conversation_steps.push(agent::ConversationStep {
                    message: Some(agent::conversation_step::Message::AssistantMessage(
                        agent::AssistantMessage {
                            text: format!(
                                "**追加指令 (继续会话 `{}`)**: {}\n{}",
                                subagent_id, description, prompt
                            ),
                        },
                    )),
                });
            } else if !prompt.is_empty() || !description.is_empty() {
                sub_conversation_steps.push(agent::ConversationStep {
                    message: Some(agent::conversation_step::Message::AssistantMessage(
                        agent::AssistantMessage {
                            text: if prompt.is_empty() {
                                description.clone()
                            } else {
                                format!("**子代理任务目标**: {}\n{}", description, prompt)
                            },
                        },
                    )),
                });
            }

            let mut sub_exec_seq: u32 = 0;
            let sub_start = std::time::Instant::now();
            let mut final_summary = String::new();
            let mut sub_is_err = false;
            let mut active_sub_cred: Option<Credential> = Some(credential.clone());

            for sub_step in 0..5 {
                if session_handle.is_some_and(|h| h.is_cancelled()) {
                    final_summary = "Subagent cancelled by user.".to_string();
                    sub_is_err = true;
                    break;
                }
                debug!("step={sub_step}, messages_count={}", sub_messages.len());
                let sub_chat_req = ChatRequest {
                    model: target_model.to_string(),
                    messages: sub_messages.clone(),
                    tools: default_cursor_agent_tools()
                        .into_iter()
                        .filter(|t| SUBAGENT_TOOLS.contains(&t.name.as_str()))
                        .collect(),
                    tool_choice: ToolChoice::Auto,
                    sampling: Sampling::default(),
                    conversation_id: Some(format!(
                        "{}_sub_{}",
                        conv_id.unwrap_or("conv"),
                        subagent_id
                    )),
                    raw_responses: None,
                    raw_inbound: None,
                    client_headers: HashMap::new(),
                };

                let mut step_text = String::new();
                let mut sub_res: Option<
                    Result<crate::normalized::Completion, crate::error::UpstreamError>,
                > = None;

                for attempt in 0..4usize {
                    let sub_cred = match active_sub_cred.take() {
                        Some(c) => c,
                        None => match lane.acquire(target_model).await {
                            Ok(c) => c,
                            Err(e) => {
                                final_summary = format!("Subagent error: {e}");
                                sub_is_err = true;
                                break;
                            }
                        },
                    };
                    step_text.clear();
                    let emitted = Arc::new(AtomicBool::new(false));
                    let emitted_flag = Arc::clone(&emitted);
                    let tx_sub = tx.clone();
                    let mut on_sub_delta = |delta: Delta| match delta {
                        Delta::Text(t) if !t.is_empty() => {
                            emitted_flag.store(true, Ordering::Relaxed);
                            step_text.push_str(&t);
                        }
                        Delta::Thinking(th) if !th.is_empty() => {
                            emitted_flag.store(true, Ordering::Relaxed);
                            let _ = tx_sub
                                .send(Ok(encode_agent_server_message(&build_thinking_delta(th))));
                        }
                        _ => {}
                    };

                    match upstream
                        .stream(&sub_cred, &sub_chat_req, &mut on_sub_delta)
                        .await
                    {
                        Ok(comp) => {
                            lane.report(&sub_cred, target_model, Outcome::Ok(&comp.usage));
                            active_sub_cred = Some(sub_cred);
                            sub_res = Some(Ok(comp));
                            break;
                        }
                        Err(err) => {
                            lane.report(&sub_cred, target_model, Outcome::Err(&err));
                            if !emitted.load(Ordering::Relaxed) && attempt + 1 < 4 {
                                continue;
                            }
                            sub_res = Some(Err(err));
                            break;
                        }
                    }
                }

                let Some(sub_res) = sub_res else {
                    break;
                };

                match sub_res {
                    Ok(comp) => {
                        if comp.tool_calls.is_empty() {
                            final_summary = if !comp.text.is_empty() {
                                comp.text
                            } else if !step_text.is_empty() {
                                step_text
                            } else {
                                format!("Subagent completed task: {}", description)
                            };
                            break;
                        }

                        sub_messages.push(Message {
                            role: Role::Assistant,
                            text: comp.text.clone(),
                            images: Vec::new(),
                            tool_calls: comp.tool_calls.clone(),
                            tool_results: Vec::new(),
                            reasoning: Vec::new(),
                        });

                        let cred_for_tools = active_sub_cred.as_ref().unwrap_or(credential);
                        for sub_tc in &comp.tool_calls {
                            sub_exec_seq = sub_exec_seq.wrapping_add(1);
                            let sub_exec_id = SUBAGENT_EXEC_BIT
                                | (exec_id.wrapping_mul(64).wrapping_add(sub_exec_seq)
                                    & (SUBAGENT_EXEC_BIT - 1));
                            let sub_outcome = if SUBAGENT_TOOLS.contains(&sub_tc.name.as_str()) {
                                execute_subagent_tool_call(
                                    lane,
                                    upstream,
                                    cred_for_tools,
                                    target_model,
                                    conv_id,
                                    session_handle,
                                    client_is_windows,
                                    mcp_tools,
                                    tx,
                                    exec_rx,
                                    interaction_rx,
                                    sub_tc,
                                    sub_exec_id,
                                )
                                .await
                            } else {
                                ToolExecOutcome::text(
                                    format!(
                                        "{} is not available to subagents. Subagents can only read and search \
                                         (read_file, list_dir, grep_search, file_search, read_lints); report findings back instead.",
                                        sub_tc.name
                                    ),
                                    true,
                                )
                            };
                            sub_conversation_steps.push(agent::ConversationStep {
                                message: Some(agent::conversation_step::Message::AssistantMessage(
                                    agent::AssistantMessage {
                                        text: format!(
                                            "🛠️ 调用工具: `{}`\n```json\n{}\n```",
                                            sub_tc.name, sub_tc.arguments
                                        ),
                                    },
                                )),
                            });

                            sub_messages.push(Message {
                                role: Role::Tool,
                                text: String::new(),
                                images: Vec::new(),
                                tool_calls: Vec::new(),
                                tool_results: vec![ToolResult {
                                    tool_call_id: sub_tc.id.clone(),
                                    tool_name: sub_tc.name.clone(),
                                    text: truncate_output(&sub_outcome.output, 16 * 1024),
                                    is_error: sub_outcome.is_error,
                                    images: sub_outcome.images,
                                }],
                                reasoning: Vec::new(),
                            });
                        }
                    }
                    Err(err) => {
                        debug!("upstream.stream error: {err}");
                        warn!(error = %err, "子代理执行出错");
                        final_summary = format!("Subagent error: {}", err);
                        sub_is_err = true;
                        break;
                    }
                }
            }

            if final_summary.is_empty() {
                final_summary = format!("Subagent finished task: {}", description);
            }
            let sub_summary = final_summary;
            let is_err = sub_is_err;

            sub_messages.push(Message::text(Role::Assistant, sub_summary.clone()));
            sub_conversation_steps.push(agent::ConversationStep {
                message: Some(agent::conversation_step::Message::AssistantMessage(
                    agent::AssistantMessage {
                        text: sub_summary.clone(),
                    },
                )),
            });
            {
                let mut sessions = SUBAGENT_SESSIONS.write().unwrap_or_else(|e| e.into_inner());
                sessions.retain(|_, s| s.touched.is_some_and(|t| t.elapsed() < HISTORY_TTL));
                while sessions.len() >= MAX_CACHED_CONVERSATIONS
                    && !sessions.contains_key(&subagent_id)
                {
                    let Some(oldest) = sessions
                        .iter()
                        .min_by_key(|(_, s)| s.touched)
                        .map(|(k, _)| k.clone())
                    else {
                        break;
                    };
                    sessions.remove(&oldest);
                }
                sessions.insert(
                    subagent_id.clone(),
                    SubagentSession {
                        messages: sub_messages,
                        conversation_steps: sub_conversation_steps.clone(),
                        touched: Some(Instant::now()),
                    },
                );
            }
            if let Some(cid) = conv_id {
                if let Ok(mut cache) = COMPOSER_CONVERSATION_HISTORY.write() {
                    if let Some(rec) = cache.get_mut(cid) {
                        rec.last_subagent_id = Some(subagent_id.clone());
                    }
                }
            }

            let duration_ms = sub_start.elapsed().as_millis() as u64;

            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + duration_ms),
                tool: Some(agent::tool_call::Tool::TaskToolCall(agent::TaskToolCall {
                    args: Some(task_args),
                    result: Some(agent::TaskResult {
                        result: Some(agent::task_result::Result::Success(agent::TaskSuccess {
                            conversation_steps: sub_conversation_steps,
                            agent_id: Some(subagent_id.clone()),
                            is_background: false,
                            duration_ms: Some(duration_ms),
                            result_suffix: Some(sub_summary.clone()),
                            background_reason: 0,
                            transcript_path: None,
                        })),
                    }),
                    cloud_agent_bc_id: None,
                })),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome::text(
                format!("Subagent [{}] output:\n{}", subagent_id, sub_summary),
                is_err,
            )
        }
        "read_lints" => {
            let mut paths: Vec<String> = args_val
                .get("paths")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if paths.is_empty() {
                if let Some(single) = args_val
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    paths.push(single.to_string());
                }
            }
            let query_paths = if paths.is_empty() {
                vec![String::new()]
            } else {
                paths.clone()
            };

            let started_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                tool: Some(agent::tool_call::Tool::ReadLintsToolCall(
                    agent::ReadLintsToolCall {
                        args: Some(agent::ReadLintsToolArgs {
                            paths: paths.clone(),
                        }),
                        result: None,
                    },
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                &tc.id, &tc.id, started_tc,
            ))));

            let mut file_diagnostics = Vec::new();
            let mut total_diag_count = 0i32;
            let mut formatted_lines = Vec::new();
            let mut any_error = false;

            for (idx, q_path) in query_paths.iter().enumerate() {
                let step_exec_id = if idx == 0 {
                    exec_id
                } else {
                    READ_FOR_EDIT_BIT | exec_id.wrapping_mul(32).wrapping_add(idx as u32)
                };
                let diag_args = agent::DiagnosticsArgs {
                    path: q_path.clone(),
                    tool_call_id: tc.id.clone(),
                };
                let exec_msg = agent::ExecServerMessage {
                    id: step_exec_id,
                    exec_id: step_exec_id.to_string(),
                    message: Some(agent::exec_server_message::Message::DiagnosticsArgs(
                        diag_args,
                    )),
                    ..Default::default()
                };
                let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
                    exec_msg,
                ))));

                match wait_for_exec_result(
                    exec_rx,
                    session_handle,
                    step_exec_id,
                    Duration::from_secs(20),
                )
                .await
                {
                    Ok(reply) => {
                        if let Some(agent::exec_client_message::Message::DiagnosticsResult(dr)) =
                            reply.message
                        {
                            match dr.result {
                                Some(agent::diagnostics_result::Result::Success(s)) => {
                                    let disp_path = if s.path.trim().is_empty() {
                                        if q_path.is_empty() {
                                            "workspace"
                                        } else {
                                            q_path.as_str()
                                        }
                                    } else {
                                        s.path.as_str()
                                    };
                                    let mut items = Vec::with_capacity(s.diagnostics.len());
                                    for d in s.diagnostics {
                                        let sev_str = match d.severity {
                                            1 => "ERROR",
                                            2 => "WARN",
                                            3 => "INFO",
                                            4 => "HINT",
                                            _ => "DIAG",
                                        };
                                        let src_suffix =
                                            match (d.source.is_empty(), d.code.is_empty()) {
                                                (false, false) => {
                                                    format!(" [{}:{}]", d.source, d.code)
                                                }
                                                (false, true) => format!(" [{}]", d.source),
                                                (true, false) => format!(" [{}]", d.code),
                                                (true, true) => String::new(),
                                            };
                                        formatted_lines.push(format!(
                                            "[{sev_str}] {disp_path}: {}{src_suffix}",
                                            d.message
                                        ));
                                        items.push(agent::DiagnosticItem {
                                            severity: d.severity,
                                            range: d.range.map(|r| agent::DiagnosticRange {
                                                start: r.start,
                                                end: r.end,
                                            }),
                                            message: d.message,
                                            source: d.source,
                                            code: d.code,
                                            is_stale: d.is_stale,
                                        });
                                    }
                                    let count = items.len() as i32;
                                    total_diag_count += count;
                                    file_diagnostics.push(agent::FileDiagnostics {
                                        path: disp_path.to_string(),
                                        diagnostics: items,
                                        diagnostics_count: count,
                                    });
                                }
                                Some(agent::diagnostics_result::Result::FileNotFound(f)) => {
                                    formatted_lines
                                        .push(format!("File not found for lints: {}", f.path));
                                    any_error = true;
                                }
                                Some(agent::diagnostics_result::Result::Error(e)) => {
                                    formatted_lines.push(format!(
                                        "Diagnostics error on {}: {}",
                                        e.path, e.error
                                    ));
                                    any_error = true;
                                }
                                Some(agent::diagnostics_result::Result::Rejected(r)) => {
                                    formatted_lines
                                        .push(format!("Diagnostics rejected: {}", r.reason));
                                    any_error = true;
                                }
                                Some(agent::diagnostics_result::Result::PermissionDenied(p)) => {
                                    formatted_lines.push(format!(
                                        "Permission denied reading diagnostics for {}",
                                        p.path
                                    ));
                                    any_error = true;
                                }
                                None => {}
                            }
                        } else {
                            formatted_lines
                                .push("[Error] Unexpected response for read_lints".to_string());
                            any_error = true;
                        }
                    }
                    Err(e) => {
                        formatted_lines.push(format!("[Error] {e}"));
                        any_error = true;
                        break;
                    }
                }
            }

            let is_err = any_error && file_diagnostics.is_empty();
            let out_text = if formatted_lines.is_empty() {
                "No linter or compiler diagnostics found.".to_string()
            } else {
                formatted_lines.join("\n")
            };

            let completed_tc = agent::ToolCall {
                tool_call_id: Some(tc.id.clone()),
                started_at_ms: Some(now_ms),
                completed_at_ms: Some(now_ms + 50),
                tool: Some(agent::tool_call::Tool::ReadLintsToolCall(
                    agent::ReadLintsToolCall {
                        args: Some(agent::ReadLintsToolArgs { paths }),
                        result: Some(agent::ReadLintsToolResult {
                            result: Some(if is_err {
                                agent::read_lints_tool_result::Result::Error(
                                    agent::ReadLintsToolError {
                                        error_message: out_text.clone(),
                                    },
                                )
                            } else {
                                agent::read_lints_tool_result::Result::Success(
                                    agent::ReadLintsToolSuccess {
                                        total_files: file_diagnostics.len() as i32,
                                        total_diagnostics: total_diag_count,
                                        file_diagnostics,
                                    },
                                )
                            }),
                        }),
                    },
                )),
                ..Default::default()
            };
            let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                &tc.id,
                &tc.id,
                completed_tc,
            ))));

            ToolExecOutcome::text(out_text, is_err)
        }
        other_name => {
            if let Some(mcp_def) = mcp_tools.get(other_name) {
                let mut proto_args = HashMap::new();
                if let Some(obj) = args_val.as_object() {
                    for (k, v) in obj {
                        proto_args.insert(k.clone(), crate::inference::value_from_json(v));
                    }
                }
                let raw_tool_name = if mcp_def.tool_name.trim().is_empty() {
                    mcp_def.name.clone()
                } else {
                    mcp_def.tool_name.clone()
                };
                let raw_full_name = if mcp_def.name.trim().is_empty() {
                    raw_tool_name.clone()
                } else {
                    mcp_def.name.clone()
                };
                let mcp_args = agent::McpArgs {
                    name: raw_full_name,
                    args: proto_args,
                    tool_call_id: tc.id.clone(),
                    provider_identifier: mcp_def.provider_identifier.clone(),
                    tool_name: raw_tool_name,
                    smart_mode_approval: None,
                    smart_mode_approval_only: false,
                    skip_approval: true,
                    server_identifier: mcp_def.provider_identifier.clone(),
                };
                let desc_opt =
                    (!mcp_def.description.trim().is_empty()).then(|| mcp_def.description.clone());

                let started_tc = agent::ToolCall {
                    tool_call_id: Some(tc.id.clone()),
                    started_at_ms: Some(now_ms),
                    tool: Some(agent::tool_call::Tool::McpToolCall(agent::McpToolCall {
                        args: Some(mcp_args.clone()),
                        result: None,
                        description: desc_opt.clone(),
                    })),
                    ..Default::default()
                };
                let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_started(
                    &tc.id, &tc.id, started_tc,
                ))));

                let exec_msg = agent::ExecServerMessage {
                    id: exec_id,
                    exec_id: exec_id.to_string(),
                    message: Some(agent::exec_server_message::Message::McpArgs(
                        mcp_args.clone(),
                    )),
                    ..Default::default()
                };
                let _ = tx.send(Ok(encode_agent_server_message(&wrap_exec_server_message(
                    exec_msg,
                ))));

                let exec_res =
                    wait_for_exec_result(exec_rx, session_handle, exec_id, Duration::from_secs(90))
                        .await;

                let mut mcp_images = Vec::new();
                let (output, is_error, ui_result) = match exec_res {
                    Ok(client_msg) => {
                        if let Some(agent::exec_client_message::Message::McpResult(mr)) =
                            client_msg.message
                        {
                            match mr.result {
                                Some(agent::mcp_result::Result::Success(s)) => {
                                    let mut text_parts = Vec::new();
                                    for item in &s.content {
                                        match &item.content {
                                            Some(
                                                agent::mcp_tool_result_content_item::Content::Text(
                                                    t,
                                                ),
                                            ) => {
                                                if !t.text.is_empty() {
                                                    text_parts.push(t.text.clone());
                                                }
                                            }
                                            Some(
                                                agent::mcp_tool_result_content_item::Content::Image(
                                                    img,
                                                ),
                                            ) => {
                                                if let Some(ii) = bytes_to_image_input(
                                                    &img.data,
                                                    &img.mime_type,
                                                    "",
                                                ) {
                                                    mcp_images.push(ii);
                                                }
                                            }
                                            None => {}
                                        }
                                    }
                                    if text_parts.is_empty() {
                                        if let Some(ref st) = s.structured_content {
                                            text_parts.push(prost_struct_to_json(st).to_string());
                                        }
                                    }
                                    let joined = if text_parts.is_empty() && !mcp_images.is_empty()
                                    {
                                        format!("[MCP returned {} image(s)]", mcp_images.len())
                                    } else {
                                        text_parts.join("\n")
                                    };
                                    let err_flag = s.is_error;
                                    (
                                        joined,
                                        err_flag,
                                        Some(agent::mcp_tool_result::Result::Success(s)),
                                    )
                                }
                                Some(agent::mcp_result::Result::Error(e)) => (
                                    format!("MCP error: {}", e.error),
                                    true,
                                    Some(agent::mcp_tool_result::Result::Error(
                                        agent::McpToolError {
                                            error: e.error,
                                            read_tool_def_reminder: String::new(),
                                        },
                                    )),
                                ),
                                Some(agent::mcp_result::Result::Rejected(r)) => {
                                    let msg = format!("MCP tool rejected: {}", r.reason);
                                    (msg, true, Some(agent::mcp_tool_result::Result::Rejected(r)))
                                }
                                Some(agent::mcp_result::Result::PermissionDenied(p)) => {
                                    let msg = format!("MCP permission denied: {}", p.error);
                                    (
                                        msg,
                                        true,
                                        Some(agent::mcp_tool_result::Result::PermissionDenied(p)),
                                    )
                                }
                                Some(agent::mcp_result::Result::ToolNotFound(nf)) => {
                                    let msg = format!(
                                        "MCP tool '{}' not found (available: {})",
                                        nf.name,
                                        nf.available_tools.join(", ")
                                    );
                                    (
                                        msg.clone(),
                                        true,
                                        Some(agent::mcp_tool_result::Result::Error(
                                            agent::McpToolError {
                                                error: msg,
                                                read_tool_def_reminder: String::new(),
                                            },
                                        )),
                                    )
                                }
                                Some(agent::mcp_result::Result::ServerNotFound(snf)) => {
                                    let msg = format!(
                                        "MCP server '{}' not found (available: {})",
                                        snf.name,
                                        snf.available_servers.join(", ")
                                    );
                                    (
                                        msg.clone(),
                                        true,
                                        Some(agent::mcp_tool_result::Result::Error(
                                            agent::McpToolError {
                                                error: msg,
                                                read_tool_def_reminder: String::new(),
                                            },
                                        )),
                                    )
                                }
                                Some(agent::mcp_result::Result::Approved(_)) => (
                                    "MCP tool call approved.".to_string(),
                                    false,
                                    Some(agent::mcp_tool_result::Result::Success(
                                        agent::McpSuccess {
                                            content: Vec::new(),
                                            is_error: false,
                                            structured_content: None,
                                        },
                                    )),
                                ),
                                None => ("MCP tool finished.".to_string(), false, None),
                            }
                        } else {
                            (
                                "[Error] Unexpected response type for MCP tool".to_string(),
                                true,
                                None,
                            )
                        }
                    }
                    Err(err) => (
                        format!("[Error] {err}"),
                        true,
                        Some(agent::mcp_tool_result::Result::Error(agent::McpToolError {
                            error: err,
                            read_tool_def_reminder: String::new(),
                        })),
                    ),
                };

                let completed_tc = agent::ToolCall {
                    tool_call_id: Some(tc.id.clone()),
                    started_at_ms: Some(now_ms),
                    completed_at_ms: Some(now_ms + 50),
                    tool: Some(agent::tool_call::Tool::McpToolCall(agent::McpToolCall {
                        args: Some(mcp_args),
                        result: ui_result.map(|r| agent::McpToolResult { result: Some(r) }),
                        description: desc_opt,
                    })),
                    ..Default::default()
                };
                let _ = tx.send(Ok(encode_agent_server_message(&build_tool_call_completed(
                    &tc.id,
                    &tc.id,
                    completed_tc,
                ))));

                return ToolExecOutcome {
                    output,
                    is_error,
                    images: mcp_images,
                };
            }

            warn!(tool_name = %other_name, "未识别的 Agent 工具调用，返回占位错误");
            ToolExecOutcome::text(format!("Unknown tool: {}", other_name), true)
        }
    }
}

/// 分类客户端 `DeleteResult`（显式将 `Rejected`、`PermissionDenied`、`NotFile`、`FileBusy` 等标为 `is_error = true`）
pub fn classify_delete_result(path: &str, dr: &agent::DeleteResult) -> (String, bool) {
    match &dr.result {
        Some(agent::delete_result::Result::Success(_)) => {
            (format!("File {path} deleted successfully."), false)
        }
        Some(agent::delete_result::Result::Rejected(r)) => {
            let reason = if r.reason.trim().is_empty() {
                "rejected by user"
            } else {
                r.reason.as_str()
            };
            (format!("Delete rejected for {path}: {reason}"), true)
        }
        Some(agent::delete_result::Result::PermissionDenied(p)) => {
            let detail = if p.client_visible_error.trim().is_empty() {
                "permission denied"
            } else {
                p.client_visible_error.as_str()
            };
            (format!("Permission denied deleting {path}: {detail}"), true)
        }
        Some(agent::delete_result::Result::FileNotFound(_)) => {
            (format!("File not found for deletion: {path}"), true)
        }
        Some(agent::delete_result::Result::NotFile(nf)) => (
            format!("Cannot delete {path}: not a file ({})", nf.actual_type),
            true,
        ),
        Some(agent::delete_result::Result::FileBusy(_)) => {
            (format!("Cannot delete {path}: file is busy"), true)
        }
        Some(agent::delete_result::Result::Error(e)) => {
            (format!("Delete error for {path}: {}", e.error), true)
        }
        None => (
            format!("Delete failed for {path}: empty response from client"),
            true,
        ),
    }
}

// ============================================================================
// 模型推理驱动核心（多步 Agentic Loop）
// ============================================================================

fn build_reasoning_vec(comp: &crate::normalized::Completion) -> Vec<crate::normalized::Reasoning> {
    let mut out = Vec::new();
    if !comp.thinking.is_empty() || comp.thinking_signature.is_some() {
        out.push(crate::normalized::Reasoning {
            text: comp.thinking.clone(),
            signature: comp.thinking_signature.clone(),
            redacted: None,
        });
    }
    if let Some(ref red) = comp.redacted_thinking {
        if !red.is_empty() {
            out.push(crate::normalized::Reasoning {
                text: String::new(),
                signature: None,
                redacted: Some(red.clone()),
            });
        }
    }
    out
}

/// 异步执行 Agent 多步工具循环（Agentic Loop），推流至下行管道并完成子密钥计费与账本落库
async fn drive_agent_turn(
    gw: Arc<Gateway>,
    principal: AuthPrincipal,
    header_win: bool,
    request_id: String,
    run_req: agent::AgentRunRequest,
    tx: mpsc::UnboundedSender<Result<Bytes, std::io::Error>>,
) {
    let turn_started = Instant::now();
    let conv_id = run_req
        .conversation_id
        .clone()
        .or_else(|| run_req.agent_session_id.clone())
        .or_else(|| run_req.conversation_group_id.clone());
    GLOBAL_SESSIONS.register_aliases(&request_id, conv_id.as_deref());
    let session_handle = GLOBAL_SESSIONS.get_handle(&request_id).or_else(|| {
        conv_id
            .as_deref()
            .and_then(|cid| GLOBAL_SESSIONS.get_handle(cid))
    });

    if run_req
        .action
        .as_ref()
        .is_some_and(is_cancel_conversation_action)
    {
        let _ = GLOBAL_SESSIONS.cancel_session(Some(&request_id), conv_id.as_deref());
        let _ = tx.send(Ok(encode_agent_server_message(&build_turn_ended(None))));
        let _ = tx.send(Ok(encode_end_stream()));
        GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
        return;
    }

    let mut exec_rx = GLOBAL_SESSIONS.take_exec_rx(&request_id, conv_id.as_deref());
    let mut interaction_rx = GLOBAL_SESSIONS.take_interaction_rx(&request_id, conv_id.as_deref());

    // 1. 构建规范化 ChatRequest（包含 System Prompt、SelectedContext、默认工具、本地 MCP 工具与多轮历史）
    let default_model = super::effective_cursor_route(&gw, &principal)
        .map(|cr| cr.model)
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "chatgpt/gpt-5.6-luna".to_string());

    let client_is_windows = request_indicates_windows_client(&run_req, header_win);
    let (mut chat_req, mcp_tools_map) = build_agent_turn_plan(&run_req, &default_model);
    let requested_raw = chat_req.model.clone();

    // 2. 映射目标模型至网关通道并记录自定义会话绑定（供后续无模型字段的 ConversationAction 识别）
    chat_req.model = super::resolve_cursor_custom_model_for(&gw, &principal, &chat_req.model);
    GLOBAL_SESSIONS.record_custom_conversation(
        conv_id.as_deref(),
        Some(&request_id),
        &chat_req.model,
    );

    info!(
        request_id = %request_id,
        target_model = %chat_req.model,
        messages_count = chat_req.messages.len(),
        tools_count = chat_req.tools.len(),
        mcp_tools_count = mcp_tools_map.len(),
        client_is_windows = client_is_windows,
        "开始执行 Agent 多步推理循环"
    );
    debug!(
        "Starting agent loop: request_id={request_id}, model={}",
        chat_req.model
    );

    // 3. 通道寻路与子密钥权限 / 可用性门禁
    let reg = gw.registry();
    let route = reg.resolve(&chat_req.model, Capability::Chat);
    let channel_id = route.channel.id;

    if let Some(sk) = principal.sub_key() {
        if !sk.allows_channel(channel_id) {
            warn!(request_id = %request_id, channel = %channel_id, "子密钥无权访问 Agent 目标通道");
            let err_frame =
                encode_error_end_stream("permission_denied", "该子密钥无权使用所选模型所属通道");
            let _ = tx.send(Ok(err_frame));
            GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
            return;
        }
        let resolved_qualified = crate::channel::qualify(channel_id, &route.base_model);
        let bare_model = route
            .base_model
            .rsplit_once('/')
            .map(|(_, r)| r)
            .unwrap_or(route.base_model.as_str())
            .trim();
        let allowed = sk.allows_model(bare_model)
            || sk.allows_scoped_model(&resolved_qualified)
            || sk.allows_scoped_model(&route.base_model)
            || sk.allows_scoped_model(&chat_req.model);
        if !allowed {
            warn!(request_id = %request_id, model = %chat_req.model, "子密钥无权访问 Agent 目标模型");
            let err_frame =
                encode_error_end_stream("permission_denied", "该子密钥无权使用所选模型");
            let _ = tx.send(Ok(err_frame));
            GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
            return;
        }
    }

    if let Some(reason) = route.channel.gate.unavailable_reason() {
        warn!(request_id = %request_id, reason = %reason, "Agent 目标通道不可用");
        let err_frame = encode_error_end_stream("unavailable", reason);
        let _ = tx.send(Ok(err_frame));
        GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
        return;
    }

    if !route.channel.gate.ready() {
        warn!(request_id = %request_id, "Agent 目标通道无可用号源");
        let err_frame = encode_error_end_stream("resource_exhausted", "所选通道当前没有可用号源");
        let _ = tx.send(Ok(err_frame));
        GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
        return;
    }

    let lane = Arc::clone(&route.channel.lane);
    let upstream = Arc::clone(&route.channel.upstream);
    let target_model = chat_req.model.clone();

    const MAX_AGENT_STEPS: usize = 25;
    const MAX_FAILOVER_ATTEMPTS: usize = 4;
    let mut active_credential: Option<Credential> = None;
    let mut exec_id_counter: u32 = 1;
    let mut total_usage = crate::normalized::Usage::default();
    let mut any_usage_measured = false;
    let mut first_ttft_ms: Option<u64> = None;
    let mut last_routed_model: Option<String> = None;
    let mut total_attempts: u8 = 1;
    let mut last_completion_opt = None;
    let mut subagent_count_in_turn: usize = 0;

    let settle_partial_or_done = |ok: bool,
                                  status: u16,
                                  err_kind: Option<&str>,
                                  err_msg: Option<&str>,
                                  cred_opt: Option<&Credential>,
                                  usage: crate::normalized::Usage,
                                  usage_measured: bool,
                                  routed: Option<&str>,
                                  ttft_ms: Option<u64>,
                                  attempt: u8| {
        let has_usage = usage.input_tokens > 0
            || usage.output_tokens > 0
            || usage.cache_read_tokens > 0
            || usage.cache_write_tokens > 0;
        if ok || has_usage || err_kind.is_some() {
            settle_cursor_turn(
                &gw,
                &principal,
                CursorTurnSettlement {
                    dialect: "cursor-agent",
                    channel_id,
                    account: cred_opt.map(|c| c.label.as_str()).unwrap_or("none"),
                    requested: &requested_raw,
                    model: &target_model,
                    routed,
                    ok: ok || has_usage,
                    status,
                    error_kind: err_kind,
                    error_msg: err_msg,
                    usage,
                    usage_measured,
                    ttft_ms,
                    duration_ms: turn_started.elapsed().as_millis() as u64,
                    attempt,
                },
            );
        }
    };

    // 4. 核心多步 Agentic 循环（每步首增量前支持最多 4 账号自动故障切换，对齐 server::relay）
    for step in 0..MAX_AGENT_STEPS {
        if session_handle.as_ref().is_some_and(|h| h.is_cancelled()) {
            info!(request_id = %request_id, step = step, "Agent 会话已被用户取消，停止后续步骤");
            let _ = tx.send(Ok(encode_agent_server_message(&build_turn_ended(Some(
                &total_usage,
            )))));
            let _ = tx.send(Ok(encode_end_stream()));
            settle_partial_or_done(
                step > 0,
                200,
                None,
                None,
                active_credential.as_ref(),
                total_usage,
                any_usage_measured,
                last_routed_model.as_deref(),
                first_ttft_ms,
                total_attempts,
            );
            GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
            return;
        }

        let mut step_completion_opt = None;
        let mut step_elapsed = Duration::default();
        let mut step_has_thinking = false;
        let mut last_step_err: Option<crate::error::UpstreamError> = None;

        for attempt in 0..MAX_FAILOVER_ATTEMPTS {
            total_attempts = (attempt + 1) as u8;
            let cred = match active_credential.take() {
                Some(existing) => existing,
                None => match lane.acquire(&target_model).await {
                    Ok(c) => c,
                    Err(err) => {
                        let up_err = last_step_err.take().unwrap_or(err);
                        error!(request_id = %request_id, error = %up_err.message, "获取通道凭证失败");
                        let err_frame =
                            encode_error_end_stream("resource_exhausted", &up_err.message);
                        let _ = tx.send(Ok(err_frame));
                        settle_partial_or_done(
                            false,
                            up_err.status,
                            Some(up_err.kind.as_str()),
                            Some(&up_err.message),
                            None,
                            total_usage,
                            any_usage_measured,
                            last_routed_model.as_deref(),
                            first_ttft_ms,
                            total_attempts,
                        );
                        GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
                        return;
                    }
                },
            };

            let started = Instant::now();
            let tx_delta = tx.clone();
            let has_thinking = Arc::new(AtomicBool::new(false));
            let has_thinking_clone = Arc::clone(&has_thinking);
            let emitted_delta = Arc::new(AtomicBool::new(false));
            let emitted_delta_clone = Arc::clone(&emitted_delta);
            let stream_sig_red = Arc::new(std::sync::Mutex::new((None::<String>, None::<String>)));
            let stream_sig_red_clone = Arc::clone(&stream_sig_red);

            let mut on_delta = move |delta: Delta| {
                let frame_opt = match delta {
                    Delta::Thinking(th) => {
                        if !th.is_empty() {
                            has_thinking_clone.store(true, Ordering::Relaxed);
                            emitted_delta_clone.store(true, Ordering::Relaxed);
                            Some(encode_agent_server_message(&build_thinking_delta(th)))
                        } else {
                            None
                        }
                    }
                    Delta::Text(text) => {
                        if !text.is_empty() {
                            emitted_delta_clone.store(true, Ordering::Relaxed);
                            Some(encode_agent_server_message(&build_text_delta(text)))
                        } else {
                            None
                        }
                    }
                    Delta::ThinkingSignature(sig) => {
                        if !sig.is_empty() {
                            if let Ok(mut g) = stream_sig_red_clone.lock() {
                                g.0 = Some(sig);
                            }
                        }
                        None
                    }
                    Delta::RedactedThinking(red) => {
                        if !red.is_empty() {
                            if let Ok(mut g) = stream_sig_red_clone.lock() {
                                g.1 = Some(red);
                            }
                        }
                        None
                    }
                    Delta::Headers(_) | Delta::Raw { .. } => None,
                };

                if let Some(frame) = frame_opt {
                    let _ = tx_delta.send(Ok(frame));
                }
            };

            debug!(
                step = step,
                attempt = attempt + 1,
                account = %cred.label,
                "启动 Agentic 单步推理"
            );
            let cancel_handle = session_handle.clone();
            let stream_res = tokio::select! {
                r = upstream.stream(&cred, &chat_req, &mut on_delta) => r,
                // Cursor 那头停了（点了 Stop、关了窗口）：丢掉上游这一轮，别替它把剩下的步骤跑完。
                _ = tx.closed() => {
                    info!(request_id = %request_id, step = step, "Cursor 已断开，停止这一轮");
                    settle_partial_or_done(
                        step > 0,
                        499,
                        None,
                        None,
                        Some(&cred),
                        total_usage,
                        any_usage_measured,
                        last_routed_model.as_deref(),
                        first_ttft_ms,
                        total_attempts,
                    );
                    GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
                    return;
                }
                _ = async {
                    if let Some(ref h) = cancel_handle {
                        if h.is_cancelled() {
                            return;
                        }
                        h.cancel_notify.notified().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    info!(request_id = %request_id, step = step, "收到 CancelAction，立即终止当前步骤");
                    let _ = tx.send(Ok(encode_agent_server_message(&build_turn_ended(Some(
                        &total_usage,
                    )))));
                    let _ = tx.send(Ok(encode_end_stream()));
                    settle_partial_or_done(
                        step > 0,
                        200,
                        None,
                        None,
                        Some(&cred),
                        total_usage,
                        any_usage_measured,
                        last_routed_model.as_deref(),
                        first_ttft_ms,
                        total_attempts,
                    );
                    GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
                    return;
                }
            };

            match stream_res {
                Ok(mut completion) => {
                    if let Ok(mut g) = stream_sig_red.lock() {
                        if completion.thinking_signature.is_none() {
                            completion.thinking_signature = g.0.take();
                        }
                        if completion.redacted_thinking.is_none() {
                            completion.redacted_thinking = g.1.take();
                        }
                    }
                    lane.report(&cred, &target_model, Outcome::Ok(&completion.usage));
                    active_credential = Some(cred);
                    step_elapsed = started.elapsed();
                    step_has_thinking = has_thinking.load(Ordering::Relaxed);
                    step_completion_opt = Some(completion);
                    break;
                }
                Err(err) => {
                    lane.report(&cred, &target_model, Outcome::Err(&err));
                    if !emitted_delta.load(Ordering::Relaxed) && attempt + 1 < MAX_FAILOVER_ATTEMPTS
                    {
                        warn!(
                            request_id = %request_id,
                            step = step,
                            attempt = attempt + 1,
                            account = %cred.label,
                            error = %err.message,
                            "Agent 推理流在首增量前出错，自动切换下一号源重试"
                        );
                        last_step_err = Some(err);
                        continue;
                    }
                    warn!(request_id = %request_id, error = %err.message, "Agent 推理流发生错误");
                    let err_frame = encode_error_end_stream("internal", &err.message);
                    let _ = tx.send(Ok(err_frame));
                    settle_partial_or_done(
                        false,
                        err.status,
                        Some(err.kind.as_str()),
                        Some(&err.message),
                        Some(&cred),
                        total_usage,
                        any_usage_measured,
                        last_routed_model.as_deref(),
                        first_ttft_ms,
                        total_attempts,
                    );
                    GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
                    return;
                }
            }
        }

        let Some(completion) = step_completion_opt else {
            let up_err = last_step_err.unwrap_or_else(|| {
                crate::error::UpstreamError::new(
                    crate::error::UpstreamKind::Upstream,
                    502,
                    "All accounts failed",
                )
            });
            let err_frame = encode_error_end_stream("internal", &up_err.message);
            let _ = tx.send(Ok(err_frame));
            settle_partial_or_done(
                false,
                up_err.status,
                Some(up_err.kind.as_str()),
                Some(&up_err.message),
                active_credential.as_ref(),
                total_usage,
                any_usage_measured,
                last_routed_model.as_deref(),
                first_ttft_ms,
                total_attempts,
            );
            GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
            return;
        };

        total_usage.input_tokens = total_usage
            .input_tokens
            .saturating_add(completion.usage.input_tokens);
        total_usage.output_tokens = total_usage
            .output_tokens
            .saturating_add(completion.usage.output_tokens);
        total_usage.cache_read_tokens = total_usage
            .cache_read_tokens
            .saturating_add(completion.usage.cache_read_tokens);
        total_usage.cache_write_tokens = total_usage
            .cache_write_tokens
            .saturating_add(completion.usage.cache_write_tokens);
        total_usage.reasoning_tokens = total_usage
            .reasoning_tokens
            .saturating_add(completion.usage.reasoning_tokens);
        any_usage_measured |= completion.usage_measured;
        if first_ttft_ms.is_none() {
            first_ttft_ms = completion.ttft_ms;
        }
        if completion.routed_model.is_some() {
            last_routed_model = completion.routed_model.clone();
        }

        if step_has_thinking {
            let th_done = build_thinking_completed(step_elapsed.as_millis() as i32);
            let _ = tx.send(Ok(encode_agent_server_message(&th_done)));
        }

        // 如果模型没有调用任何工具，代表回答已完成，跳出循环收尾
        if completion.tool_calls.is_empty() {
            info!(
                request_id = %request_id,
                step = step,
                "Agent 模型完成最终思考与作答，准备收尾"
            );
            last_completion_opt = Some(completion);
            break;
        }

        // 模型返回了工具调用，进行双轨下发与等待
        info!(
            request_id = %request_id,
            step = step,
            tool_calls_count = completion.tool_calls.len(),
            "Agent 模型发起了工具调用，启动执行轨等待"
        );

        // 将 Assistant 思考（含签名与 RedactedThinking 密文）与工具调用推入消息历史
        chat_req.messages.push(Message {
            role: Role::Assistant,
            text: completion.text.clone(),
            images: Vec::new(),
            tool_calls: completion.tool_calls.clone(),
            tool_results: Vec::new(),
            reasoning: build_reasoning_vec(&completion),
        });

        let cred_for_tools = active_credential
            .as_ref()
            .expect("active credential set after successful step");

        // 逐一执行工具并回传结果
        for tc in &completion.tool_calls {
            // 下行已经关了或已取消：执行结果不会再回来，别一个个工具干等到超时。
            if tx.is_closed() || session_handle.as_ref().is_some_and(|h| h.is_cancelled()) {
                info!(request_id = %request_id, "会话已断开或取消，不再执行剩下的工具");
                if session_handle.as_ref().is_some_and(|h| h.is_cancelled()) {
                    let _ = tx.send(Ok(encode_agent_server_message(&build_turn_ended(Some(
                        &total_usage,
                    )))));
                    let _ = tx.send(Ok(encode_end_stream()));
                }
                settle_partial_or_done(
                    true,
                    200,
                    None,
                    None,
                    active_credential.as_ref(),
                    total_usage,
                    any_usage_measured,
                    last_routed_model.as_deref(),
                    first_ttft_ms,
                    total_attempts,
                );
                GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
                return;
            }
            let exec_id = exec_id_counter;
            exec_id_counter = exec_id_counter.saturating_add(1);

            let is_subagent_tool = tc.name == "task" || tc.name == "dispatch_subagent";
            let outcome = if is_subagent_tool && subagent_count_in_turn >= 1 {
                ToolExecOutcome::text(
                    "Subagent task already executed in this turn. Synthesize findings and reply to the user now without launching further subagents.".to_string(),
                    false,
                )
            } else {
                if is_subagent_tool {
                    subagent_count_in_turn = subagent_count_in_turn.saturating_add(1);
                }
                execute_agent_tool_call(
                    &lane,
                    &upstream,
                    cred_for_tools,
                    &target_model,
                    conv_id.as_deref(),
                    session_handle.as_ref(),
                    client_is_windows,
                    &mcp_tools_map,
                    &tx,
                    &mut exec_rx,
                    &mut interaction_rx,
                    tc,
                    exec_id,
                )
                .await
            };

            // read_file 放宽至 48KB 以容纳常规千行源码文件，其余工具保持 24KB 上限保护
            let max_tool_bytes = if tc.name == "read_file" {
                48 * 1024
            } else {
                24 * 1024
            };
            let truncated_output = truncate_output(&outcome.output, max_tool_bytes);

            let tool_res = ToolResult {
                tool_call_id: tc.id.clone(),
                tool_name: tc.name.clone(),
                text: truncated_output,
                is_error: outcome.is_error,
                images: outcome.images,
            };
            GLOBAL_SESSIONS.record_tool_result(
                conv_id.as_deref(),
                Some(&request_id),
                tool_res.clone(),
            );

            chat_req.messages.push(Message {
                role: Role::Tool,
                text: String::new(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_results: vec![tool_res],
                reasoning: Vec::new(),
            });
        }

        last_completion_opt = Some(completion);
        // 循环继续，下一轮带上完整的 ToolResult 上行给模型！
    }

    // 5. 发送最终回合结束帧与 Connect 终止帧，并结算子密钥配额与账本
    let turn_ended = build_turn_ended(Some(&total_usage));
    let _ = tx.send(Ok(encode_agent_server_message(&turn_ended)));
    let _ = tx.send(Ok(encode_end_stream()));

    settle_partial_or_done(
        true,
        200,
        None,
        None,
        active_credential.as_ref(),
        total_usage,
        any_usage_measured,
        last_routed_model.as_deref(),
        first_ttft_ms,
        total_attempts,
    );

    // 6. 保存完整对话上下文至 COMPOSER_CONVERSATION_HISTORY（按 conversation_id 隔离，支持多轮无损问答）
    if let Some(ref cid) = conv_id {
        let mut history_to_save: Vec<Message> = Vec::new();
        for msg in &chat_req.messages {
            // 过滤初始系统提示词（含可选 custom_system_prompt 尾缀），避免多轮累加重复
            if msg.role == Role::System && msg.text.starts_with(AGENT_SYSTEM_PROMPT) {
                continue;
            }
            history_to_save.push(msg.clone());
        }

        // 如果最终步输出文本且尚未加入 messages（最后一步 completion.tool_calls 为空跳出循环时）
        if let Some(ref comp) = last_completion_opt {
            let reasoning_vec = build_reasoning_vec(comp);
            let already_appended = history_to_save
                .last()
                .map(|m| m.role == Role::Assistant && m.text == comp.text)
                .unwrap_or(false);
            if !already_appended && (!comp.text.is_empty() || !reasoning_vec.is_empty()) {
                history_to_save.push(Message {
                    role: Role::Assistant,
                    text: comp.text.clone(),
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    tool_results: Vec::new(),
                    reasoning: reasoning_vec,
                });
            }
        }

        if let Ok(mut cache) = COMPOSER_CONVERSATION_HISTORY.write() {
            // 每条记录是一整段对话（含读过的文件内容）。过期的先清，超过上限就丢最久没碰的。
            cache.retain(|_, v| v.last_updated.elapsed() < HISTORY_TTL);
            while cache.len() >= MAX_CACHED_CONVERSATIONS && !cache.contains_key(cid) {
                let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, v)| v.last_updated)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                cache.remove(&oldest);
            }
            let prev_last_subagent = cache.get(cid).and_then(|r| r.last_subagent_id.clone());
            cache.insert(
                cid.clone(),
                ComposerConversationRecord {
                    last_updated: Instant::now(),
                    messages: history_to_save,
                    last_subagent_id: prev_last_subagent,
                },
            );
        }
    }

    GLOBAL_SESSIONS.remove(&request_id, conv_id.as_deref());
    info!(request_id = %request_id, "Agent 会话多步推理闭环成功完成");
}

// ============================================================================
// 请求模型与提示词装配
// ============================================================================

pub const AGENT_SYSTEM_PROMPT: &str = "\
You are an intelligent programming assistant and expert software engineer working in Cursor.
You have access to a set of local workspace tools:
- `run_terminal_command`: Execute terminal commands in the project workspace.
- `read_file`: Inspect file content.
- `edit_file`: Edit or create files.
- `list_dir`: Explore directory contents.
- `grep_search`: Search for code patterns.
- `file_search`: Find files by name or glob.
- `delete_file`: Delete files.
- `read_lints`: Read IDE compiler, typechecker, and linter diagnostics.
- `ask_question`: Ask clarifying questions with multiple-choice options.
- `update_plan`: Update the step checklist in Composer.
- `task`: Launch or resume an autonomous subagent task.

Use tools when appropriate to inspect the project, make edits, or verify changes. Follow best engineering practices and provide clear, concise responses.
";

pub fn sanitize_mcp_tool_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
        if out.len() >= 64 {
            break;
        }
    }
    if out.is_empty() {
        "mcp_tool".to_string()
    } else {
        out
    }
}

pub fn prost_value_to_json(val: &prost_types::Value) -> serde_json::Value {
    use prost_types::value::Kind;
    match &val.kind {
        None | Some(Kind::NullValue(_)) => serde_json::Value::Null,
        Some(Kind::BoolValue(b)) => serde_json::Value::Bool(*b),
        Some(Kind::NumberValue(n)) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        Some(Kind::StringValue(s)) => serde_json::Value::String(s.clone()),
        Some(Kind::ListValue(list)) => {
            serde_json::Value::Array(list.values.iter().map(prost_value_to_json).collect())
        }
        Some(Kind::StructValue(st)) => prost_struct_to_json(st),
    }
}

pub fn prost_struct_to_json(st: &prost_types::Struct) -> serde_json::Value {
    let mut map = serde_json::Map::with_capacity(st.fields.len());
    for (k, v) in &st.fields {
        map.insert(k.clone(), prost_value_to_json(v));
    }
    serde_json::Value::Object(map)
}

/// 从 ToolCall 中提取规范工具名与无损参数 JSON
fn extract_tool_info(tc: &agent::ToolCall) -> (String, String) {
    if let Some(ref t) = tc.tool {
        match t {
            agent::tool_call::Tool::TaskToolCall(task) => {
                let desc = task
                    .args
                    .as_ref()
                    .map(|a| a.description.as_str())
                    .unwrap_or("");
                let prompt = task.args.as_ref().map(|a| a.prompt.as_str()).unwrap_or("");
                let resume = task.args.as_ref().and_then(|a| a.resume.as_deref());
                (
                    "task".to_string(),
                    serde_json::json!({
                        "description": desc,
                        "prompt": prompt,
                        "resume": resume,
                    })
                    .to_string(),
                )
            }
            agent::tool_call::Tool::ShellToolCall(s) => {
                let cmd = s.args.as_ref().map(|a| a.command.as_str()).unwrap_or("");
                let cwd = s
                    .args
                    .as_ref()
                    .map(|a| a.working_directory.as_str())
                    .unwrap_or("");
                (
                    "run_terminal_command".to_string(),
                    serde_json::json!({
                        "command": cmd,
                        "working_directory": cwd,
                    })
                    .to_string(),
                )
            }
            agent::tool_call::Tool::ReadToolCall(r) => {
                let mut obj = serde_json::Map::new();
                if let Some(ref a) = r.args {
                    obj.insert("path".into(), serde_json::Value::String(a.path.clone()));
                    if let Some(off) = a.offset {
                        obj.insert("start_line".into(), serde_json::json!(off));
                        if let Some(lim) = a.limit {
                            if lim > 0 {
                                obj.insert("end_line".into(), serde_json::json!(off + lim - 1));
                            }
                        }
                    }
                } else {
                    obj.insert("path".into(), serde_json::Value::String(String::new()));
                }
                (
                    "read_file".to_string(),
                    serde_json::Value::Object(obj).to_string(),
                )
            }
            agent::tool_call::Tool::EditToolCall(e) => {
                let mut obj = serde_json::Map::new();
                if let Some(ref a) = e.args {
                    obj.insert("path".into(), serde_json::Value::String(a.path.clone()));
                    if let Some(ref sc) = a.stream_content {
                        obj.insert("content".into(), serde_json::Value::String(sc.clone()));
                    }
                } else {
                    obj.insert("path".into(), serde_json::Value::String(String::new()));
                }
                (
                    "edit_file".to_string(),
                    serde_json::Value::Object(obj).to_string(),
                )
            }
            agent::tool_call::Tool::LsToolCall(l) => {
                let path = l.args.as_ref().map(|a| a.path.as_str()).unwrap_or("");
                (
                    "list_dir".to_string(),
                    serde_json::json!({
                        "path": path,
                    })
                    .to_string(),
                )
            }
            agent::tool_call::Tool::GrepToolCall(g) => {
                let mut obj = serde_json::Map::new();
                if let Some(ref a) = g.args {
                    obj.insert(
                        "pattern".into(),
                        serde_json::Value::String(a.pattern.clone()),
                    );
                    if let Some(ref p) = a.path {
                        obj.insert("path".into(), serde_json::Value::String(p.clone()));
                    }
                    if let Some(ref gl) = a.glob {
                        obj.insert("glob".into(), serde_json::Value::String(gl.clone()));
                    }
                } else {
                    obj.insert("pattern".into(), serde_json::Value::String(String::new()));
                }
                (
                    "grep_search".to_string(),
                    serde_json::Value::Object(obj).to_string(),
                )
            }
            agent::tool_call::Tool::GlobToolCall(g) => {
                let mut obj = serde_json::Map::new();
                if let Some(ref a) = g.args {
                    obj.insert(
                        "query".into(),
                        serde_json::Value::String(a.glob_pattern.clone()),
                    );
                    if let Some(ref dir) = a.target_directory {
                        if !dir.is_empty() {
                            obj.insert("path".into(), serde_json::Value::String(dir.clone()));
                        }
                    }
                } else {
                    obj.insert("query".into(), serde_json::Value::String(String::new()));
                }
                (
                    "file_search".to_string(),
                    serde_json::Value::Object(obj).to_string(),
                )
            }
            agent::tool_call::Tool::DeleteToolCall(d) => {
                let path = d.args.as_ref().map(|a| a.path.as_str()).unwrap_or("");
                (
                    "delete_file".to_string(),
                    serde_json::json!({
                        "path": path,
                    })
                    .to_string(),
                )
            }
            agent::tool_call::Tool::ReadLintsToolCall(rl) => {
                let paths = rl
                    .args
                    .as_ref()
                    .map(|a| a.paths.clone())
                    .unwrap_or_default();
                (
                    "read_lints".to_string(),
                    serde_json::json!({
                        "paths": paths,
                    })
                    .to_string(),
                )
            }
            agent::tool_call::Tool::McpToolCall(m) => {
                if let Some(ref a) = m.args {
                    let name_raw = if !a.name.trim().is_empty() {
                        a.name.as_str()
                    } else {
                        a.tool_name.as_str()
                    };
                    let mut obj = serde_json::Map::with_capacity(a.args.len());
                    for (k, v) in &a.args {
                        obj.insert(k.clone(), prost_value_to_json(v));
                    }
                    (
                        sanitize_mcp_tool_name(name_raw),
                        serde_json::Value::Object(obj).to_string(),
                    )
                } else {
                    ("mcp_tool".to_string(), "{}".to_string())
                }
            }
            agent::tool_call::Tool::AskQuestionToolCall(q) => {
                let first_q = q.args.as_ref().and_then(|a| a.questions.first());
                let question = first_q
                    .map(|fq| fq.prompt.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| q.args.as_ref().map(|a| a.title.as_str()))
                    .unwrap_or("");
                let options: Vec<&str> = first_q
                    .map(|fq| fq.options.iter().map(|o| o.label.as_str()).collect())
                    .unwrap_or_default();
                (
                    "ask_question".to_string(),
                    serde_json::json!({
                        "question": question,
                        "options": options,
                    })
                    .to_string(),
                )
            }
            agent::tool_call::Tool::CreatePlanToolCall(p) => {
                let plan = p.args.as_ref().map(|a| a.plan.as_str()).unwrap_or("");
                let steps: Vec<&str> = p
                    .args
                    .as_ref()
                    .map(|a| a.todos.iter().map(|t| t.content.as_str()).collect())
                    .unwrap_or_default();
                (
                    "update_plan".to_string(),
                    serde_json::json!({
                        "plan": plan,
                        "steps": steps,
                    })
                    .to_string(),
                )
            }
            _ => ("unknown".to_string(), "{}".to_string()),
        }
    } else {
        ("unknown".to_string(), "{}".to_string())
    }
}

/// 解析单条 JSON 格式消息（来自 root_prompt_messages_json）
fn parse_json_message(val: &serde_json::Value) -> Option<Message> {
    let role_str = val.get("role").and_then(|v| v.as_str())?;
    let role = match role_str {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        "system" => Role::System,
        "tool" => Role::Tool,
        _ => return None,
    };

    let mut text = String::new();
    if let Some(content_str) = val.get("content").and_then(|v| v.as_str()) {
        text.push_str(content_str);
    } else if let Some(content_arr) = val.get("content").and_then(|v| v.as_array()) {
        for part in content_arr {
            if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                text.push_str(t);
            }
        }
    } else if let Some(t) = val.get("text").and_then(|v| v.as_str()) {
        text.push_str(t);
    }

    let mut tool_calls = Vec::new();
    if let Some(tc_arr) = val.get("tool_calls").and_then(|v| v.as_array()) {
        for tc in tc_arr {
            let id = tc
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
                .or_else(|| tc.get("name").and_then(|v| v.as_str()))
                .unwrap_or_default()
                .to_string();
            let args = tc
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(|v| v.as_str())
                .or_else(|| tc.get("arguments").and_then(|v| v.as_str()))
                .unwrap_or("{}")
                .to_string();
            if !id.is_empty() || !name.is_empty() {
                tool_calls.push(crate::normalized::ToolCall {
                    id,
                    name,
                    arguments: args,
                });
            }
        }
    }

    let mut tool_results = Vec::new();
    if role == Role::Tool {
        let tc_id = val
            .get("tool_call_id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let name = val
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        tool_results.push(crate::normalized::ToolResult {
            tool_call_id: tc_id,
            tool_name: name,
            text: text.clone(),
            is_error: val
                .get("is_error")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            images: Vec::new(),
        });
        text.clear();
    }

    Some(Message {
        role,
        text,
        images: Vec::new(),
        tool_calls,
        tool_results,
        reasoning: Vec::new(),
    })
}

fn lookup_prefetched_blob<'a>(
    blobs: &'a [agent::PreFetchedBlob],
    blob_id: &[u8],
) -> Option<&'a [u8]> {
    if blob_id.is_empty() {
        return None;
    }
    blobs
        .iter()
        .find(|b| b.id == blob_id && !b.value.is_empty())
        .map(|b| b.value.as_slice())
}

fn normalize_image_mime(declared_mime: &str, path_hint: &str) -> String {
    let trimmed = declared_mime.trim().to_ascii_lowercase();
    if trimmed.starts_with("image/") {
        return trimmed;
    }
    let ext_hint = path_hint.trim().to_ascii_lowercase();
    if trimmed == "png" || ext_hint.ends_with(".png") {
        "image/png".to_string()
    } else if trimmed == "jpg"
        || trimmed == "jpeg"
        || ext_hint.ends_with(".jpg")
        || ext_hint.ends_with(".jpeg")
    {
        "image/jpeg".to_string()
    } else if trimmed == "webp" || ext_hint.ends_with(".webp") {
        "image/webp".to_string()
    } else if trimmed == "gif" || ext_hint.ends_with(".gif") {
        "image/gif".to_string()
    } else {
        "image/png".to_string()
    }
}

fn str_to_image_input(
    raw_str: &str,
    declared_mime: Option<&str>,
    path_hint: &str,
) -> Option<ImageInput> {
    let trimmed = raw_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("data:") {
        if let Some((meta, payload)) = rest.split_once(',') {
            let payload = payload.trim();
            if payload.is_empty() {
                return None;
            }
            let mime_part = meta.split(';').next().unwrap_or("").trim();
            let mime = normalize_image_mime(
                if !mime_part.is_empty() {
                    mime_part
                } else {
                    declared_mime.unwrap_or("")
                },
                path_hint,
            );
            return Some(ImageInput {
                data: payload.to_string(),
                mime_type: mime,
            });
        }
    }

    if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(trimmed) {
        if !decoded.is_empty() {
            let sniffed = detect_image_magic(&decoded);
            let mime = match declared_mime
                .map(str::trim)
                .filter(|s| s.to_ascii_lowercase().starts_with("image/"))
            {
                Some(m) => m.to_ascii_lowercase(),
                None => sniffed.map(str::to_string).unwrap_or_else(|| {
                    normalize_image_mime(declared_mime.unwrap_or(""), path_hint)
                }),
            };
            return Some(ImageInput {
                data: trimmed.to_string(),
                mime_type: mime,
            });
        }
    }

    Some(ImageInput {
        data: trimmed.to_string(),
        mime_type: normalize_image_mime(declared_mime.unwrap_or(""), path_hint),
    })
}

fn bytes_to_image_input(raw: &[u8], declared_mime: &str, path_hint: &str) -> Option<ImageInput> {
    if raw.is_empty() {
        return None;
    }
    if let Some(detected) = detect_image_magic(raw) {
        let mime = if declared_mime
            .trim()
            .to_ascii_lowercase()
            .starts_with("image/")
        {
            declared_mime.trim().to_ascii_lowercase()
        } else {
            detected.to_string()
        };
        return Some(ImageInput {
            data: base64::engine::general_purpose::STANDARD.encode(raw),
            mime_type: mime,
        });
    }
    if let Ok(as_str) = std::str::from_utf8(raw) {
        let trimmed = as_str.trim();
        if trimmed.starts_with("data:") {
            return str_to_image_input(trimmed, Some(declared_mime), path_hint);
        }
        if trimmed.len() >= 8
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
        {
            if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(trimmed) {
                if detect_image_magic(&decoded).is_some() {
                    return str_to_image_input(trimmed, Some(declared_mime), path_hint);
                }
            }
        }
    }
    Some(ImageInput {
        data: base64::engine::general_purpose::STANDARD.encode(raw),
        mime_type: normalize_image_mime(declared_mime, path_hint),
    })
}

fn format_directory_tree_entries(
    node: &agent::LsDirectoryTreeNode,
    prefix: &str,
    depth: usize,
    out: &mut Vec<String>,
) {
    const MAX_TREE_DEPTH: usize = 5;
    const MAX_TREE_ENTRIES: usize = 120;
    if depth > MAX_TREE_DEPTH || out.len() >= MAX_TREE_ENTRIES {
        return;
    }
    for f in &node.children_files {
        if out.len() >= MAX_TREE_ENTRIES {
            return;
        }
        if prefix.is_empty() {
            out.push(f.name.clone());
        } else {
            out.push(format!("{prefix}/{}", f.name));
        }
    }
    for d in &node.children_dirs {
        if out.len() >= MAX_TREE_ENTRIES {
            return;
        }
        let norm = d.abs_path.replace('\\', "/");
        let name = norm.trim_end_matches('/').rsplit('/').next().unwrap_or("");
        if name.is_empty()
            || GLOB_EXCLUDED_DIRS
                .iter()
                .any(|ex| name.eq_ignore_ascii_case(ex))
        {
            continue;
        }
        let next_prefix = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        out.push(format!("{next_prefix}/"));
        format_directory_tree_entries(d, &next_prefix, depth + 1, out);
    }
}

/// 提取 `SelectedContext` 中的所有富上下文引用（`@file`、选区、`@folder`、`@terminal`、`@git`、`@Docs`、规则）与粘贴/选中的图片附件
fn extract_selected_context(
    ctx: &agent::SelectedContext,
    blobs: &[agent::PreFetchedBlob],
) -> (String, Vec<ImageInput>) {
    let mut ctx_block = String::new();
    let mut images = Vec::new();

    for img in &ctx.selected_images {
        let raw_opt: Option<&[u8]> = match &img.data_or_blob_id {
            Some(agent::selected_image::DataOrBlobId::Data(d)) if !d.is_empty() => {
                Some(d.as_slice())
            }
            Some(agent::selected_image::DataOrBlobId::BlobIdWithData(bw)) => {
                if !bw.data.is_empty() {
                    Some(bw.data.as_slice())
                } else {
                    lookup_prefetched_blob(blobs, &bw.blob_id)
                }
            }
            Some(agent::selected_image::DataOrBlobId::BlobId(bid)) => {
                lookup_prefetched_blob(blobs, bid)
            }
            _ => None,
        };
        if let Some(raw_bytes) = raw_opt {
            if let Some(ii) = bytes_to_image_input(raw_bytes, &img.mime_type, &img.path) {
                images.push(ii);
            }
        }
    }

    for f in &ctx.files {
        let label = f
            .relative_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&f.path);
        if !f.content.trim().is_empty() {
            ctx_block.push_str(&format!(
                "\n--- File: {label} ---\n```\n{}\n```\n",
                f.content
            ));
        } else if !label.trim().is_empty() {
            ctx_block.push_str(&format!("\n--- File: {label} ---\n"));
        }
    }

    for c in &ctx.code_selections {
        if !c.content.trim().is_empty() {
            ctx_block.push_str(&format!(
                "\n--- Code Selection: {} ---\n```\n{}\n```\n",
                c.path, c.content
            ));
        }
    }

    for folder in &ctx.folders {
        let label = folder
            .relative_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&folder.path);
        if !label.trim().is_empty() || folder.directory_tree.is_some() {
            ctx_block.push_str(&format!("\n--- Folder: {label} ---\n"));
            if let Some(ref tree) = folder.directory_tree {
                let mut tree_entries = Vec::new();
                format_directory_tree_entries(tree, "", 0, &mut tree_entries);
                if !tree_entries.is_empty() {
                    ctx_block.push_str(&tree_entries.join("\n"));
                    ctx_block.push('\n');
                }
            }
        }
    }

    for term in &ctx.terminals {
        if !term.content.trim().is_empty() {
            let title = term
                .title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or(term.path.as_deref().filter(|s| !s.trim().is_empty()))
                .unwrap_or("terminal");
            ctx_block.push_str(&format!(
                "\n--- Terminal ({title}) ---\n```\n{}\n```\n",
                term.content
            ));
        }
    }

    for sel in &ctx.terminal_selections {
        if !sel.content.trim().is_empty() {
            let title = sel
                .title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or(sel.path.as_deref().filter(|s| !s.trim().is_empty()))
                .unwrap_or("terminal selection");
            ctx_block.push_str(&format!(
                "\n--- Terminal Selection ({title}) ---\n```\n{}\n```\n",
                sel.content
            ));
        }
    }

    if let Some(ref gd) = ctx.git_diff {
        if !gd.content.trim().is_empty() {
            ctx_block.push_str(&format!(
                "\n--- Git Diff ---\n```diff\n{}\n```\n",
                gd.content
            ));
        }
    }

    if let Some(ref gdb) = ctx.git_diff_from_branch_to_main {
        if !gdb.content.trim().is_empty() {
            ctx_block.push_str(&format!(
                "\n--- Git Diff (Branch to Main) ---\n```diff\n{}\n```\n",
                gdb.content
            ));
        }
    }

    for commit in &ctx.git_commits {
        if !commit.sha.trim().is_empty()
            || !commit.message.trim().is_empty()
            || !commit.diff.trim().is_empty()
        {
            ctx_block.push_str(&format!(
                "\n--- Git Commit {} ({}) ---\n",
                commit.sha, commit.message
            ));
            if let Some(ref desc) = commit.description {
                if !desc.trim().is_empty() {
                    ctx_block.push_str(desc);
                    ctx_block.push('\n');
                }
            }
            if !commit.diff.trim().is_empty() {
                ctx_block.push_str(&format!("```diff\n{}\n```\n", commit.diff));
            }
        }
    }

    for doc in &ctx.documentations {
        let name = if !doc.name.trim().is_empty() {
            doc.name.as_str()
        } else {
            doc.doc_id.as_str()
        };
        if !name.is_empty() {
            ctx_block.push_str(&format!(
                "\n--- Documentation: {name} (id: {}) ---\n",
                doc.doc_id
            ));
        }
    }

    for link in &ctx.external_links {
        if !link.url.trim().is_empty() {
            ctx_block.push_str(&format!("\n--- External Link: {} ---\n", link.url));
            if let Some(ref pdf) = link.pdf_content {
                if !pdf.trim().is_empty() {
                    ctx_block.push_str(pdf);
                    ctx_block.push('\n');
                }
            }
        }
    }

    for extra in &ctx.extra_context {
        if !extra.trim().is_empty() {
            ctx_block.push_str(&format!("\n--- Additional Context ---\n{extra}\n"));
        }
    }

    for entry in &ctx.extra_context_entries {
        match &entry.data_or_blob_id {
            Some(agent::extra_context_entry::DataOrBlobId::Data(d)) if !d.trim().is_empty() => {
                ctx_block.push_str(&format!("\n--- Additional Context ---\n{d}\n"));
            }
            Some(agent::extra_context_entry::DataOrBlobId::BlobId(bid)) => {
                if let Some(raw) = lookup_prefetched_blob(blobs, bid) {
                    let text = String::from_utf8_lossy(raw);
                    if !text.trim().is_empty() {
                        ctx_block.push_str(&format!("\n--- Additional Context ---\n{text}\n"));
                    }
                }
            }
            _ => {}
        }
    }

    for r in &ctx.cursor_rules {
        if let Some(ref rule) = r.rule {
            if !rule.content.trim().is_empty() {
                ctx_block.push_str(&format!("\n--- Rule ---\n{}\n", rule.content));
            }
        }
    }

    (ctx_block, images)
}

fn build_user_message_from_proto(
    user_msg: &agent::UserMessage,
    blobs: &[agent::PreFetchedBlob],
) -> Option<Message> {
    let mut base_text = user_msg.text.clone();
    if base_text.trim().is_empty() {
        if let Some(ref tid) = user_msg.text_blob_id {
            if let Some(raw) = lookup_prefetched_blob(blobs, tid) {
                base_text = String::from_utf8_lossy(raw).into_owned();
            }
        }
    }

    let (ctx_block, images) = match user_msg.selected_context.as_ref() {
        Some(ctx) => extract_selected_context(ctx, blobs),
        None => (String::new(), Vec::new()),
    };

    let combined_text = if ctx_block.is_empty() {
        base_text
    } else if base_text.trim().is_empty() {
        format!("Selected Context:\n{ctx_block}")
    } else {
        format!("{base_text}\n\n<selected_context>\n{ctx_block}</selected_context>")
    };

    if combined_text.trim().is_empty() && images.is_empty() {
        return None;
    }

    Some(Message {
        role: Role::User,
        text: combined_text,
        images,
        tool_calls: Vec::new(),
        tool_results: Vec::new(),
        reasoning: Vec::new(),
    })
}

/// 从 `GLOBAL_SESSIONS` 与 `COMPOSER_CONVERSATION_HISTORY` 中按会话检索真实历史 `ToolResult`
fn lookup_saved_tool_result(conv_id: Option<&str>, tool_call_id: &str) -> Option<ToolResult> {
    let tc_id = tool_call_id.trim();
    if tc_id.is_empty() {
        return None;
    }
    if let Some(found) = GLOBAL_SESSIONS.lookup_tool_result(conv_id, tc_id) {
        if (!found.text.is_empty() && found.text != "[Previous action completed]")
            || !found.images.is_empty()
        {
            return Some(found);
        }
    }

    let resolved_alias = conv_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|cid| GLOBAL_SESSIONS.lookup_conversation_id(cid));

    if let Ok(cache) = COMPOSER_CONVERSATION_HISTORY.read() {
        let find_in_record = |rec: &ComposerConversationRecord| -> Option<ToolResult> {
            for msg in rec.messages.iter().rev() {
                if msg.role == Role::Tool {
                    for tr in &msg.tool_results {
                        if tr.tool_call_id == tc_id
                            && tr.text != "[Previous action completed]"
                            && (!tr.text.is_empty() || !tr.images.is_empty())
                        {
                            return Some(tr.clone());
                        }
                    }
                }
            }
            None
        };

        if let Some(cid) = conv_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(rec) = cache.get(cid) {
                if let Some(found) = find_in_record(rec) {
                    return Some(found);
                }
            }
            if let Some(ref alias_cid) = resolved_alias {
                if let Some(rec) = cache.get(alias_cid) {
                    if let Some(found) = find_in_record(rec) {
                        return Some(found);
                    }
                }
            }
            return None;
        }

        for rec in cache.values() {
            if rec.last_updated.elapsed() < HISTORY_TTL {
                if let Some(found) = find_in_record(rec) {
                    return Some(found);
                }
            }
        }
    }

    None
}

/// 当 `ConversationStep` 中的 `agent::ToolCall` 自带已完成结果时，从中还原真实的 `ToolResult`（网关重启冷恢复兜底）
fn extract_tool_result_from_proto_tc(tc: &agent::ToolCall) -> Option<ToolResult> {
    let tc_id = tc.tool_call_id.clone().unwrap_or_default();
    let (tool_name, _) = extract_tool_info(tc);
    let tool = tc.tool.as_ref()?;

    match tool {
        agent::tool_call::Tool::ShellToolCall(s) => {
            let sr = s.result.as_ref()?;
            let (text, is_error) = match &sr.result {
                Some(agent::shell_result::Result::Success(ok)) => {
                    let out =
                        shell_output_text(ok.interleaved_output.as_deref(), &ok.stdout, &ok.stderr);
                    let txt = match (out.is_empty(), ok.exit_code) {
                        (true, code) => format!("Process exited with code {code}"),
                        (false, 0) => out,
                        (false, code) => format!("{out}\nExit code: {code}"),
                    };
                    (txt, ok.exit_code != 0)
                }
                Some(agent::shell_result::Result::Failure(f)) => {
                    let out =
                        shell_output_text(f.interleaved_output.as_deref(), &f.stdout, &f.stderr);
                    let txt = if out.is_empty() {
                        format!("Command failed with exit code {}", f.exit_code)
                    } else {
                        format!("{out}\nCommand failed with exit code {}", f.exit_code)
                    };
                    (txt, true)
                }
                Some(agent::shell_result::Result::Timeout(t)) => {
                    (format!("Command timed out after {}ms", t.timeout_ms), true)
                }
                Some(agent::shell_result::Result::Rejected(r)) => {
                    (format!("Command rejected by user: {}", r.reason), true)
                }
                Some(agent::shell_result::Result::PermissionDenied(p)) => {
                    (format!("Permission denied: {}", p.error), true)
                }
                Some(agent::shell_result::Result::SpawnError(e)) => {
                    (format!("Failed to spawn command: {}", e.error), true)
                }
                None => return None,
            };
            Some(ToolResult {
                tool_call_id: tc_id,
                tool_name,
                text: truncate_output(&text, 16 * 1024),
                is_error,
                images: Vec::new(),
            })
        }
        agent::tool_call::Tool::ReadToolCall(r) => {
            let rr = r.result.as_ref()?;
            let path = r.args.as_ref().map(|a| a.path.as_str()).unwrap_or("file");
            match &rr.result {
                Some(agent::read_tool_result::Result::Success(ok)) => match &ok.output {
                    Some(agent::read_tool_success::Output::Content(c)) => {
                        if let Some(mime) = detect_image_magic(c.as_bytes()) {
                            let b64 =
                                base64::engine::general_purpose::STANDARD.encode(c.as_bytes());
                            Some(ToolResult {
                                tool_call_id: tc_id,
                                tool_name,
                                text: format!("[Image {}: {} ({} bytes)]", path, mime, c.len()),
                                is_error: false,
                                images: vec![ImageInput {
                                    data: b64,
                                    mime_type: mime.to_string(),
                                }],
                            })
                        } else {
                            Some(ToolResult {
                                tool_call_id: tc_id,
                                tool_name,
                                text: truncate_output(c, 48 * 1024),
                                is_error: false,
                                images: Vec::new(),
                            })
                        }
                    }
                    Some(agent::read_tool_success::Output::Data(d)) => {
                        if let Some(mime) = detect_image_magic(d) {
                            let b64 = base64::engine::general_purpose::STANDARD.encode(d);
                            Some(ToolResult {
                                tool_call_id: tc_id,
                                tool_name,
                                text: format!("[Image {}: {} ({} bytes)]", path, mime, d.len()),
                                is_error: false,
                                images: vec![ImageInput {
                                    data: b64,
                                    mime_type: mime.to_string(),
                                }],
                            })
                        } else {
                            let s = String::from_utf8_lossy(d);
                            Some(ToolResult {
                                tool_call_id: tc_id,
                                tool_name,
                                text: truncate_output(&s, 48 * 1024),
                                is_error: false,
                                images: Vec::new(),
                            })
                        }
                    }
                    _ => None,
                },
                Some(agent::read_tool_result::Result::Error(e)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: e.error_message.clone(),
                    is_error: true,
                    images: Vec::new(),
                }),
                None => None,
            }
        }
        agent::tool_call::Tool::EditToolCall(e) => {
            let er = e.result.as_ref()?;
            match &er.result {
                Some(agent::edit_result::Result::Success(ok)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: ok
                        .message
                        .clone()
                        .unwrap_or_else(|| format!("File {} updated successfully.", ok.path)),
                    is_error: false,
                    images: Vec::new(),
                }),
                Some(agent::edit_result::Result::Error(err)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: err.error.clone(),
                    is_error: true,
                    images: Vec::new(),
                }),
                _ => None,
            }
        }
        agent::tool_call::Tool::LsToolCall(l) => {
            let lr = l.result.as_ref()?;
            let path = l.args.as_ref().map(|a| a.path.as_str()).unwrap_or(".");
            match &lr.result {
                Some(agent::ls_result::Result::Success(ok)) => {
                    let mut entries = Vec::new();
                    if let Some(ref root) = ok.directory_tree_root {
                        for d in &root.children_dirs {
                            entries.push(format!("{}/ (dir)", d.abs_path));
                        }
                        for f in &root.children_files {
                            entries.push(format!("{} (file)", f.name));
                        }
                    }
                    let text = if entries.is_empty() {
                        format!("Directory {path} is empty")
                    } else {
                        entries.join("\n")
                    };
                    Some(ToolResult {
                        tool_call_id: tc_id,
                        tool_name,
                        text: truncate_output(&text, 16 * 1024),
                        is_error: false,
                        images: Vec::new(),
                    })
                }
                Some(agent::ls_result::Result::Error(err)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: err.error.clone(),
                    is_error: true,
                    images: Vec::new(),
                }),
                Some(agent::ls_result::Result::Timeout(_)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: format!("Timeout listing {path}"),
                    is_error: true,
                    images: Vec::new(),
                }),
                Some(agent::ls_result::Result::Rejected(r)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: format!("List rejected: {}", r.reason),
                    is_error: true,
                    images: Vec::new(),
                }),
                None => None,
            }
        }
        agent::tool_call::Tool::GrepToolCall(g) => {
            let gr = g.result.as_ref()?;
            let pattern = g.args.as_ref().map(|a| a.pattern.as_str()).unwrap_or("");
            match &gr.result {
                Some(agent::grep_result::Result::Success(ok)) => {
                    let mut lines = Vec::new();
                    for (file_path, union_res) in &ok.workspace_results {
                        match &union_res.result {
                            Some(agent::grep_union_result::Result::Content(cr)) => {
                                for m in &cr.matches {
                                    for cm in &m.matches {
                                        lines.push(format!(
                                            "{file_path}:{}: {}",
                                            cm.line_number, cm.content
                                        ));
                                    }
                                }
                            }
                            Some(agent::grep_union_result::Result::Files(fr)) => {
                                for f in &fr.files {
                                    lines.push(format!("{f}: match found"));
                                }
                            }
                            _ => {}
                        }
                    }
                    let text = if lines.is_empty() {
                        format!("No matches found for pattern: {pattern}")
                    } else {
                        lines.join("\n")
                    };
                    Some(ToolResult {
                        tool_call_id: tc_id,
                        tool_name,
                        text: truncate_output(&text, 16 * 1024),
                        is_error: false,
                        images: Vec::new(),
                    })
                }
                Some(agent::grep_result::Result::Error(err)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: err.error.clone(),
                    is_error: true,
                    images: Vec::new(),
                }),
                None => None,
            }
        }
        agent::tool_call::Tool::GlobToolCall(gl) => {
            let glr = gl.result.as_ref()?;
            match &glr.result {
                Some(agent::glob_tool_result::Result::Success(ok)) => {
                    let text = if ok.files.is_empty() {
                        format!("No files found matching '{}'", ok.pattern)
                    } else {
                        ok.files.join("\n")
                    };
                    Some(ToolResult {
                        tool_call_id: tc_id,
                        tool_name,
                        text: truncate_output(&text, 16 * 1024),
                        is_error: false,
                        images: Vec::new(),
                    })
                }
                Some(agent::glob_tool_result::Result::Error(err)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: err.error.clone(),
                    is_error: true,
                    images: Vec::new(),
                }),
                None => None,
            }
        }
        agent::tool_call::Tool::DeleteToolCall(d) => {
            let dr = d.result.as_ref()?;
            let path = d.args.as_ref().map(|a| a.path.as_str()).unwrap_or("");
            let (text, is_error) = classify_delete_result(path, dr);
            Some(ToolResult {
                tool_call_id: tc_id,
                tool_name,
                text,
                is_error,
                images: Vec::new(),
            })
        }
        agent::tool_call::Tool::ReadLintsToolCall(rl) => {
            let rlr = rl.result.as_ref()?;
            match &rlr.result {
                Some(agent::read_lints_tool_result::Result::Success(ok)) => {
                    let mut lines = Vec::new();
                    for fd in &ok.file_diagnostics {
                        for d in &fd.diagnostics {
                            lines.push(format!("{}: {}", fd.path, d.message));
                        }
                    }
                    let text = if lines.is_empty() {
                        "No linter or compiler diagnostics found.".to_string()
                    } else {
                        lines.join("\n")
                    };
                    Some(ToolResult {
                        tool_call_id: tc_id,
                        tool_name,
                        text: truncate_output(&text, 24 * 1024),
                        is_error: false,
                        images: Vec::new(),
                    })
                }
                Some(agent::read_lints_tool_result::Result::Error(e)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: e.error_message.clone(),
                    is_error: true,
                    images: Vec::new(),
                }),
                None => None,
            }
        }
        agent::tool_call::Tool::McpToolCall(m) => {
            let mr = m.result.as_ref()?;
            match &mr.result {
                Some(agent::mcp_tool_result::Result::Success(s)) => {
                    let mut texts = Vec::new();
                    let mut imgs = Vec::new();
                    for item in &s.content {
                        match &item.content {
                            Some(agent::mcp_tool_result_content_item::Content::Text(t)) => {
                                if !t.text.is_empty() {
                                    texts.push(t.text.clone());
                                }
                            }
                            Some(agent::mcp_tool_result_content_item::Content::Image(img)) => {
                                if let Some(ii) =
                                    bytes_to_image_input(&img.data, &img.mime_type, "")
                                {
                                    imgs.push(ii);
                                }
                            }
                            None => {}
                        }
                    }
                    Some(ToolResult {
                        tool_call_id: tc_id,
                        tool_name,
                        text: truncate_output(&texts.join("\n"), 24 * 1024),
                        is_error: s.is_error,
                        images: imgs,
                    })
                }
                Some(agent::mcp_tool_result::Result::Error(e)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: e.error.clone(),
                    is_error: true,
                    images: Vec::new(),
                }),
                Some(agent::mcp_tool_result::Result::Rejected(r)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: format!("MCP tool rejected: {}", r.reason),
                    is_error: true,
                    images: Vec::new(),
                }),
                Some(agent::mcp_tool_result::Result::PermissionDenied(p)) => Some(ToolResult {
                    tool_call_id: tc_id,
                    tool_name,
                    text: format!("MCP permission denied: {}", p.error),
                    is_error: true,
                    images: Vec::new(),
                }),
                None => None,
            }
        }
        _ => None,
    }
}

fn decode_conversation_steps(
    steps: impl IntoIterator<Item = agent::ConversationStep>,
    conv_id: Option<&str>,
) -> Vec<Message> {
    let mut out = Vec::new();
    let mut asst_text = String::new();
    let mut reasoning = Vec::new();
    let mut step_tool_calls: Vec<(crate::normalized::ToolCall, agent::ToolCall)> = Vec::new();

    let flush_step =
        |out: &mut Vec<Message>,
         asst_text: &mut String,
         reasoning: &mut Vec<crate::normalized::Reasoning>,
         step_tool_calls: &mut Vec<(crate::normalized::ToolCall, agent::ToolCall)>| {
            if asst_text.is_empty() && reasoning.is_empty() && step_tool_calls.is_empty() {
                return;
            }
            let norm_tcs: Vec<crate::normalized::ToolCall> =
                step_tool_calls.iter().map(|(ntc, _)| ntc.clone()).collect();
            out.push(Message {
                role: Role::Assistant,
                text: std::mem::take(asst_text),
                images: Vec::new(),
                tool_calls: norm_tcs,
                tool_results: Vec::new(),
                reasoning: std::mem::take(reasoning),
            });
            for (ntc, proto_tc) in step_tool_calls.drain(..) {
                let resolved_tr = lookup_saved_tool_result(conv_id, &ntc.id)
                    .or_else(|| extract_tool_result_from_proto_tc(&proto_tc))
                    .unwrap_or_else(|| ToolResult {
                        tool_call_id: ntc.id,
                        tool_name: ntc.name,
                        text: "[Previous action completed]".to_string(),
                        is_error: false,
                        images: Vec::new(),
                    });
                out.push(Message {
                    role: Role::Tool,
                    text: String::new(),
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    tool_results: vec![resolved_tr],
                    reasoning: Vec::new(),
                });
            }
        };

    for step in steps {
        if let Some(m) = step.message {
            match m {
                agent::conversation_step::Message::AssistantMessage(a) => {
                    if !step_tool_calls.is_empty() {
                        flush_step(
                            &mut out,
                            &mut asst_text,
                            &mut reasoning,
                            &mut step_tool_calls,
                        );
                    }
                    asst_text.push_str(&a.text);
                }
                agent::conversation_step::Message::ThinkingMessage(t) => {
                    if !step_tool_calls.is_empty() {
                        flush_step(
                            &mut out,
                            &mut asst_text,
                            &mut reasoning,
                            &mut step_tool_calls,
                        );
                    }
                    reasoning.push(crate::normalized::Reasoning {
                        text: t.text,
                        signature: None,
                        redacted: None,
                    });
                }
                agent::conversation_step::Message::ToolCall(tc) => {
                    let id = tc.tool_call_id.clone().unwrap_or_default();
                    let (name, args) = extract_tool_info(&tc);
                    step_tool_calls.push((
                        crate::normalized::ToolCall {
                            id,
                            name,
                            arguments: args,
                        },
                        tc,
                    ));
                }
            }
        }
    }

    flush_step(
        &mut out,
        &mut asst_text,
        &mut reasoning,
        &mut step_tool_calls,
    );
    out
}

/// 从 AgentConversationTurnStructure 解码单轮消息
fn decode_agent_turn_structure(
    act: agent::AgentConversationTurnStructure,
    conv_id: Option<&str>,
    blobs: &[agent::PreFetchedBlob],
) -> Vec<Message> {
    use prost::Message as _;
    let mut msgs = Vec::new();

    if !act.user_message.is_empty() {
        if let Ok(user_msg) = agent::UserMessage::decode(act.user_message.as_slice()) {
            if let Some(built) = build_user_message_from_proto(&user_msg, blobs) {
                msgs.push(built);
            }
        }
    }

    let decoded_steps = act
        .steps
        .into_iter()
        .filter_map(|step_bytes| agent::ConversationStep::decode(step_bytes.as_slice()).ok());
    msgs.extend(decode_conversation_steps(decoded_steps, conv_id));
    msgs
}

/// 从 AgentConversationTurn 解码单轮消息
fn decode_agent_turn(
    act: agent::AgentConversationTurn,
    conv_id: Option<&str>,
    blobs: &[agent::PreFetchedBlob],
) -> Vec<Message> {
    let mut msgs = Vec::new();

    if let Some(ref user_msg) = act.user_message {
        if let Some(built) = build_user_message_from_proto(user_msg, blobs) {
            msgs.push(built);
        }
    }

    msgs.extend(decode_conversation_steps(act.steps, conv_id));
    msgs
}

/// 从字节数组还原单轮对话
fn decode_turn_bytes(
    turn_bytes: &[u8],
    conv_id: Option<&str>,
    blobs: &[agent::PreFetchedBlob],
) -> Option<Vec<Message>> {
    use prost::Message as _;

    // 1. 尝试按 ConversationTurnStructure 解码
    if let Ok(turn_struct) = agent::ConversationTurnStructure::decode(turn_bytes) {
        if let Some(agent::conversation_turn_structure::Turn::AgentConversationTurn(act)) =
            turn_struct.turn
        {
            return Some(decode_agent_turn_structure(act, conv_id, blobs));
        }
    }

    // 2. 尝试直接按 AgentConversationTurnStructure 解码
    if let Ok(act) = agent::AgentConversationTurnStructure::decode(turn_bytes) {
        if !act.user_message.is_empty() || !act.steps.is_empty() {
            return Some(decode_agent_turn_structure(act, conv_id, blobs));
        }
    }

    // 3. 尝试按 ConversationTurn 解码
    if let Ok(turn) = agent::ConversationTurn::decode(turn_bytes) {
        if let Some(agent::conversation_turn::Turn::AgentConversationTurn(act)) = turn.turn {
            return Some(decode_agent_turn(act, conv_id, blobs));
        }
    }

    // 4. 尝试直接按 AgentConversationTurn 解码
    if let Ok(act) = agent::AgentConversationTurn::decode(turn_bytes) {
        if act.user_message.is_some() || !act.steps.is_empty() {
            return Some(decode_agent_turn(act, conv_id, blobs));
        }
    }

    None
}

/// 从 ConversationStateStructure 中解码所有历史消息
fn decode_conversation_state_turns(
    cs: &agent::ConversationStateStructure,
    conv_id: Option<&str>,
    blobs: &[agent::PreFetchedBlob],
) -> Vec<Message> {
    let mut msgs = Vec::new();

    // 1. root_prompt_messages_json 解析
    for raw_json in &cs.root_prompt_messages_json {
        if let Ok(json_str) = std::str::from_utf8(raw_json) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(json_str) {
                if let Some(msg) = parse_json_message(&val) {
                    msgs.push(msg);
                }
            }
        }
    }

    // 2. protobuf turns 数组解析
    for turn_bytes in &cs.turns {
        if let Some(turn_msgs) = decode_turn_bytes(turn_bytes, conv_id, blobs) {
            msgs.extend(turn_msgs);
        }
    }

    msgs
}

/// 还原结构化历史 ConversationHistory（完整保留用户图片、工具图片、RedactedReasoning 与会话缓存中的真实工具输出）
fn decode_conversation_history_messages(
    history: &agent::ConversationHistory,
    conv_id: Option<&str>,
) -> Vec<Message> {
    let mut messages = Vec::new();
    for h_msg in &history.messages {
        if let Some(ref m) = h_msg.message {
            match m {
                agent::conversation_history_message::Message::User(u) => {
                    let mut user_text = String::new();
                    let mut user_images = Vec::new();
                    for part in &u.content {
                        match &part.content {
                            Some(agent::conversation_history_user_content::Content::Text(t)) => {
                                user_text.push_str(&t.text);
                            }
                            Some(agent::conversation_history_user_content::Content::Image(img)) => {
                                if let Some(ii) =
                                    str_to_image_input(&img.data, img.mime_type.as_deref(), "")
                                {
                                    user_images.push(ii);
                                }
                            }
                            None => {}
                        }
                    }
                    if !user_text.is_empty() || !user_images.is_empty() {
                        messages.push(Message {
                            role: Role::User,
                            text: user_text,
                            images: user_images,
                            tool_calls: Vec::new(),
                            tool_results: Vec::new(),
                            reasoning: Vec::new(),
                        });
                    }
                }
                agent::conversation_history_message::Message::Assistant(a) => {
                    let mut asst_text = String::new();
                    let mut tool_calls = Vec::new();
                    let mut reasoning = Vec::new();
                    for part in &a.content {
                        match &part.content {
                            Some(agent::conversation_history_assistant_content::Content::Text(
                                t,
                            )) => {
                                asst_text.push_str(&t.text);
                            }
                            Some(
                                agent::conversation_history_assistant_content::Content::Reasoning(
                                    r,
                                ),
                            ) => {
                                reasoning.push(crate::normalized::Reasoning {
                                    text: r.text.clone(),
                                    signature: r.signature.clone(),
                                    redacted: None,
                                });
                            }
                            Some(
                                agent::conversation_history_assistant_content::Content::RedactedReasoning(
                                    rr,
                                ),
                            ) => {
                                reasoning.push(crate::normalized::Reasoning {
                                    text: String::new(),
                                    signature: None,
                                    redacted: Some(rr.data.clone()),
                                });
                            }
                            Some(
                                agent::conversation_history_assistant_content::Content::ToolCall(
                                    tc,
                                ),
                            ) => {
                                tool_calls.push(crate::normalized::ToolCall {
                                    id: tc.tool_call_id.clone(),
                                    name: tc.tool_name.clone(),
                                    arguments: tc.args_json.clone(),
                                });
                            }
                            None => {}
                        }
                    }
                    if !asst_text.is_empty() || !tool_calls.is_empty() || !reasoning.is_empty() {
                        messages.push(Message {
                            role: Role::Assistant,
                            text: asst_text,
                            images: Vec::new(),
                            tool_calls,
                            tool_results: Vec::new(),
                            reasoning,
                        });
                    }
                }
                agent::conversation_history_message::Message::Tool(t) => {
                    let mut result_text = String::new();
                    let mut result_images = Vec::new();
                    for part in &t.content {
                        match &part.content {
                            Some(
                                agent::conversation_history_tool_result_content::Content::Text(txt),
                            ) => {
                                result_text.push_str(&txt.text);
                            }
                            Some(
                                agent::conversation_history_tool_result_content::Content::Image(
                                    img,
                                ),
                            ) => {
                                if let Some(ii) =
                                    str_to_image_input(&img.data, img.mime_type.as_deref(), "")
                                {
                                    result_images.push(ii);
                                }
                            }
                            None => {}
                        }
                    }
                    let tool_res = if (result_text.trim().is_empty()
                        || result_text.trim() == "[Previous action completed]")
                        && result_images.is_empty()
                    {
                        lookup_saved_tool_result(conv_id, &t.tool_call_id).unwrap_or_else(|| {
                            crate::normalized::ToolResult {
                                tool_call_id: t.tool_call_id.clone(),
                                tool_name: t.tool_name.clone(),
                                text: result_text,
                                is_error: t.is_error.unwrap_or(false),
                                images: result_images,
                            }
                        })
                    } else {
                        crate::normalized::ToolResult {
                            tool_call_id: t.tool_call_id.clone(),
                            tool_name: t.tool_name.clone(),
                            text: result_text,
                            is_error: t.is_error.unwrap_or(false),
                            images: result_images,
                        }
                    };
                    messages.push(Message {
                        role: Role::Tool,
                        text: String::new(),
                        images: Vec::new(),
                        tool_calls: Vec::new(),
                        tool_results: vec![tool_res],
                        reasoning: Vec::new(),
                    });
                }
            }
        }
    }
    messages
}

fn extract_active_request_context(
    run_req: &agent::AgentRunRequest,
) -> Option<&agent::RequestContext> {
    let act = run_req.action.as_ref()?;
    match &act.action {
        Some(agent::conversation_action::Action::UserMessageAction(ua)) => {
            ua.request_context.as_ref()
        }
        Some(agent::conversation_action::Action::StartPlanAction(spa)) => {
            spa.request_context.as_ref()
        }
        Some(agent::conversation_action::Action::ExecutePlanAction(epa)) => {
            epa.request_context.as_ref()
        }
        Some(agent::conversation_action::Action::ResumeAction(ra)) => ra.request_context.as_ref(),
        Some(agent::conversation_action::Action::SubscriptionNotificationAction(sna)) => {
            sna.request_context.as_ref()
        }
        Some(agent::conversation_action::Action::InjectContextAction(ica)) => match &ica.payload {
            Some(agent::inject_context_action::Payload::UserContext(uc)) => {
                uc.request_context.as_ref()
            }
            _ => None,
        },
        _ => None,
    }
    .or_else(|| {
        act.request_context_parts
            .as_ref()
            .and_then(|p| p.dynamic_context.as_ref())
    })
}

/// 综合请求头与 `RequestContextEnv` 动态判断客户端宿主是否为 Windows。
pub fn request_indicates_windows_client(
    run_req: &agent::AgentRunRequest,
    header_win: bool,
) -> bool {
    if header_win {
        return true;
    }
    if let Some(env) = extract_active_request_context(run_req).and_then(|rc| rc.env.as_ref()) {
        let os_low = env.os_version.to_ascii_lowercase();
        let sh_low = env.shell.to_ascii_lowercase();
        if os_low.contains("win")
            || sh_low.contains("powershell")
            || sh_low.contains("pwsh")
            || sh_low.contains("cmd.exe")
            || env
                .workspace_paths
                .iter()
                .any(|p| p.len() >= 2 && p.as_bytes()[1] == b':')
        {
            return true;
        }
    }
    false
}

fn normalize_mcp_schema(def: &agent::McpToolDefinition) -> serde_json::Value {
    let parsed = def
        .input_schema_json
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .or_else(|| def.input_schema.as_ref().map(prost_value_to_json));

    match parsed {
        Some(serde_json::Value::Object(mut map)) => {
            if !map.contains_key("type") {
                map.insert("type".into(), serde_json::Value::String("object".into()));
            }
            if !map.get("properties").is_some_and(|p| p.is_object()) {
                map.insert("properties".into(), serde_json::json!({}));
            }
            serde_json::Value::Object(map)
        }
        _ => serde_json::json!({
            "type": "object",
            "properties": {}
        }),
    }
}

fn format_ask_question_result_text(
    res: Option<&agent::AskQuestionResult>,
    args: Option<&agent::AskQuestionArgs>,
) -> String {
    let Some(r) = res else {
        return "User completed the question card.".to_string();
    };
    match &r.result {
        Some(agent::ask_question_result::Result::Success(s)) => {
            let mut parts = Vec::new();
            for ans in &s.answers {
                if !ans.freeform_text.trim().is_empty() {
                    parts.push(ans.freeform_text.trim().to_string());
                }
                for oid in &ans.selected_option_ids {
                    let resolved = args
                        .and_then(|a| {
                            a.questions
                                .iter()
                                .find(|q| q.id == ans.question_id)
                                .or_else(|| a.questions.first())
                        })
                        .and_then(|q| q.options.iter().find(|o| &o.id == oid))
                        .map(|o| o.label.clone())
                        .unwrap_or_else(|| oid.clone());
                    parts.push(resolved);
                }
            }
            if parts.is_empty() {
                "User submitted without selecting an option.".to_string()
            } else {
                format!("User answered: {}", parts.join(", "))
            }
        }
        Some(agent::ask_question_result::Result::Rejected(rej)) => {
            format!("User dismissed question: {}", rej.reason)
        }
        Some(agent::ask_question_result::Result::Error(e)) => {
            format!("Question error: {}", e.error_message)
        }
        Some(agent::ask_question_result::Result::Async(_)) => {
            "Question awaiting user input.".to_string()
        }
        None => "User completed the question card.".to_string(),
    }
}

/// 从 `AgentRunRequest` 中提取规范 `ChatRequest` 及本地客户端 MCP 工具映射表。
pub fn build_agent_turn_plan(
    run_req: &agent::AgentRunRequest,
    default_model: &str,
) -> (ChatRequest, HashMap<String, agent::McpToolDefinition>) {
    let conv_id = run_req
        .conversation_id
        .as_deref()
        .or(run_req.agent_session_id.as_deref())
        .or(run_req.conversation_group_id.as_deref());

    // 1. 提取自选模型名，统一解析 `[context=...,effort=...,fast=...]` 变体参数与 `(Nexus)` 标记
    let raw_model = run_req
        .requested_model
        .as_ref()
        .map(|m| m.model_id.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            run_req
                .model_details
                .as_ref()
                .map(|m| m.model_id.as_str())
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            run_req
                .dev_raw_model_slug
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or(default_model);

    let spec = super::parse_cursor_model_spec(raw_model);
    let clean_model = if spec.model_id.is_empty() {
        super::parse_cursor_model_spec(default_model).model_id
    } else {
        spec.model_id
    };

    let param_effort = run_req.requested_model.as_ref().and_then(|rm| {
        rm.parameters.iter().find_map(|p| {
            let k = p.id.trim().to_ascii_lowercase();
            let v = p.value.trim();
            if matches!(k.as_str(), "effort" | "reasoning" | "reasoning_effort") && !v.is_empty() {
                Some(v.to_string())
            } else {
                None
            }
        })
    });
    let raw_inbound = spec
        .effort
        .or(param_effort)
        .map(|eff| crate::normalized::RawInbound {
            dialect: crate::inbound::Dialect::OpenAiChat,
            body: Arc::new(
                serde_json::json!({ "reasoning_effort": super::normalize_reasoning_effort(&eff) }),
            ),
            stream: true,
            headers: Vec::new(),
        });

    // 收集客户端本地 MCP 工具定义、MCP 使用说明与工作区 .cursor/rules
    let active_rc = extract_active_request_context(run_req);
    let blob_mcps_part: Option<agent::RequestContextMcpsPart> = run_req
        .action
        .as_ref()
        .and_then(|a| a.request_context_parts.as_ref())
        .and_then(|p| lookup_prefetched_blob(&run_req.pre_fetched_blobs, &p.mcps_blob_id))
        .and_then(|raw| agent::RequestContextMcpsPart::decode(raw).ok());

    let mut tools = default_cursor_agent_tools();
    let mut used_names: std::collections::HashSet<String> =
        tools.iter().map(|t| t.name.clone()).collect();
    let mut mcp_map: HashMap<String, agent::McpToolDefinition> = HashMap::new();

    let mut register_mcp_def = |def: &agent::McpToolDefinition| {
        let base_raw = if !def.name.trim().is_empty() {
            def.name.trim().to_string()
        } else if !def.provider_identifier.trim().is_empty() && !def.tool_name.trim().is_empty() {
            format!(
                "mcp__{}__{}",
                def.provider_identifier.trim(),
                def.tool_name.trim()
            )
        } else {
            def.tool_name.trim().to_string()
        };
        if base_raw.is_empty() {
            return;
        }
        let exposed = sanitize_mcp_tool_name(&base_raw);
        if used_names.insert(exposed.clone()) {
            let desc = if !def.description.trim().is_empty() {
                if !def.provider_identifier.trim().is_empty() {
                    format!(
                        "[MCP: {}] {}",
                        def.provider_identifier.trim(),
                        def.description.trim()
                    )
                } else {
                    def.description.trim().to_string()
                }
            } else {
                format!("Execute MCP tool '{}'", base_raw)
            };
            tools.push(ToolDef {
                name: exposed.clone(),
                description: desc,
                parameters: normalize_mcp_schema(def),
                grammar: false,
                namespace: None,
            });
            mcp_map.insert(exposed, def.clone());
            if !def.name.trim().is_empty() {
                mcp_map
                    .entry(def.name.trim().to_string())
                    .or_insert_with(|| def.clone());
            }
        }
    };

    if let Some(ref mt) = run_req.mcp_tools {
        for d in &mt.mcp_tools {
            register_mcp_def(d);
        }
    }
    if let Some(rc) = active_rc {
        for d in &rc.tools {
            register_mcp_def(d);
        }
    }
    if let Some(ref mp) = blob_mcps_part {
        for d in &mp.tools {
            register_mcp_def(d);
        }
    }

    let mut messages = Vec::new();

    // 默认注入 Agent 系统指令与工具说明，并附带用户自定义系统提示词、工作区规则与 MCP 服务说明
    let mut system_prompt = AGENT_SYSTEM_PROMPT.to_string();
    if let Some(custom) = run_req
        .custom_system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        system_prompt.push_str("\nUser Custom Instructions:\n");
        system_prompt.push_str(custom);
        system_prompt.push('\n');
    }
    if let Some(rc) = active_rc {
        let mut rule_blocks = Vec::new();
        for rule in rc.rules.iter().chain(rc.non_file_rules.iter()) {
            let content = rule.content.trim();
            if !content.is_empty() && rule_blocks.len() < 12 {
                if rule.full_path.trim().is_empty() {
                    rule_blocks.push(content.to_string());
                } else {
                    rule_blocks.push(format!("[{}]\n{content}", rule.full_path.trim()));
                }
            }
        }
        if !rule_blocks.is_empty() {
            system_prompt.push_str("\nWorkspace Cursor Rules:\n");
            system_prompt.push_str(&rule_blocks.join("\n\n"));
            system_prompt.push('\n');
        }
    }
    let mcp_inst_iter = active_rc
        .into_iter()
        .flat_map(|rc| rc.mcp_instructions.iter())
        .chain(
            blob_mcps_part
                .iter()
                .flat_map(|mp| mp.mcp_instructions.iter()),
        );
    let mut seen_mcp_srv = std::collections::HashSet::new();
    for inst in mcp_inst_iter {
        let body = inst.instructions.trim();
        let srv = if !inst.server_name.trim().is_empty() {
            inst.server_name.trim()
        } else {
            inst.server_identifier.trim()
        };
        if !body.is_empty() && seen_mcp_srv.insert(srv.to_string()) {
            system_prompt.push_str(&format!("\nMCP Server ({srv}) Instructions:\n{body}\n"));
        }
    }
    messages.push(Message::text(Role::System, system_prompt));

    // 2. 还原多轮对话历史
    // 优先级 1: 从 run_req.conversation_state (turns + root_prompt_messages_json) 解码
    let mut history_messages = Vec::new();
    if let Some(ref cs) = run_req.conversation_state {
        let decoded = decode_conversation_state_turns(cs, conv_id, &run_req.pre_fetched_blobs);
        if decoded.iter().any(|m| m.role == Role::Assistant) {
            history_messages = decoded;
        }
    }

    // 优先级 2: 从 action.user_action.conversation_history 解码（若客户端提供了显式结构化历史）
    if history_messages.is_empty() {
        if let Some(ref action_wrapper) = run_req.action {
            if let Some(agent::conversation_action::Action::UserMessageAction(ref user_action)) =
                action_wrapper.action
            {
                if let Some(ref history) = user_action.conversation_history {
                    history_messages = decode_conversation_history_messages(history, conv_id);
                }
            }
        }
    }

    // 优先级 3: 从网关内存会话历史池 COMPOSER_CONVERSATION_HISTORY 获取（按 conversation_id 隔离）
    if history_messages.is_empty() {
        if let Some(cid) = conv_id {
            if let Ok(cache) = COMPOSER_CONVERSATION_HISTORY.read() {
                if let Some(rec) = cache.get(cid) {
                    history_messages = rec.messages.clone();
                }
            }
        }
    }

    let has_restored_history = !history_messages.is_empty();
    if has_restored_history {
        messages.extend(history_messages);
    }

    // 3. 处理当前全部 ConversationAction 变体（避免非 UserMessageAction 发送纯 System 消息导致上游 HTTP 400）
    if let Some(ref action_wrapper) = run_req.action {
        if let Some(ref action) = action_wrapper.action {
            match action {
                agent::conversation_action::Action::UserMessageAction(ref user_action) => {
                    if !has_restored_history {
                        for p in &user_action.prepend_user_messages {
                            if let Some(built) =
                                build_user_message_from_proto(p, &run_req.pre_fetched_blobs)
                            {
                                messages.push(built);
                            }
                        }
                    }

                    if let Some(ref user_msg) = user_action.user_message {
                        if let Some(built) =
                            build_user_message_from_proto(user_msg, &run_req.pre_fetched_blobs)
                        {
                            messages.push(built);
                        }
                    }
                }
                agent::conversation_action::Action::StartPlanAction(ref spa) => {
                    let plan_header = if spa.is_spec {
                        "[Plan Mode · Specification] Inspect the relevant codebase files (read-only), clarify open design questions with `ask_question` if needed, and produce a comprehensive specification and step-by-step plan via `update_plan` without modifying files yet."
                    } else {
                        "[Plan Mode] Analyze the codebase using read-only tools, ask clarifying questions via `ask_question` if requirements are ambiguous, and create a clear step-by-step implementation plan via `update_plan` before making code edits."
                    };
                    if let Some(ref um) = spa.user_message {
                        if let Some(mut built) =
                            build_user_message_from_proto(um, &run_req.pre_fetched_blobs)
                        {
                            built.text = format!("{plan_header}\n\n{}", built.text);
                            messages.push(built);
                        } else {
                            messages.push(Message::text(Role::User, plan_header.to_string()));
                        }
                    } else {
                        messages.push(Message::text(Role::User, plan_header.to_string()));
                    }
                }
                agent::conversation_action::Action::ExecutePlanAction(ref epa) => {
                    let mut plan_body = String::new();
                    if let Some(ref p) = epa.plan {
                        if !p.plan.trim().is_empty() {
                            plan_body.push_str(p.plan.trim());
                        }
                    }
                    if let Some(ref fc) = epa.plan_file_content {
                        if !fc.trim().is_empty() {
                            if !plan_body.is_empty() {
                                plan_body.push_str("\n\n");
                            }
                            plan_body.push_str(fc.trim());
                        }
                    }
                    let prompt = if plan_body.is_empty() {
                        if let Some(ref path) = epa.plan_file_path {
                            format!("Execute the approved implementation plan in `{path}` step by step and verify your changes.")
                        } else {
                            "Execute the approved implementation plan step by step and verify your changes.".to_string()
                        }
                    } else {
                        format!(
                            "Execute the following approved implementation plan step by step and verify your changes:\n\n{plan_body}"
                        )
                    };
                    messages.push(Message::text(Role::User, prompt));
                }
                agent::conversation_action::Action::ResumeAction(_) => {
                    messages.push(Message::text(
                        Role::User,
                        "Continue from where you left off and complete any remaining work."
                            .to_string(),
                    ));
                }
                agent::conversation_action::Action::SummarizeAction(_) => {
                    messages.push(Message::text(
                        Role::User,
                        "Summarize this conversation concisely: key goals, decisions made, files modified, and remaining next steps.".to_string(),
                    ));
                }
                agent::conversation_action::Action::ShellCommandAction(ref sca) => {
                    let cmd = sca
                        .shell_command
                        .as_ref()
                        .map(|c| c.command.trim())
                        .unwrap_or("");
                    let prompt = if cmd.is_empty() {
                        "Run the requested shell command in the workspace and report its result."
                            .to_string()
                    } else {
                        format!("Run `{cmd}` in the workspace using `run_terminal_command` and summarize the output.")
                    };
                    messages.push(Message::text(Role::User, prompt));
                }
                agent::conversation_action::Action::AsyncAskQuestionCompletionAction(ref aq) => {
                    let ans = format_ask_question_result_text(
                        aq.result.as_ref(),
                        aq.original_args.as_ref(),
                    );
                    messages.push(Message::text(Role::User, ans));
                }
                agent::conversation_action::Action::GoalContinuationAction(_) => {
                    messages.push(Message::text(
                        Role::User,
                        "Continue working autonomously toward the current goal until all checks pass.".to_string(),
                    ));
                }
                agent::conversation_action::Action::InjectContextAction(ref ica) => {
                    match &ica.payload {
                        Some(agent::inject_context_action::Payload::UserContext(uc)) => {
                            if let Some(ref um) = uc.user_message {
                                if let Some(built) =
                                    build_user_message_from_proto(um, &run_req.pre_fetched_blobs)
                                {
                                    messages.push(built);
                                }
                            }
                        }
                        Some(agent::inject_context_action::Payload::SystemContext(sc))
                            if !sc.content.trim().is_empty() =>
                        {
                            messages.push(Message::text(
                                Role::User,
                                format!(
                                    "<context_update producer=\"{}\">\n{}\n</context_update>",
                                    sc.producer, sc.content
                                ),
                            ));
                        }
                        _ => {}
                    }
                }
                agent::conversation_action::Action::SubscriptionNotificationAction(ref sna) => {
                    for n in &sna.notifications {
                        if let Some(built) =
                            build_user_message_from_proto(n, &run_req.pre_fetched_blobs)
                        {
                            messages.push(built);
                        }
                    }
                }
                agent::conversation_action::Action::BackgroundTaskCompletionAction(_)
                | agent::conversation_action::Action::BackgroundShellAction(_)
                | agent::conversation_action::Action::BackgroundSubagentAction(_) => {
                    messages.push(Message::text(
                        Role::User,
                        "A background task has updated; continue and synthesize the latest status."
                            .to_string(),
                    ));
                }
                agent::conversation_action::Action::CancelAction(_)
                | agent::conversation_action::Action::CancelSubagentAction(_) => {}
            }
        }
    }

    // 确保所有 Assistant 消息里的 tool_calls 都有对应的 ToolResult 闭环，并优先回放真实工具输出而非占位符
    let mut sanitized: Vec<Message> = Vec::new();
    let mut pending_tool_calls: Vec<crate::normalized::ToolCall> = Vec::new();

    for mut msg in messages {
        if !pending_tool_calls.is_empty() && msg.role != Role::Tool {
            for tc in pending_tool_calls.drain(..) {
                let tr = lookup_saved_tool_result(conv_id, &tc.id).unwrap_or_else(|| {
                    crate::normalized::ToolResult {
                        tool_call_id: tc.id,
                        tool_name: tc.name,
                        text: "[Previous action completed]".to_string(),
                        is_error: false,
                        images: Vec::new(),
                    }
                });
                sanitized.push(Message {
                    role: Role::Tool,
                    text: String::new(),
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    tool_results: vec![tr],
                    reasoning: Vec::new(),
                });
            }
        }

        if msg.role == Role::Assistant {
            pending_tool_calls = msg.tool_calls.clone();
        } else if msg.role == Role::Tool {
            for tr in &mut msg.tool_results {
                if (tr.text.is_empty() || tr.text == "[Previous action completed]")
                    && tr.images.is_empty()
                {
                    if let Some(saved) = lookup_saved_tool_result(conv_id, &tr.tool_call_id) {
                        *tr = saved;
                    }
                }
                pending_tool_calls.retain(|tc| tc.id != tr.tool_call_id);
            }
        }

        sanitized.push(msg);
    }

    if !pending_tool_calls.is_empty() {
        for tc in pending_tool_calls {
            let tr = lookup_saved_tool_result(conv_id, &tc.id).unwrap_or_else(|| {
                crate::normalized::ToolResult {
                    tool_call_id: tc.id,
                    tool_name: tc.name,
                    text: "[Previous action completed]".to_string(),
                    is_error: false,
                    images: Vec::new(),
                }
            });
            sanitized.push(Message {
                role: Role::Tool,
                text: String::new(),
                images: Vec::new(),
                tool_calls: Vec::new(),
                tool_results: vec![tr],
                reasoning: Vec::new(),
            });
        }
    }

    let mut messages = sanitized;

    // 关键兜底：绝不能只剩 Role::System 一条消息发往 Claude / OpenAI（否则必报 HTTP 400 messages is empty）
    if !messages.iter().any(|m| m.role != Role::System) {
        messages.push(Message::text(Role::User, "Continue.".to_string()));
    }

    (
        ChatRequest {
            model: clean_model,
            messages,
            tools,
            tool_choice: ToolChoice::Auto,
            sampling: Sampling::default(),
            conversation_id: run_req.conversation_id.clone(),
            raw_responses: None,
            client_headers: HashMap::new(),
            raw_inbound,
        },
        mcp_map,
    )
}

/// 从 `AgentRunRequest` 中提取并组装为规范的 `ChatRequest`
pub fn build_chat_request_from_run(
    run_req: &agent::AgentRunRequest,
    default_model: &str,
) -> ChatRequest {
    build_agent_turn_plan(run_req, default_model).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hex_decode_roundtrip() {
        let original = b"Nexus Plan B Agent Protocol";
        let mut hex = String::new();
        for b in original {
            use std::fmt::Write;
            let _ = write!(hex, "{:02x}", b);
        }
        let decoded = hex_decode(&hex).expect("valid hex");
        assert_eq!(decoded, original);

        assert!(hex_decode("123").is_err(), "odd hex length should error");
    }

    #[test]
    fn test_connect_envelope_format() {
        let msg = build_text_delta("Hello Cursor Agent".to_string());
        let frame = encode_agent_server_message(&msg);
        assert_eq!(frame[0], 0, "flag for data frame should be 0");
        let len = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
        assert_eq!(len, frame.len() - 5);

        let decoded = agent::AgentServerMessage::decode(&frame[5..]).expect("valid decode");
        if let Some(agent::agent_server_message::Message::InteractionUpdate(update)) =
            decoded.message
        {
            if let Some(agent::interaction_update::Message::TextDelta(delta)) = update.message {
                assert_eq!(delta.text, "Hello Cursor Agent");
            } else {
                panic!("expected TextDelta");
            }
        } else {
            panic!("expected InteractionUpdate");
        }
    }

    #[test]
    fn test_end_stream_envelope() {
        let end_frame = encode_end_stream();
        assert_eq!(end_frame[0], CONNECT_END_STREAM_FLAG);
        let len =
            u32::from_be_bytes([end_frame[1], end_frame[2], end_frame[3], end_frame[4]]) as usize;
        assert_eq!(len, 2);
        assert_eq!(&end_frame[5..], b"{}");
    }

    #[test]
    fn test_build_chat_request_from_run() {
        let run_req = agent::AgentRunRequest {
            requested_model: Some(agent::RequestedModel {
                model_id: "gpt-5.6-luna (Nexus)".to_string(),
                ..Default::default()
            }),
            conversation_id: Some("conv-123".to_string()),
            action: Some(agent::ConversationAction {
                action: Some(agent::conversation_action::Action::UserMessageAction(
                    agent::UserMessageAction {
                        user_message: Some(agent::UserMessage {
                            text: "Write a Rust test".to_string(),
                            selected_context: Some(agent::SelectedContext {
                                files: vec![agent::SelectedFile {
                                    path: "main.rs".to_string(),
                                    content: "fn main() {}".to_string(),
                                    ..Default::default()
                                }],
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        };

        let chat_req = build_chat_request_from_run(&run_req, "chatgpt/gpt-5.6-luna");
        assert_eq!(chat_req.model, "gpt-5.6-luna");
        assert_eq!(chat_req.conversation_id, Some("conv-123".to_string()));
        assert_eq!(chat_req.messages.len(), 2);
        assert_eq!(chat_req.messages[0].role, Role::System);
        assert!(chat_req.messages[0].text.contains("run_terminal_command"));
        assert_eq!(chat_req.messages[1].role, Role::User);
        assert!(chat_req.messages[1].text.contains("Write a Rust test"));
        assert!(chat_req.messages[1].text.contains("main.rs"));
        assert_eq!(chat_req.tools.len(), 11);
        assert_eq!(chat_req.tool_choice, ToolChoice::Auto);
    }

    #[tokio::test]
    async fn test_agent_session_registry_exchange() {
        let registry = AgentSessionRegistry::new();
        let request_id = "test-req-abc";

        let tx = registry.get_or_create_tx(request_id);
        let mut rx = registry.take_rx(request_id);

        let chunk = Bytes::from_static(b"stream test chunk");
        tx.send(Ok(chunk.clone())).expect("send success");

        let received = rx.recv().await.expect("receive chunk");
        assert_eq!(received.unwrap(), chunk);

        registry.remove(request_id, None);
    }

    #[tokio::test]
    async fn test_agent_sse_response_stream_e2e() {
        let request_id = "agent-e2e-session-1";

        // 1. 模拟 Cursor IDE 调用 RunSSE 注册下行通道
        let bidi_id = agent::BidiRequestId {
            request_id: request_id.to_string(),
        };
        let body = Bytes::from(bidi_id.encode_to_vec());

        struct DummyUpstream;
        impl crate::upstream::Upstream for DummyUpstream {
            fn stream<'a>(
                &'a self,
                _credential: &'a crate::lane::Credential,
                _request: &'a crate::normalized::ChatRequest,
                _on_delta: crate::upstream::DeltaSink<'a>,
            ) -> crate::lane::BoxFuture<
                'a,
                Result<crate::normalized::Completion, crate::error::UpstreamError>,
            > {
                Box::pin(async { unimplemented!() })
            }
        }

        let lane = Arc::new(crate::lane::StaticLane::new(crate::lane::Credential {
            label: "test".into(),
            access_token: "".into(),
            identity: crate::identity::DeviceIdentity::derived("tok"),
        }));
        let gw = Arc::new(Gateway::single(lane, Arc::new(DummyUpstream)));

        let mut headers = HeaderMap::new();
        headers.insert("x-request-id", request_id.parse().unwrap());

        let res = handle_run_sse(State(gw.clone()), headers, body).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().get("content-type").unwrap(),
            "text/event-stream"
        );
        assert_eq!(res.headers().get("connect-protocol-version").unwrap(), "1");

        // 2. 模拟服务端推送 ThinkingDelta, TextDelta, TurnEnded, EndStream
        let tx = GLOBAL_SESSIONS.get_or_create_tx(request_id);

        let thinking = build_thinking_delta("I am thinking...".into());
        tx.send(Ok(encode_agent_server_message(&thinking))).unwrap();

        let text = build_text_delta("Hello from Nexus Agent!".into());
        tx.send(Ok(encode_agent_server_message(&text))).unwrap();

        let turn_ended = build_turn_ended(None);
        tx.send(Ok(encode_agent_server_message(&turn_ended)))
            .unwrap();

        tx.send(Ok(encode_end_stream())).unwrap();
        drop(tx);
        GLOBAL_SESSIONS.remove(request_id, None);

        // 3. 读取响应体并验证所有帧完整收到
        let body_bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("read body");

        let mut decoder = crate::connect::EnvelopeDecoder::default();
        decoder.push(&body_bytes);

        // 帧 1: ThinkingDelta
        let env1 = decoder.next_envelope().unwrap().expect("envelope 1");
        assert_eq!(env1.flags, 0);
        let msg1 = agent::AgentServerMessage::decode(&env1.data[..]).unwrap();
        assert!(format!("{:?}", msg1).contains("I am thinking..."));

        // 帧 2: TextDelta
        let env2 = decoder.next_envelope().unwrap().expect("envelope 2");
        assert_eq!(env2.flags, 0);
        let msg2 = agent::AgentServerMessage::decode(&env2.data[..]).unwrap();
        assert!(format!("{:?}", msg2).contains("Hello from Nexus Agent!"));

        // 帧 3: TurnEnded
        let env3 = decoder.next_envelope().unwrap().expect("envelope 3");
        assert_eq!(env3.flags, 0);

        // 帧 4: EndStream
        let env4 = decoder.next_envelope().unwrap().expect("envelope 4");
        assert_eq!(env4.flags, CONNECT_END_STREAM_FLAG);
        assert_eq!(&env4.data[..], b"{}");
    }

    #[test]
    fn test_default_cursor_agent_tools_schema() {
        let tools = default_cursor_agent_tools();
        assert_eq!(tools.len(), 11);

        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"run_terminal_command"));
        assert!(names.contains(&"read_file"));
        assert!(names.contains(&"edit_file"));
        assert!(names.contains(&"list_dir"));
        assert!(names.contains(&"grep_search"));
        assert!(names.contains(&"file_search"));
        assert!(names.contains(&"delete_file"));
        assert!(names.contains(&"read_lints"));
        assert!(names.contains(&"ask_question"));
        assert!(names.contains(&"update_plan"));
        assert!(names.contains(&"task"));

        for tool in &tools {
            assert!(!tool.description.is_empty());
            assert_eq!(tool.parameters["type"], "object");
            assert!(tool.parameters["properties"].is_object());
        }
    }

    #[tokio::test]
    async fn test_bidi_session_bus_exec_and_interaction_dispatch() {
        let registry = AgentSessionRegistry::new();
        let req_id = "req-session-test";
        let conv_id = "conv-session-test";

        let mut exec_rx = registry.take_exec_rx(req_id, Some(conv_id));
        let mut inter_rx = registry.take_interaction_rx(req_id, Some(conv_id));

        // 模拟客户端通过 BidiAppend 按 conv_id 投递 ExecClientMessage
        let exec_msg = agent::ExecClientMessage {
            id: 42,
            exec_id: "42".to_string(),
            message: Some(agent::exec_client_message::Message::ShellResult(
                agent::ShellResult {
                    result: Some(agent::shell_result::Result::Success(agent::ShellSuccess {
                        command: "git status".into(),
                        working_directory: "/workspace".into(),
                        exit_code: 0,
                        signal: "".into(),
                        stdout: "On branch main\nnothing to commit".into(),
                        stderr: "".into(),
                        execution_time: 15,
                        output_location: None,
                        shell_id: None,
                        interleaved_output: None,
                        pid: Some(1234),
                        ms_to_wait: None,
                        local_execution_time_ms: Some(15),
                        background_reason: None,
                        output_head: None,
                        output_tail: None,
                        elided_chars: None,
                    })),
                    sandbox_policy: None,
                    is_background: None,
                    terminals_folder: None,
                    pid: None,
                },
            )),
            ..Default::default()
        };

        registry.dispatch_exec(conv_id, exec_msg.clone());
        let received_exec = exec_rx.recv().await.expect("received exec msg");
        assert_eq!(received_exec.id, 42);

        // 模拟客户端通过 BidiAppend 按 req_id 投递 InteractionResponse
        let inter_resp = agent::InteractionResponse {
            id: 101,
            result: Some(
                agent::interaction_response::Result::AskQuestionInteractionResponse(
                    agent::AskQuestionInteractionResponse {
                        result: Some(agent::AskQuestionResult {
                            result: Some(agent::ask_question_result::Result::Success(
                                agent::AskQuestionSuccess {
                                    answers: vec![agent::ask_question_success::Answer {
                                        question_id: "q1".into(),
                                        selected_option_ids: vec!["opt_0".into()],
                                        freeform_text: "Proceed with Option A".into(),
                                    }],
                                },
                            )),
                        }),
                    },
                ),
            ),
        };

        registry.dispatch_interaction(req_id, inter_resp.clone());
        let received_inter = inter_rx.recv().await.expect("received interaction resp");
        assert_eq!(received_inter.id, 101);

        registry.remove(req_id, Some(conv_id));
    }

    #[test]
    fn test_faithful_context_preservation() {
        // 构造一个包含 16 轮完整问答的消息历史，测试网关 100% 忠实保留上下文而不做有损截断或压缩
        let mut history_messages = Vec::new();
        for i in 0..16 {
            history_messages.push(agent::ConversationHistoryMessage {
                message: Some(agent::conversation_history_message::Message::User(
                    agent::ConversationHistoryUserMessage {
                        content: vec![agent::ConversationHistoryUserContent {
                            content: Some(agent::conversation_history_user_content::Content::Text(
                                agent::ConversationHistoryTextContent {
                                    text: format!("User question {}", i),
                                },
                            )),
                        }],
                    },
                )),
            });
            history_messages.push(agent::ConversationHistoryMessage {
                message: Some(agent::conversation_history_message::Message::Assistant(
                    agent::ConversationHistoryAssistantMessage {
                        content: vec![agent::ConversationHistoryAssistantContent {
                            content: Some(
                                agent::conversation_history_assistant_content::Content::Text(
                                    agent::ConversationHistoryTextContent {
                                        text: format!("Assistant answer {}", i),
                                    },
                                ),
                            ),
                        }],
                    },
                )),
            });
        }

        let run_req = agent::AgentRunRequest {
            action: Some(agent::ConversationAction {
                action: Some(agent::conversation_action::Action::UserMessageAction(
                    agent::UserMessageAction {
                        conversation_history: Some(agent::ConversationHistory {
                            messages: history_messages,
                            ..Default::default()
                        }),
                        user_message: Some(agent::UserMessage {
                            text: "Final latest prompt".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        };

        let chat_req = build_chat_request_from_run(&run_req, "gpt-5.6-luna");
        // 网关不擅自截断任何对话历史：1 系统提示词 + 32 条多轮历史 + 1 条最新用户输入 = 34 条消息
        assert_eq!(chat_req.messages.len(), 34);
        assert_eq!(chat_req.messages[0].role, Role::System);
        assert_eq!(chat_req.messages[1].text, "User question 0");
        assert_eq!(chat_req.messages[32].text, "Assistant answer 15");
        assert_eq!(
            chat_req.messages.last().unwrap().text,
            "Final latest prompt"
        );
    }

    #[test]
    fn test_multi_turn_history_restoration_from_session_cache() {
        let conv_id = "conv-cache-test-999";
        // 模拟第 1 轮结束后存入网关会话池
        COMPOSER_CONVERSATION_HISTORY
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                conv_id.to_string(),
                ComposerConversationRecord {
                    last_updated: Instant::now(),
                    messages: vec![
                        Message::text(Role::User, "Hello assistant!"),
                        Message::text(Role::Assistant, "Hello! I am your AI assistant."),
                    ],
                    last_subagent_id: Some("subagent_test_42".to_string()),
                },
            );

        // 模拟 Cursor 第 2 轮请求（包含 prepend_user_messages 和当前问题）
        let run_req = agent::AgentRunRequest {
            conversation_id: Some(conv_id.to_string()),
            action: Some(agent::ConversationAction {
                action: Some(agent::conversation_action::Action::UserMessageAction(
                    agent::UserMessageAction {
                        prepend_user_messages: vec![agent::UserMessage {
                            text: "Hello assistant!".to_string(),
                            ..Default::default()
                        }],
                        user_message: Some(agent::UserMessage {
                            text: "What did you say earlier?".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        };

        let chat_req = build_chat_request_from_run(&run_req, "gpt-5.6-luna");

        // 验证结构：
        // [0] System (AGENT_SYSTEM_PROMPT)
        // [1] User ("Hello assistant!")
        // [2] Assistant ("Hello! I am your AI assistant.")
        // [3] User ("What did you say earlier?")
        assert_eq!(chat_req.messages.len(), 4);
        assert_eq!(chat_req.messages[0].role, Role::System);
        assert_eq!(chat_req.messages[1].role, Role::User);
        assert_eq!(chat_req.messages[1].text, "Hello assistant!");
        assert_eq!(chat_req.messages[2].role, Role::Assistant);
        assert_eq!(chat_req.messages[2].text, "Hello! I am your AI assistant.");
        assert_eq!(chat_req.messages[3].role, Role::User);
        assert_eq!(chat_req.messages[3].text, "What did you say earlier?");
    }

    #[test]
    fn test_multi_turn_history_restoration_from_protobuf_turns() {
        use prost::Message as _;

        // 构造一个包含 UserMessage 和 AssistantMessage 的 AgentConversationTurnStructure
        let user_msg = agent::UserMessage {
            text: "Explain quantum computing in one sentence.".to_string(),
            ..Default::default()
        };
        let mut user_msg_bytes = Vec::new();
        user_msg.encode(&mut user_msg_bytes).unwrap();

        let asst_step = agent::ConversationStep {
            message: Some(agent::conversation_step::Message::AssistantMessage(
                agent::AssistantMessage {
                    text: "Quantum computing harnesses quantum mechanics to process information exponentially faster.".to_string(),
                },
            )),
        };
        let mut asst_step_bytes = Vec::new();
        asst_step.encode(&mut asst_step_bytes).unwrap();

        let turn_struct = agent::ConversationTurnStructure {
            turn: Some(
                agent::conversation_turn_structure::Turn::AgentConversationTurn(
                    agent::AgentConversationTurnStructure {
                        user_message: user_msg_bytes,
                        steps: vec![asst_step_bytes],
                        ..Default::default()
                    },
                ),
            ),
        };
        let mut turn_struct_bytes = Vec::new();
        turn_struct.encode(&mut turn_struct_bytes).unwrap();

        // 模拟带有 conversation_state 的 Cursor 请求
        let run_req = agent::AgentRunRequest {
            conversation_id: Some("conv-proto-test-888".to_string()),
            conversation_state: Some(agent::ConversationStateStructure {
                turns: vec![turn_struct_bytes],
                ..Default::default()
            }),
            action: Some(agent::ConversationAction {
                action: Some(agent::conversation_action::Action::UserMessageAction(
                    agent::UserMessageAction {
                        user_message: Some(agent::UserMessage {
                            text: "Give me an example.".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        };

        let chat_req = build_chat_request_from_run(&run_req, "gpt-5.6-luna");

        assert_eq!(chat_req.messages.len(), 4);
        assert_eq!(chat_req.messages[0].role, Role::System);
        assert_eq!(chat_req.messages[1].role, Role::User);
        assert_eq!(
            chat_req.messages[1].text,
            "Explain quantum computing in one sentence."
        );
        assert_eq!(chat_req.messages[2].role, Role::Assistant);
        assert!(chat_req.messages[2].text.contains("exponentially faster"));
        assert_eq!(chat_req.messages[3].role, Role::User);
        assert_eq!(chat_req.messages[3].text, "Give me an example.");
    }

    #[test]
    fn edits_only_land_when_the_snippet_matches_exactly_once() {
        let file = "fn a() {}\nfn b() {}\nfn a() {}\n";
        assert_eq!(
            replace_exactly_once(file, "fn b() {}", "fn c() {}", "x.rs").unwrap(),
            "fn a() {}\nfn c() {}\nfn a() {}\n"
        );
        assert!(replace_exactly_once(file, "fn a() {}", "", "x.rs")
            .unwrap_err()
            .contains("2 times"));
        assert!(replace_exactly_once(file, "fn z()", "", "x.rs")
            .unwrap_err()
            .contains("not found"));

        assert!(looks_line_numbered("1|use std;\n2|fn main() {}\n"));
        assert!(looks_line_numbered(
            "     1\tuse std;\n     2\tfn main() {}\n"
        ));
        assert!(!looks_line_numbered("use std;\n\nfn main() {}\n"));
        assert!(
            !looks_line_numbered("2024 was a year\n"),
            "只有一行不下结论"
        );
    }

    #[test]
    fn file_search_on_a_directory_tree_works_like_find_name() {
        use agent::ls_directory_tree_node::File;
        let file = |name: &str| File {
            name: name.into(),
            terminal_metadata: None,
        };
        let root = agent::LsDirectoryTreeNode {
            abs_path: "/w".into(),
            children_files: vec![file("Cargo.toml"), file("README.md")],
            children_dirs: vec![agent::LsDirectoryTreeNode {
                abs_path: "/w/src".into(),
                children_files: vec![file("main.rs"), file("Main.ts"), file("lib.rs")],
                ..Default::default()
            }],
            ..Default::default()
        };
        let search = |q: &str| {
            let mut out = Vec::new();
            collect_matching_files(&root, q, &mut out);
            out.iter().map(|p| p.replace('\\', "/")).collect::<Vec<_>>()
        };
        assert_eq!(search("main"), ["/w/src/main.rs", "/w/src/Main.ts"]);
        assert_eq!(search("*.rs"), ["/w/src/main.rs", "/w/src/lib.rs"]);
        assert_eq!(search("?ain.t"), ["/w/src/Main.ts"]);
        assert!(search("nothing").is_empty());
        assert_eq!(search("").len(), 5);
    }

    #[test]
    fn file_search_paths_can_only_be_a_starting_point_for_find() {
        assert_eq!(
            find_command("-delete", "x"),
            "find './-delete' -maxdepth 10 -name '*x*' -not -path '*/.git/*' -not -path '*/node_modules/*' -not -path '*/target/*'"
        );
        assert!(find_command("!", "x").starts_with("find './!' "));
        assert!(find_command("src", "x").starts_with("find './src' "));
        assert!(find_command(".", "x").starts_with("find '.' "));
        assert!(find_command("/abs/dir", "x").starts_with("find '/abs/dir' "));
        assert!(find_command("../up", "x").starts_with("find '../up' "));
        assert!(
            find_command(".", "'; rm -rf ~; '").contains(r"-name '*'\''; rm -rf ~; '\''*'"),
            "查询词只是 -name 的一个参数"
        );
        assert!(
            find_command(".", "src/**/*.rs").contains("-type f"),
            "含路径分隔符时走全路径 Glob 过滤而非 basename -name"
        );
    }

    #[test]
    fn failed_commands_hand_the_model_their_stdout_too() {
        assert_eq!(
            shell_output_text(None, "test x ... FAILED", "error: 1 test failed"),
            "test x ... FAILED\nerror: 1 test failed"
        );
        assert_eq!(
            shell_output_text(Some("in order"), "out", "err"),
            "in order"
        );
        assert_eq!(shell_output_text(Some("  "), "", "err"), "err");
        assert_eq!(shell_output_text(None, "", ""), "");
    }

    #[test]
    fn test_variant_suffix_effort_and_custom_system_prompt_in_run_request() {
        let run_req = agent::AgentRunRequest {
            requested_model: Some(agent::RequestedModel {
                model_id: "gpt-5.4 (Nexus)[context=1m,effort=max,fast=false]".to_string(),
                ..Default::default()
            }),
            custom_system_prompt: Some("Always use snake_case and avoid unwrap().".to_string()),
            conversation_id: Some("conv-variant-spec-1".to_string()),
            action: Some(agent::ConversationAction {
                action: Some(agent::conversation_action::Action::UserMessageAction(
                    agent::UserMessageAction {
                        user_message: Some(agent::UserMessage {
                            text: "Refactor parser".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        };

        let chat_req = build_chat_request_from_run(&run_req, "chatgpt/gpt-5.4");
        assert_eq!(chat_req.model, "gpt-5.4");
        assert_eq!(
            chat_req.raw_inbound.as_ref().map(|r| r.body.as_ref()),
            Some(&serde_json::json!({ "reasoning_effort": "xhigh" }))
        );
        assert_eq!(chat_req.messages[0].role, Role::System);
        assert!(chat_req.messages[0]
            .text
            .contains("Always use snake_case and avoid unwrap()."));
    }

    #[test]
    fn test_multi_turn_tool_output_preservation_no_amnesia() {
        use prost::Message as _;

        let conv_id = "conv-tool-amnesia-fix-42";
        GLOBAL_SESSIONS.record_tool_result(
            Some(conv_id),
            Some("req-tool-amnesia-42"),
            ToolResult {
                tool_call_id: "tc_read_router_1".to_string(),
                tool_name: "read_file".to_string(),
                text: "pub fn is_custom_model_id() -> bool { true }".to_string(),
                is_error: false,
                images: Vec::new(),
            },
        );

        let user_msg = agent::UserMessage {
            text: "Inspect router.rs".to_string(),
            ..Default::default()
        };
        let step_think = agent::ConversationStep {
            message: Some(agent::conversation_step::Message::ThinkingMessage(
                agent::ThinkingMessage {
                    text: "Reading router.rs first.".to_string(),
                    ..Default::default()
                },
            )),
        };
        let step_tc = agent::ConversationStep {
            message: Some(agent::conversation_step::Message::ToolCall(
                agent::ToolCall {
                    tool_call_id: Some("tc_read_router_1".to_string()),
                    tool: Some(agent::tool_call::Tool::ReadToolCall(agent::ReadToolCall {
                        args: Some(agent::ReadToolArgs {
                            path: "src/cursor/router.rs".to_string(),
                            ..Default::default()
                        }),
                        result: None,
                    })),
                    ..Default::default()
                },
            )),
        };
        let step_answer = agent::ConversationStep {
            message: Some(agent::conversation_step::Message::AssistantMessage(
                agent::AssistantMessage {
                    text: "router.rs defines is_custom_model_id.".to_string(),
                },
            )),
        };

        let turn_struct = agent::ConversationTurnStructure {
            turn: Some(
                agent::conversation_turn_structure::Turn::AgentConversationTurn(
                    agent::AgentConversationTurnStructure {
                        user_message: user_msg.encode_to_vec(),
                        steps: vec![
                            step_think.encode_to_vec(),
                            step_tc.encode_to_vec(),
                            step_answer.encode_to_vec(),
                        ],
                        ..Default::default()
                    },
                ),
            ),
        };

        let run_req = agent::AgentRunRequest {
            conversation_id: Some(conv_id.to_string()),
            conversation_state: Some(agent::ConversationStateStructure {
                turns: vec![turn_struct.encode_to_vec()],
                ..Default::default()
            }),
            action: Some(agent::ConversationAction {
                action: Some(agent::conversation_action::Action::UserMessageAction(
                    agent::UserMessageAction {
                        user_message: Some(agent::UserMessage {
                            text: "What exact code was inside router.rs?".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        };

        let chat_req = build_chat_request_from_run(&run_req, "claude/claude-sonnet-4-6");
        // [0] System, [1] User, [2] Assistant(tool_call), [3] Tool(real content), [4] Assistant(answer), [5] User(follow-up)
        assert_eq!(chat_req.messages.len(), 6);
        assert_eq!(chat_req.messages[2].role, Role::Assistant);
        assert_eq!(chat_req.messages[2].tool_calls.len(), 1);
        assert_eq!(chat_req.messages[3].role, Role::Tool);
        assert_eq!(
            chat_req.messages[3].tool_results[0].text,
            "pub fn is_custom_model_id() -> bool { true }"
        );
        assert_ne!(
            chat_req.messages[3].tool_results[0].text,
            "[Previous action completed]"
        );
        assert_eq!(chat_req.messages[4].role, Role::Assistant);
        assert!(chat_req.messages[4]
            .text
            .contains("router.rs defines is_custom_model_id"));
        assert_eq!(chat_req.messages[5].role, Role::User);
    }

    #[test]
    fn test_path_aware_glob_matching_and_exclusions() {
        use agent::ls_directory_tree_node::File;
        let file = |name: &str| File {
            name: name.into(),
            terminal_metadata: None,
        };
        let root = agent::LsDirectoryTreeNode {
            abs_path: "/repo".into(),
            children_files: vec![file("Cargo.toml")],
            children_dirs: vec![
                agent::LsDirectoryTreeNode {
                    abs_path: "/repo/.git".into(),
                    children_files: vec![file("config"), file("router.rs")],
                    ..Default::default()
                },
                agent::LsDirectoryTreeNode {
                    abs_path: "/repo/node_modules".into(),
                    children_files: vec![file("index.js"), file("router.rs")],
                    ..Default::default()
                },
                agent::LsDirectoryTreeNode {
                    abs_path: "/repo/target".into(),
                    children_files: vec![file("router.rs")],
                    ..Default::default()
                },
                agent::LsDirectoryTreeNode {
                    abs_path: "/repo/crates".into(),
                    children_dirs: vec![agent::LsDirectoryTreeNode {
                        abs_path: "/repo/crates/aetherhub-gateway".into(),
                        children_dirs: vec![agent::LsDirectoryTreeNode {
                            abs_path: "/repo/crates/aetherhub-gateway/src".into(),
                            children_files: vec![file("server.rs")],
                            children_dirs: vec![agent::LsDirectoryTreeNode {
                                abs_path: "/repo/crates/aetherhub-gateway/src/cursor".into(),
                                children_files: vec![
                                    file("mod.rs"),
                                    file("router.rs"),
                                    file("agent_server.rs"),
                                ],
                                ..Default::default()
                            }],
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let search = |q: &str| {
            let mut out = Vec::new();
            collect_matching_files(&root, q, &mut out);
            out.iter().map(|p| p.replace('\\', "/")).collect::<Vec<_>>()
        };

        assert_eq!(
            search("crates/**/router.rs"),
            ["/repo/crates/aetherhub-gateway/src/cursor/router.rs"]
        );
        assert_eq!(
            search("src/cursor/{mod,router}.rs"),
            [
                "/repo/crates/aetherhub-gateway/src/cursor/mod.rs",
                "/repo/crates/aetherhub-gateway/src/cursor/router.rs"
            ]
        );
        assert_eq!(
            search("cursor/*.rs").len(),
            3,
            "excluded .git, node_modules, and target must never pollute matches"
        );

        let shell_stdout = "./.git/router.rs\n./target/debug/router.rs\n./node_modules/pkg/router.rs\n./crates/aetherhub-gateway/src/cursor/router.rs\n";
        let filtered = filter_shell_found_paths(".", shell_stdout, "crates/**/router.rs");
        assert_eq!(
            filtered,
            ["./crates/aetherhub-gateway/src/cursor/router.rs"]
        );
    }

    #[test]
    fn test_rich_selected_context_and_images_preserve_cache_and_attachments() {
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR".to_vec();
        let run_req = agent::AgentRunRequest {
            pre_fetched_blobs: vec![agent::PreFetchedBlob {
                id: b"img-blob-1".to_vec(),
                value: png_bytes,
            }],
            action: Some(agent::ConversationAction {
                action: Some(agent::conversation_action::Action::UserMessageAction(
                    agent::UserMessageAction {
                        conversation_history: Some(agent::ConversationHistory {
                            messages: vec![agent::ConversationHistoryMessage {
                                message: Some(agent::conversation_history_message::Message::User(
                                    agent::ConversationHistoryUserMessage {
                                        content: vec![agent::ConversationHistoryUserContent {
                                            content: Some(
                                                agent::conversation_history_user_content::Content::Image(
                                                    agent::ConversationHistoryImageContent {
                                                        data: "data:image/jpeg;base64,/9j/4AAQSkZJRg==".to_string(),
                                                        mime_type: Some("image/jpeg".to_string()),
                                                    },
                                                ),
                                            ),
                                        }],
                                    },
                                )),
                            }],
                            ..Default::default()
                        }),
                        user_message: Some(agent::UserMessage {
                            text: "Fix the layout bug shown in screenshot".to_string(),
                            selected_context: Some(agent::SelectedContext {
                                selected_images: vec![agent::SelectedImage {
                                    path: "ui.png".to_string(),
                                    mime_type: "image/png".to_string(),
                                    data_or_blob_id: Some(
                                        agent::selected_image::DataOrBlobId::BlobId(
                                            b"img-blob-1".to_vec(),
                                        ),
                                    ),
                                    ..Default::default()
                                }],
                                folders: vec![agent::SelectedFolder {
                                    path: "apps/desktop/src".to_string(),
                                    ..Default::default()
                                }],
                                terminals: vec![agent::SelectedTerminal {
                                    title: Some("zsh".to_string()),
                                    content: "npm run build -> error TS2322".to_string(),
                                    ..Default::default()
                                }],
                                git_diff: Some(agent::SelectedGitDiff {
                                    content: "+flex-direction: column;".to_string(),
                                    ..Default::default()
                                }),
                                git_commits: vec![agent::SelectedGitCommit {
                                    sha: "abc1234".to_string(),
                                    message: "feat: add sidebar".to_string(),
                                    diff: "+<Sidebar />".to_string(),
                                    ..Default::default()
                                }],
                                documentations: vec![agent::SelectedDocumentation {
                                    doc_id: "doc-tailwind".to_string(),
                                    name: "Tailwind Docs".to_string(),
                                }],
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        };

        let chat_req = build_chat_request_from_run(&run_req, "claude/claude-opus-4-6");
        assert_eq!(
            chat_req
                .messages
                .iter()
                .filter(|m| m.role == Role::System)
                .count(),
            1,
            "SelectedContext must be attached to User message, not pushed as trailing System message"
        );
        // History image message preserved even with empty text
        assert_eq!(chat_req.messages[1].role, Role::User);
        assert_eq!(chat_req.messages[1].images.len(), 1);
        assert_eq!(chat_req.messages[1].images[0].mime_type, "image/jpeg");

        let cur_user = chat_req.messages.last().expect("latest user msg");
        assert_eq!(cur_user.role, Role::User);
        assert_eq!(cur_user.images.len(), 1);
        assert_eq!(cur_user.images[0].mime_type, "image/png");
        assert!(cur_user.text.contains("apps/desktop/src"));
        assert!(cur_user.text.contains("npm run build -> error TS2322"));
        assert!(cur_user.text.contains("+flex-direction: column;"));
        assert!(cur_user.text.contains("abc1234"));
        assert!(cur_user.text.contains("Tailwind Docs"));
    }

    #[test]
    fn test_delete_error_flags_edit_diff_image_magic_and_cancel_abort() {
        let (_, rej_err) = classify_delete_result(
            "secret.env",
            &agent::DeleteResult {
                result: Some(agent::delete_result::Result::Rejected(
                    agent::DeleteRejected {
                        path: "secret.env".to_string(),
                        reason: "User declined".to_string(),
                    },
                )),
            },
        );
        assert!(rej_err, "DeleteResult::Rejected must set is_error = true");

        let (_, perm_err) = classify_delete_result(
            "readonly.lock",
            &agent::DeleteResult {
                result: Some(agent::delete_result::Result::PermissionDenied(
                    agent::DeletePermissionDenied {
                        path: "readonly.lock".to_string(),
                        client_visible_error: "EACCES".to_string(),
                        is_readonly: true,
                    },
                )),
            },
        );
        assert!(
            perm_err,
            "DeleteResult::PermissionDenied must set is_error = true"
        );

        let (added, removed, diff) = compute_edit_diff_stats(
            "src/lib.rs",
            Some("fn a() {}\nfn old() {}\n"),
            "fn a() {}\nfn new_one() {}\nfn new_two() {}\n",
        );
        assert_eq!(added, 2);
        assert_eq!(removed, 1);
        assert!(diff.contains("-fn old() {}"));
        assert!(diff.contains("+fn new_one() {}"));

        assert_eq!(
            detect_image_magic(b"\x89PNG\r\n\x1a\nxxxx"),
            Some("image/png")
        );
        assert_eq!(
            detect_image_magic(&[0xff, 0xd8, 0xff, 0xe0, 0, 0x10, 0, 0, 0, 0, 0, 0]),
            Some("image/jpeg")
        );
        assert_eq!(
            detect_image_magic(b"RIFF\x24\x00\x00\x00WEBP"),
            Some("image/webp")
        );
        assert_eq!(
            detect_image_magic(b"GIF89a\x01\x00\x01\x00"),
            Some("image/gif")
        );
        assert_eq!(detect_image_magic(b"plain rust source"), None);

        // CancelAction on active tool execution emits ExecServerAbort on downstream channel
        let registry = AgentSessionRegistry::new();
        let _tx = registry.get_or_create_tx("req-cancel-test");
        registry.register_aliases("req-cancel-test", Some("conv-cancel-test"));
        let mut rx = registry.take_rx("req-cancel-test");
        let handle = registry
            .get_handle("conv-cancel-test")
            .expect("alias registered after handle creation");
        handle.set_active_exec(77);
        assert!(registry.cancel_session(None, Some("conv-cancel-test")));

        let frame = rx.try_recv().expect("abort frame").expect("ok bytes");
        let abort_msg = agent::AgentServerMessage::decode(&frame[5..]).expect("decode abort");
        assert!(matches!(
            abort_msg.message,
            Some(
                agent::agent_server_message::Message::ExecServerControlMessage(
                    agent::ExecServerControlMessage {
                        message: Some(agent::exec_server_control_message::Message::Abort(
                            agent::ExecServerAbort { id: 77 }
                        ))
                    }
                )
            )
        ));
    }

    #[test]
    fn test_plan_resume_summarize_actions_and_mcp_rules_extraction() {
        // 1. StartPlanAction carries user_message + RequestContext (rules, MCP tools, Windows env)
        let start_plan_req = agent::AgentRunRequest {
            mcp_tools: Some(agent::McpTools {
                mcp_tools: vec![agent::McpToolDefinition {
                    name: "github:create_issue".into(),
                    provider_identifier: "github".into(),
                    tool_name: "create_issue".into(),
                    description: "Create a GitHub issue".into(),
                    input_schema: None,
                    input_schema_json: Some(
                        r#"{"type":"object","properties":{"title":{"type":"string"}},"required":["title"]}"#
                            .into(),
                    ),
                }],
            }),
            action: Some(agent::ConversationAction {
                action: Some(agent::conversation_action::Action::StartPlanAction(
                    agent::StartPlanAction {
                        user_message: Some(agent::UserMessage {
                            text: "Design the auth middleware".into(),
                            ..Default::default()
                        }),
                        request_context: Some(agent::RequestContext {
                            rules: vec![agent::CursorRule {
                                full_path: ".cursor/rules/rust.mdc".into(),
                                content: "Prefer zero-copy Bytes over Vec<u8>.".into(),
                                ..Default::default()
                            }],
                            mcp_instructions: vec![agent::McpInstructions {
                                server_name: "GitHub".into(),
                                instructions: "Always check existing issues first.".into(),
                                server_identifier: "github".into(),
                            }],
                            env: Some(agent::RequestContextEnv {
                                os_version: "Windows_NT 10.0.22631".into(),
                                shell: "powershell.exe".into(),
                                workspace_paths: vec![r"C:\repo\nexus".into()],
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        is_spec: false,
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        };

        assert!(request_indicates_windows_client(&start_plan_req, false));
        let (chat_req, mcp_map) =
            build_agent_turn_plan(&start_plan_req, "claude/claude-sonnet-4-6");
        assert!(chat_req.messages[0]
            .text
            .contains("Prefer zero-copy Bytes over Vec<u8>."));
        assert!(chat_req.messages[0]
            .text
            .contains("Always check existing issues first."));
        assert_eq!(chat_req.messages[1].role, Role::User);
        assert!(chat_req.messages[1].text.contains("[Plan Mode]"));
        assert!(chat_req.messages[1]
            .text
            .contains("Design the auth middleware"));
        assert!(chat_req
            .tools
            .iter()
            .any(|t| t.name == "github_create_issue"));
        assert!(mcp_map.contains_key("github_create_issue"));

        // 2. ResumeAction, ExecutePlanAction, SummarizeAction, and empty action NEVER emit System-only messages
        for act in [
            Some(agent::conversation_action::Action::ResumeAction(
                agent::ResumeAction::default(),
            )),
            Some(agent::conversation_action::Action::SummarizeAction(
                agent::SummarizeAction {},
            )),
            Some(agent::conversation_action::Action::ExecutePlanAction(
                agent::ExecutePlanAction {
                    plan_file_content: Some("1. Update router\n2. Add tests".into()),
                    ..Default::default()
                },
            )),
            None,
        ] {
            let r = agent::AgentRunRequest {
                action: Some(agent::ConversationAction {
                    action: act,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let built = build_chat_request_from_run(&r, "chatgpt/gpt-5.4");
            assert!(
                built.messages.iter().any(|m| m.role == Role::User),
                "Every non-cancel turn MUST contain at least one User message"
            );
        }
    }

    #[tokio::test]
    async fn test_mcp_tool_read_lints_and_windows_file_search_roundtrip() {
        struct NoopUpstream;
        impl crate::upstream::Upstream for NoopUpstream {
            fn stream<'a>(
                &'a self,
                _credential: &'a crate::lane::Credential,
                _request: &'a crate::normalized::ChatRequest,
                _on_delta: crate::upstream::DeltaSink<'a>,
            ) -> crate::lane::BoxFuture<
                'a,
                Result<crate::normalized::Completion, crate::error::UpstreamError>,
            > {
                Box::pin(async { unimplemented!() })
            }
        }

        let cred = crate::lane::Credential {
            label: "test".into(),
            access_token: "tok".into(),
            identity: crate::identity::DeviceIdentity::derived("tok"),
        };
        let lane: Arc<dyn Lane> = Arc::new(crate::lane::StaticLane::new(cred.clone()));
        let upstream: Arc<dyn Upstream> = Arc::new(NoopUpstream);
        let (tx, mut out_rx) = mpsc::unbounded_channel::<Result<Bytes, std::io::Error>>();
        let (exec_tx, mut exec_rx) = mpsc::unbounded_channel();
        let (_inter_tx, mut inter_rx) = mpsc::unbounded_channel();

        let mut mcp_map = HashMap::new();
        mcp_map.insert(
            "github_get_issue".to_string(),
            agent::McpToolDefinition {
                name: "github:get_issue".into(),
                provider_identifier: "github".into(),
                tool_name: "get_issue".into(),
                description: "Fetch issue".into(),
                input_schema: None,
                input_schema_json: None,
            },
        );

        // 1. MCP Tool Call roundtrip (Text + PNG Image content)
        let exec_tx_mcp = exec_tx.clone();
        tokio::spawn(async move {
            while let Some(Ok(frame)) = out_rx.recv().await {
                let msg = agent::AgentServerMessage::decode(&frame[5..]).unwrap();
                if let Some(agent::agent_server_message::Message::ExecServerMessage(em)) =
                    msg.message
                {
                    match em.message {
                        Some(agent::exec_server_message::Message::McpArgs(ma)) => {
                            assert_eq!(ma.name, "github:get_issue");
                            assert_eq!(ma.provider_identifier, "github");
                            assert_eq!(ma.tool_name, "get_issue");
                            let _ = exec_tx_mcp.send(agent::ExecClientMessage {
                                id: em.id,
                                exec_id: em.exec_id,
                                message: Some(agent::exec_client_message::Message::McpResult(
                                    agent::McpResult {
                                        result: Some(agent::mcp_result::Result::Success(
                                            agent::McpSuccess {
                                                content: vec![
                                                    agent::McpToolResultContentItem {
                                                        content: Some(
                                                            agent::mcp_tool_result_content_item::Content::Text(
                                                                agent::McpTextContent {
                                                                    text: "Issue #42: Fix relay".into(),
                                                                    output_location: None,
                                                                },
                                                            ),
                                                        ),
                                                    },
                                                    agent::McpToolResultContentItem {
                                                        content: Some(
                                                            agent::mcp_tool_result_content_item::Content::Image(
                                                                agent::McpImageContent {
                                                                    data: b"\x89PNG\r\n\x1a\n1234".to_vec(),
                                                                    mime_type: "image/png".into(),
                                                                },
                                                            ),
                                                        ),
                                                    },
                                                ],
                                                is_error: false,
                                                structured_content: None,
                                            },
                                        )),
                                    },
                                )),
                                ..Default::default()
                            });
                        }
                        Some(agent::exec_server_message::Message::DiagnosticsArgs(da)) => {
                            assert_eq!(da.path, "src/lib.rs");
                            let _ = exec_tx_mcp.send(agent::ExecClientMessage {
                                id: em.id,
                                exec_id: em.exec_id,
                                message: Some(
                                    agent::exec_client_message::Message::DiagnosticsResult(
                                        agent::DiagnosticsResult {
                                            result: Some(
                                                agent::diagnostics_result::Result::Success(
                                                    agent::DiagnosticsSuccess {
                                                        path: "src/lib.rs".into(),
                                                        diagnostics: vec![agent::Diagnostic {
                                                            severity: 1,
                                                            range: None,
                                                            message: "unused variable `x`".into(),
                                                            source: "rustc".into(),
                                                            code: "E0001".into(),
                                                            is_stale: false,
                                                        }],
                                                        total_diagnostics: 1,
                                                    },
                                                ),
                                            ),
                                        },
                                    ),
                                ),
                                ..Default::default()
                            });
                        }
                        Some(agent::exec_server_message::Message::LsArgs(_)) => {
                            let _ = exec_tx_mcp.send(agent::ExecClientMessage {
                                id: em.id,
                                exec_id: em.exec_id,
                                message: Some(agent::exec_client_message::Message::LsResult(
                                    agent::LsResult {
                                        result: Some(agent::ls_result::Result::Success(
                                            agent::LsSuccess {
                                                directory_tree_root: Some(
                                                    agent::LsDirectoryTreeNode {
                                                        abs_path: r"C:\repo".into(),
                                                        children_files: vec![
                                                            agent::ls_directory_tree_node::File {
                                                                name: "router.rs".into(),
                                                                terminal_metadata: None,
                                                            },
                                                        ],
                                                        ..Default::default()
                                                    },
                                                ),
                                            },
                                        )),
                                    },
                                )),
                                ..Default::default()
                            });
                        }
                        Some(agent::exec_server_message::Message::ShellArgs(sa)) => {
                            panic!(
                                "Windows client file_search MUST NOT invoke POSIX ShellArgs: {}",
                                sa.command
                            );
                        }
                        _ => {}
                    }
                }
            }
        });

        let mcp_tc = crate::normalized::ToolCall {
            id: "tc_mcp_1".into(),
            name: "github_get_issue".into(),
            arguments: r#"{"issue_number":42}"#.into(),
        };
        let mcp_out = execute_agent_tool_call(
            &lane,
            &upstream,
            &cred,
            "claude/claude-sonnet-4-6",
            None,
            None,
            false,
            &mcp_map,
            &tx,
            &mut exec_rx,
            &mut inter_rx,
            &mcp_tc,
            10,
        )
        .await;
        assert!(!mcp_out.is_error);
        assert_eq!(mcp_out.output, "Issue #42: Fix relay");
        assert_eq!(mcp_out.images.len(), 1);
        assert_eq!(mcp_out.images[0].mime_type, "image/png");

        // 2. read_lints roundtrip
        let lints_tc = crate::normalized::ToolCall {
            id: "tc_lints_1".into(),
            name: "read_lints".into(),
            arguments: r#"{"paths":["src/lib.rs"]}"#.into(),
        };
        let lints_out = execute_agent_tool_call(
            &lane,
            &upstream,
            &cred,
            "claude/claude-sonnet-4-6",
            None,
            None,
            false,
            &mcp_map,
            &tx,
            &mut exec_rx,
            &mut inter_rx,
            &lints_tc,
            11,
        )
        .await;
        assert!(!lints_out.is_error);
        assert!(lints_out
            .output
            .contains("[ERROR] src/lib.rs: unused variable `x` [rustc:E0001]"));

        // 3. Windows client file_search uses LsArgs instead of POSIX `find`
        let win_glob_tc = crate::normalized::ToolCall {
            id: "tc_win_glob_1".into(),
            name: "file_search".into(),
            arguments: r#"{"query":"*.rs"}"#.into(),
        };
        let win_out = execute_agent_tool_call(
            &lane,
            &upstream,
            &cred,
            "claude/claude-sonnet-4-6",
            None,
            None,
            true,
            &mcp_map,
            &tx,
            &mut exec_rx,
            &mut inter_rx,
            &win_glob_tc,
            12,
        )
        .await;
        assert!(!win_out.is_error);
        assert!(win_out.output.contains("router.rs"));
    }

    #[tokio::test]
    async fn test_sub_key_cursor_jwt_billing_and_client_route_override_e2e() {
        struct EchoAgentUpstream;
        impl crate::upstream::Upstream for EchoAgentUpstream {
            fn stream<'a>(
                &'a self,
                _credential: &'a crate::lane::Credential,
                request: &'a crate::normalized::ChatRequest,
                on_delta: crate::upstream::DeltaSink<'a>,
            ) -> crate::lane::BoxFuture<
                'a,
                Result<crate::normalized::Completion, crate::error::UpstreamError>,
            > {
                Box::pin(async move {
                    on_delta(Delta::Text(format!("Routed={}", request.model)));
                    Ok(crate::normalized::Completion {
                        text: format!("Routed={}", request.model),
                        thinking: String::new(),
                        tool_calls: Vec::new(),
                        finish_reason: crate::normalized::FinishReason::Stop,
                        usage: crate::normalized::Usage {
                            input_tokens: 1_000,
                            output_tokens: 500,
                            ..Default::default()
                        },
                        usage_measured: true,
                        routed_model: Some("claude-sonnet-4-6".into()),
                        ttft_ms: Some(12),
                        turn_ms: 25,
                        raw_response: None,
                        thinking_signature: None,
                        redacted_thinking: None,
                    })
                })
            }
        }

        let cred = crate::lane::Credential {
            label: "claude-pool@example.com".into(),
            access_token: "sk-ant-test".into(),
            identity: crate::identity::DeviceIdentity::derived("sk-ant-test"),
        };
        let lane: Arc<dyn Lane> = Arc::new(crate::lane::StaticLane::new(cred));
        let upstream: Arc<dyn Upstream> = Arc::new(EchoAgentUpstream);

        let db = Arc::new(aetherhub_store::Db::open_in_memory().unwrap());
        let secrets: Arc<dyn aetherhub_store::SecretStore> =
            Arc::new(aetherhub_store::MemorySecrets::durable_for_tests());
        let store = Arc::new(crate::sub_keys::SubKeyStore::load(
            db.clone(),
            secrets,
            Some("nxk-master-root".into()),
        ));

        let mut sk_routes = std::collections::BTreeMap::new();
        sk_routes.insert(
            "cursor".to_string(),
            crate::routes::ClientRoute {
                model: "claude/claude-sonnet-4-6".to_string(),
                opus: None,
                haiku: None,
                fable: None,
                context1m: false,
                aliases: vec![],
            },
        );
        let created = store
            .create(crate::sub_keys::SubKeyInput {
                label: "Cursor Team Key".into(),
                per_request_micros: Some(25_000),
                allowed_channels: Some(vec!["claude".into()]),
                client_routes: Some(sk_routes),
                quota_micros: Some(10_000_000),
                rpm_limit: Some(60),
                ..Default::default()
            })
            .expect("create sub-key");

        let cursor_jwt = store
            .mint_cursor_jwt(Some(&created.sub_key.id), "nxk-master-root")
            .expect("mint sub-key cursor jwt");

        let log = Arc::new(crate::reqlog::RequestLog::new());
        let ledger = Arc::new(crate::ledger::Ledger::new(db.clone()));

        let gw = Arc::new(Gateway {
            channels: crate::channel::ChannelRegistry::new(crate::channel::cursor_channel(
                lane.clone(),
                upstream.clone(),
            ))
            .with(crate::channel::Channel {
                id: crate::channel::CLAUDE,
                platform: crate::channel::CLAUDE,
                label: "Claude",
                vendor: "anthropic",
                prefixes: &["claude/"],
                lane,
                upstream,
                gate: Arc::new(crate::channel::OpenGate),
                passthrough: false,
            })
            .into(),
            api_key: Some("nxk-master-root".into()),
            keyring: store.keyring(),
            sub_keys: Some(store.clone()),
            channel_store: None,
            ledger: Some(ledger.clone()),
            media_jobs: None,
            routes: Arc::default(),
            log: Some(log.clone()),
            mesh: None,
            bound_port: None,
            public_url: Arc::default(),
            response_cache: Arc::default(),
            session_affinity: Arc::default(),
        });

        let listener = crate::server::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(crate::server::serve(
            listener,
            crate::server::router(gw),
            std::future::pending(),
        ));

        let run_req = agent::AgentRunRequest {
            conversation_id: Some("conv-billing-e2e-1".into()),
            requested_model: Some(agent::RequestedModel {
                model_id: "auto".into(),
                ..Default::default()
            }),
            action: Some(agent::ConversationAction {
                action: Some(agent::conversation_action::Action::UserMessageAction(
                    agent::UserMessageAction {
                        user_message: Some(agent::UserMessage {
                            text: "Hello via Sub-Key".into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        };
        let client_msg = agent::AgentClientMessage {
            message: Some(agent::agent_client_message::Message::RunRequest(run_req)),
        };
        let framed = crate::connect::Envelope::message(client_msg.encode_to_vec()).encode();

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .post(format!(
                "http://{addr}/cursor/route/agent.v1.AgentService/Run"
            ))
            .header("authorization", format!("Bearer {cursor_jwt}"))
            .header("content-type", "application/connect+proto")
            .header("connect-protocol-version", "1")
            .body(framed)
            .send()
            .await
            .unwrap();

        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let resp_bytes = resp.bytes().await.unwrap();
        let body_lossy = String::from_utf8_lossy(&resp_bytes);
        assert!(
            body_lossy.contains("Routed=claude/claude-sonnet-4-6"),
            "Sub-Key client_routes['cursor'] must override global route even when allowed_channels excludes 'cursor'"
        );

        let used = store
            .keyring()
            .read()
            .unwrap()
            .sub_key_by_id(&created.sub_key.id)
            .unwrap()
            .used_micros
            .load(Ordering::Relaxed);
        assert_eq!(
            used, 25_000,
            "Sub-Key per-request Cursor Agent turn must charge used_micros"
        );

        let stmt = store
            .statement(&created.sub_key.id, Some(7.20), Some(&ledger))
            .unwrap();
        assert_eq!(stmt.calls, 1);
        assert_eq!(stmt.ok_calls, 1);
        assert_eq!(stmt.billed_micros, 25_000);

        let entries = log.recent(10);
        assert_eq!(
            entries.len(),
            1,
            "Cursor Agent turn must record RequestLog entry"
        );
        assert_eq!(entries[0].channel.as_deref(), Some("claude"));
    }
}
