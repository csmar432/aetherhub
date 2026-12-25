//! 供应商通道（`provider/`）：用户自己的 API Key，各带一个兼容端点和一张模型清单。
//!
//! 它和 Cursor、ChatGPT 那几条通道是同一种东西——通道 = 前缀 + 一队「号」+ 后端 + 门禁——
//! 只是这里的「号」是一家家供应商：
//!
//! - **门禁**：声明了这个模型的供应商才接；目录是几家清单的并集。
//! - **一队号**：同一个模型可以有好几家声明（官方直连 + 一家中转）。一直用上次成功的那家，
//!   它出错了才换下一家；钥匙坏了、余额没了整家停一会儿，限流只冷却「这家 × 这个模型」。
//!   和订阅号不同，换一家就是换一个上游，所以上游自己抖（5xx、连不上）也值得换。
//! - **后端**：方言一致原样转发，不一致翻译（见 [`wire`]）。
//!
//! 裸名：写进客户端的模型名常常不带前缀（上一版就是这么写的）。供应商清单里的名字是用户
//! 亲手声明的，所以裸名恰好对上某一家时走这里，其余照旧走默认通道。

pub mod amazon_quick;
pub mod bailian_coding;
pub mod catpaw;
pub mod codearts;
pub mod common;
pub mod copilot;
pub mod doubao;
pub mod iflow;
pub mod kimicode;
pub mod loomy;
pub mod opencode_zen;
pub mod quwork;
pub mod qwen_code;
pub mod raccoon;
pub mod radar;
pub mod trae;
pub mod wire;
pub mod workbuddy;

use crate::channel::{
    Capability, Channel, ChannelGate, AMAZON_QUICK, BAILIAN_CODING, CATPAW, CODEARTS, COPILOT,
    DOUBAO, IFLOW, KIMICODE, LOOMY, OPENCODE_ZEN, PROVIDER, QUWORK, QWEN_CODE, RACCOON, TRAE,
    WORKBUDDY,
};
use crate::error::{UpstreamError, UpstreamKind};
use crate::identity::DeviceIdentity;
use crate::lane::{
    AvailableView, BoxFuture, CandidateState, CandidateView, ChannelMembers, Credential, Lane,
    LaneSnapshot, Outcome,
};
use crate::normalized::{ChatRequest, Completion, Delta, Message, Role, Sampling, ToolChoice};
use crate::upstream::{DeltaSink, Upstream};
use aetherhub_core::{AppError, Result as CoreResult, Secret};
use aetherhub_store::key_providers::{
    self, bare_model, ApiFormat, AuthField, Endpoint, KeyProvider, KeyProviderInput,
};
use aetherhub_store::{Db, SecretStore};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

/// 统一号池保活守护进程返回结果（供所有 15 条内置号池渠道共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolKeepaliveOutcome {
    NotDue,
    Refreshed,
    HeartbeatOk,
    ResyncedLocal,
    Skipped(String),
}

static SECRET_WRITE_LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

pub(crate) fn secret_write_lock_for(provider_id: &str) -> Arc<Mutex<()>> {
    let locks = SECRET_WRITE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = locks.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() > 512 {
        map.retain(|_, l| Arc::strong_count(l) > 1);
    }
    map.entry(provider_id.trim().to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// 原子写回供应商密文至 SQLite（按 `provider_id` 串行互斥，防止并发刷票或 Cookie 合并互相覆盖）。
pub fn persist_provider_secret(
    secrets: &dyn SecretStore,
    provider_id: &str,
    new_secret: &str,
) -> CoreResult<()> {
    let pid = provider_id.trim();
    let trimmed = new_secret.trim();
    if pid.is_empty() {
        return Err(AppError::invalid("provider_id 不能为空"));
    }
    if trimmed.is_empty() {
        return Err(AppError::invalid("写入密文不能为空"));
    }
    let lock = secret_write_lock_for(pid);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    secrets.set(
        &aetherhub_store::keys::key_provider_secret(pid),
        &Secret::new(trimmed.to_string()),
    )
}

/// 将上游响应中的 `Set-Cookie` 增量合并到现有 `Cookie` 请求头串。
///
/// - 提取每条 `Set-Cookie` 首个 `;` 之前的 `name=value`；
/// - 忽略空值、`deleted`、`""` 以及 `Max-Age=0` / 负值删除指令，避免误清有效登录态；
/// - 仅在至少一个 Cookie 键的值实际新增或发生变化时返回 `Some(merged)`，否则返回 `None`。
pub fn merge_cookie_header(existing: &str, set_cookies: &[String]) -> Option<String> {
    if set_cookies.is_empty() {
        return None;
    }
    let raw_trimmed = existing.trim();
    let json_wrapped_obj = if raw_trimmed.starts_with('{') {
        serde_json::from_str::<serde_json::Value>(raw_trimmed)
            .ok()
            .filter(|v| v.is_object())
    } else {
        None
    };
    let normalized_base = if raw_trimmed.starts_with('{') || raw_trimmed.starts_with('[') {
        doubao::normalize_cookie_header(raw_trimmed)
    } else {
        raw_trimmed
            .strip_prefix("Cookie:")
            .or_else(|| raw_trimmed.strip_prefix("cookie:"))
            .unwrap_or(raw_trimmed)
            .trim()
            .to_string()
    };

    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut index_by_name: HashMap<String, usize> = HashMap::new();

    for part in normalized_base.split(';') {
        let p = part.trim();
        let Some((k, v)) = p.split_once('=') else {
            continue;
        };
        let name = k.trim();
        let val = v.trim();
        if name.is_empty() {
            continue;
        }
        let lower_name = name.to_ascii_lowercase();
        if let Some(&idx) = index_by_name.get(&lower_name) {
            pairs[idx].1 = val.to_string();
        } else {
            let idx = pairs.len();
            pairs.push((name.to_string(), val.to_string()));
            index_by_name.insert(lower_name, idx);
        }
    }

    let mut changed = false;
    for raw_sc in set_cookies {
        if common::is_cookie_deletion(raw_sc) {
            continue;
        }
        let Some(first) = raw_sc.split(';').next().map(str::trim) else {
            continue;
        };
        let Some((k, v)) = first.split_once('=') else {
            continue;
        };
        let name = k.trim();
        let val = v.trim();
        if name.is_empty()
            || name.contains('\r')
            || name.contains('\n')
            || val.contains('\r')
            || val.contains('\n')
        {
            continue;
        }

        let lower_name = name.to_ascii_lowercase();
        if let Some(&idx) = index_by_name.get(&lower_name) {
            if pairs[idx].1 != val {
                pairs[idx].1 = val.to_string();
                changed = true;
            }
        } else {
            let idx = pairs.len();
            pairs.push((name.to_string(), val.to_string()));
            index_by_name.insert(lower_name, idx);
            changed = true;
        }
    }

    if !changed {
        return None;
    }

    let merged_header = pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");

    if let Some(mut obj_val) = json_wrapped_obj {
        if let Some(map) = obj_val.as_object_mut() {
            let mut updated_field = false;
            for key in ["cookie", "cookies", "cookieHeader", "cookie_header"] {
                if map.get(key).is_some_and(|v| v.is_string()) {
                    map.insert(
                        key.to_string(),
                        serde_json::Value::String(merged_header.clone()),
                    );
                    updated_field = true;
                    break;
                }
            }
            if updated_field {
                if let Ok(serialized) = serde_json::to_string(&obj_val) {
                    return Some(serialized);
                }
            }
        }
    }

    Some(merged_header)
}

/// 从上游 HTTP 响应头吸收所有 `Set-Cookie` 与 `x-ms-token`，在按 `provider_id` 加锁下与 SQLite 最新密文合并，
/// 若发生变化则原子写回 SQLite 并返回 `true`。
pub fn absorb_and_persist_set_cookies(
    secrets: &dyn SecretStore,
    provider_id: &str,
    existing_cookie: &str,
    headers: &reqwest::header::HeaderMap,
) -> bool {
    let pid = provider_id.trim();
    if pid.is_empty() {
        return false;
    }
    let mut set_cookies: Vec<String> = headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|hv| hv.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if let Some(ms_token) = headers
        .get("x-ms-token")
        .and_then(|hv| hv.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.contains('\r') && !s.contains('\n'))
    {
        set_cookies.push(format!("msToken={ms_token}"));
    }
    if set_cookies.is_empty() {
        return false;
    }

    let lock = secret_write_lock_for(pid);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let key_ref = aetherhub_store::keys::key_provider_secret(pid);
    let base_cookie = secrets
        .get(&key_ref)
        .ok()
        .flatten()
        .map(|s| s.expose().to_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| existing_cookie.to_string());

    let Some(merged) = merge_cookie_header(&base_cookie, &set_cookies) else {
        return false;
    };
    match secrets.set(&key_ref, &Secret::new(merged)) {
        Ok(()) => {
            tracing::debug!(provider_id = pid, "已吸收上游 Set-Cookie 并原子写回 SQLite");
            true
        }
        Err(err) => {
            tracing::warn!(provider_id = pid, %err, "写回 Set-Cookie 至 SQLite 失败");
            false
        }
    }
}

pub const PREFIXES: &[&str] = &["provider/"];

/// 钥匙被拒（401 / 403）：整家先停这么久，别每个请求都去撞一次。
const AUTH_HOLD: Duration = Duration::from_secs(10 * 60);
/// 余额 / 额度没了。
const QUOTA_HOLD: Duration = Duration::from_secs(30 * 60);
/// 这家限流了这个模型（上游未给精确 `reset_at_ms` 时的兜底冷却）。
const RATE_HOLD: Duration = Duration::from_secs(60);
/// 限流重置下限（防止过短或已过期时间戳导致热循环重试）。
const RATE_MIN_HOLD: Duration = Duration::from_secs(5);
/// 单次冷却时长上限（24 小时）。
const MAX_RESET_HOLD: Duration = Duration::from_secs(24 * 3600);
/// 当上游 `reset_at_ms` 超过 30 分钟时，视为账号级风控冷却（如商汤小浣熊 200109 3.5h 冷却），冷却整号而非单模型。
const ACCOUNT_LEVEL_RATE_HOLD_THRESHOLD: Duration = Duration::from_secs(30 * 60);
/// 这家其实跑不了这个模型（清单写错了、上游下架了）。
const MODEL_HOLD: Duration = Duration::from_secs(30 * 60);
/// 上游自己在抖。短一点：多半是一阵子的事。
const UPSTREAM_HOLD: Duration = Duration::from_secs(30);

/// lane 拿到的是路由后的全名（`provider/deepseek-v4-pro`、`team-a/deepseek-v4-pro`）或裸名；
/// 比清单要的是上游 id。`prefixes` 是这条通道自己的前缀。
fn base_model<'m>(model: &'m str, prefixes: &[&str]) -> &'m str {
    let m = model.trim();
    let stripped = prefixes.iter().chain(PREFIXES.iter()).find_map(|p| {
        (m.len() >= p.len() && m.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
            .then(|| &m[p.len()..])
    });
    bare_model(stripped.unwrap_or(m))
}

/// 这条通道此刻能派的供应商：开着的，且（用户建的通道）在成员里。顺序是供应商列表的顺序。
fn enabled(
    db: &Db,
    members: Option<&ChannelMembers>,
    format_filter: Option<ApiFormat>,
) -> Vec<KeyProvider> {
    match key_providers::list(db) {
        Ok(list) => list
            .into_iter()
            .filter(|p| {
                p.enabled
                    && members.is_none_or(|m| m.contains_id(&p.id))
                    && format_filter.is_none_or(|f| p.api_format == f)
            })
            .collect(),
        Err(err) => {
            tracing::warn!(%err, "读供应商列表失败");
            Vec::new()
        }
    }
}

pub(crate) fn compiled_seed_models_for(
    format: ApiFormat,
    base_url: &str,
) -> &'static [&'static str] {
    match format {
        ApiFormat::Doubao => doubao::SEED_MODELS,
        ApiFormat::Workbuddy => workbuddy::seed_models_for_base_url(base_url),
        ApiFormat::Trae => {
            if trae::is_cn_base_url(base_url) {
                trae::CN_SEED_MODELS
            } else {
                trae::INTL_SEED_MODELS
            }
        }
        ApiFormat::Loomy => loomy::SEED_MODELS,
        ApiFormat::Quwork => quwork::SEED_MODELS,
        ApiFormat::Raccoon => raccoon::SEED_MODELS,
        ApiFormat::Codearts => codearts::SEED_MODELS,
        ApiFormat::Kimicode => kimicode::SEED_MODELS,
        ApiFormat::QwenCode => qwen_code::DEFAULT_MODELS,
        ApiFormat::Iflow => iflow::DEFAULT_MODELS,
        ApiFormat::BailianCoding => bailian_coding::DEFAULT_MODELS,
        ApiFormat::OpencodeZen => opencode_zen::DEFAULT_MODELS,
        ApiFormat::Catpaw => catpaw::SEED_MODELS,
        ApiFormat::AmazonQuick => amazon_quick::SEED_MODELS,
        ApiFormat::Copilot => copilot::COPILOT_DEFAULT_MODELS,
        ApiFormat::Anthropic | ApiFormat::OpenaiChat | ApiFormat::OpenaiResponses => &[],
    }
}

pub(crate) fn is_legacy_doubao_model(model: &str) -> bool {
    let low = model.trim().to_ascii_lowercase();
    low.starts_with("doubao-seed-2.0")
        || low.starts_with("doubao-seed-1.6")
        || low.starts_with("doubao-1.5-")
        || low.starts_with("doubao-1-5-")
        || low.starts_with("doubao-pro-")
        || low.starts_with("doubao-lite-")
        || matches!(
            low.as_str(),
            "deepseek-v3.2" | "deepseek-v3" | "deepseek-r1"
        )
}

pub(crate) fn is_legacy_doubao_list(models: &[String]) -> bool {
    if models.is_empty() {
        return true;
    }
    let has_legacy = models.iter().any(|m| is_legacy_doubao_model(m));
    let has_modern_work = models.iter().any(|m| {
        let low = m.trim().to_ascii_lowercase();
        low == "doubao-2.1-pro"
            || low == "kimi-k3.1-pro"
            || low == "deepseek-v4.1-flash"
            || low.starts_with("person-")
    });
    has_legacy && !has_modern_work
}

fn amazon_quick_canonical_id(agent_mode: &str, effort: &str) -> &'static str {
    match (agent_mode, effort) {
        ("fast", _) => "quick-fast",
        ("balanced", "off") => "quick-balanced",
        ("balanced", _) => "quick-balanced-think",
        ("smart", "off") => "quick-smart",
        ("smart", _) => "quick-smart-think",
        ("advanced", _) => "quick-advanced",
        _ => "quick-balanced",
    }
}

/// 合并在线同步结果与现有模型列表（保序、大小写不敏感去重、上限 `MAX_MODELS`）：
/// - 对豆包：用实时豆包工作台列表替换历史火山方舟旧模型名（`doubao-seed-2.0-*` / `doubao-1.5-*` / `deepseek-v3.2`），
///   同时保留用户手工追加的非旧版自定义项；
/// - 对其他号池与自定义供应商：以实时拉取列表为准保序去重。
pub(crate) fn merge_synced_models(
    format: ApiFormat,
    existing: &[String],
    live: Vec<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |m: String| {
        let id = bare_model(&m).trim().to_string();
        if id.is_empty()
            || id.contains(char::is_whitespace)
            || out.len() >= key_providers::MAX_MODELS
        {
            return;
        }
        if !out.iter().any(|e: &String| e.eq_ignore_ascii_case(&id)) {
            out.push(id);
        }
    };
    for m in live {
        push_unique(m);
    }
    if format == ApiFormat::Doubao {
        for old in existing {
            if !is_legacy_doubao_model(old) {
                push_unique(old.clone());
            }
        }
    }
    out
}

pub struct ProviderGate {
    db: Arc<Db>,
    members: Option<Arc<ChannelMembers>>,
    format_filter: Option<ApiFormat>,
}

impl ChannelGate for ProviderGate {
    fn ready(&self) -> bool {
        !enabled(&self.db, self.members.as_deref(), self.format_filter).is_empty()
    }

    fn owns(&self, cap: Capability, base_model: &str) -> bool {
        if cap != Capability::Chat {
            return false;
        }
        let wb_rewritten = workbuddy::rewrite_legacy_model(base_model);
        let copilot_rewritten = copilot::normalize_copilot_model(base_model);
        let kimi_rewritten = kimicode::normalize_upstream_model(base_model);
        let doubao_spec = doubao::resolve_model_spec(base_model);
        let aq_route = amazon_quick::match_known_model_route(base_model);
        let aq_canonical = aq_route.map(|(mode, effort)| amazon_quick_canonical_id(mode, effort));
        enabled(&self.db, self.members.as_deref(), self.format_filter)
            .iter()
            .any(|p| {
                let direct = p.serves(base_model)
                    || (p.api_format == ApiFormat::Workbuddy && p.serves(wb_rewritten))
                    || (p.api_format == ApiFormat::Copilot && p.serves(&copilot_rewritten))
                    || (p.api_format == ApiFormat::Kimicode
                        && (p.serves(&kimi_rewritten)
                            || p.models.iter().any(|m| {
                                kimicode::normalize_upstream_model(m)
                                    .eq_ignore_ascii_case(&kimi_rewritten)
                            })))
                    || (p.api_format == ApiFormat::Doubao
                        && (p.serves(&doubao_spec.model_item_key)
                            || p.serves(&doubao_spec.friendly_id)))
                    || (p.api_format == ApiFormat::AmazonQuick
                        && aq_route.is_some_and(|(mode, _)| {
                            aq_canonical.is_some_and(|c| p.serves(c)) || p.serves(mode)
                        }));
                if direct {
                    return true;
                }
                if self.format_filter.is_some() {
                    let seeds = compiled_seed_models_for(p.api_format, &p.base_url);
                    seeds.iter().any(|s| {
                        s.eq_ignore_ascii_case(base_model)
                            || (p.api_format == ApiFormat::Workbuddy
                                && s.eq_ignore_ascii_case(wb_rewritten))
                            || (p.api_format == ApiFormat::Doubao
                                && (s.eq_ignore_ascii_case(&doubao_spec.friendly_id)
                                    || s.eq_ignore_ascii_case(&doubao_spec.model_item_key)))
                            || (p.api_format == ApiFormat::Kimicode
                                && (s.eq_ignore_ascii_case(&kimi_rewritten)
                                    || kimicode::normalize_upstream_model(s)
                                        .eq_ignore_ascii_case(&kimi_rewritten)))
                            || (p.api_format == ApiFormat::AmazonQuick
                                && aq_canonical.is_some_and(|c| s.eq_ignore_ascii_case(c)))
                    })
                } else {
                    false
                }
            })
    }

    fn models(&self, cap: Capability) -> Vec<String> {
        if cap != Capability::Chat {
            return Vec::new();
        }
        let mut out: Vec<String> = Vec::new();
        let mut push_unique = |m: &str| {
            if !m.is_empty() && !out.iter().any(|e| e.eq_ignore_ascii_case(m)) {
                out.push(m.to_string());
            }
        };
        for p in enabled(&self.db, self.members.as_deref(), self.format_filter) {
            let skip_legacy_doubao =
                self.format_filter.is_some() && p.api_format == ApiFormat::Doubao;
            if skip_legacy_doubao && is_legacy_doubao_list(&p.models) {
                for seed in doubao::SEED_MODELS {
                    push_unique(seed);
                }
            }
            for m in &p.models {
                if skip_legacy_doubao && is_legacy_doubao_model(m) {
                    continue;
                }
                push_unique(m);
            }
            if self.format_filter.is_some() {
                for seed in compiled_seed_models_for(p.api_format, &p.base_url) {
                    push_unique(seed);
                }
            }
        }
        out
    }

    fn media_ready(&self) -> bool {
        false
    }

    fn claims_bare(&self, model: &str) -> bool {
        self.owns(Capability::Chat, model)
    }
}

struct Hold {
    until: Instant,
    reason: String,
}

#[derive(Default)]
struct LaneState {
    /// 每个模型粘住的那家（小写模型名 → 供应商名）。一直用它，上游的缓存才接得住。
    sticky: HashMap<String, String>,
    /// （小写供应商名, 小写模型名）→ 冷却。
    cooled: HashMap<(String, String), Hold>,
    /// 小写供应商名 → 整家停用到什么时候。
    down: HashMap<String, Hold>,
    /// 最近一次成功的那家，状态快照里标「正在用」。
    last: Option<String>,
}

impl LaneState {
    fn prune(&mut self, now: Instant) {
        self.cooled.retain(|_, h| h.until > now);
        self.down.retain(|_, h| h.until > now);
    }
}

pub struct ProviderLane {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
    state: Mutex<LaneState>,
    /// 用户建的通道：只派挑进来的那几家。`None` = 全部开着的供应商（测试、探针）。
    members: Option<Arc<ChannelMembers>>,
    /// 若设置，则只接管对应协议的独立号池（如 `ApiFormat::Workbuddy` / `ApiFormat::Doubao`）。
    format_filter: Option<ApiFormat>,
    /// 这条通道自己的前缀：请求带着 `team-a/…` 进来，比清单之前要先剥掉。换通道表时会更新。
    prefixes: RwLock<&'static [&'static str]>,
}

impl ProviderLane {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            db,
            secrets,
            state: Mutex::new(LaneState::default()),
            members: None,
            format_filter: None,
            prefixes: RwLock::new(PREFIXES),
        }
    }

    /// 独立协议号池（WorkBuddy / 豆包）：只按指定 `ApiFormat` 轮换接力。
    pub fn with_format(
        db: Arc<Db>,
        secrets: Arc<dyn SecretStore>,
        format: ApiFormat,
        prefixes: &'static [&'static str],
    ) -> Self {
        Self {
            format_filter: Some(format),
            prefixes: RwLock::new(prefixes),
            ..Self::new(db, secrets)
        }
    }

    /// 用户建的一条供应商通道。
    pub fn bound(db: Arc<Db>, secrets: Arc<dyn SecretStore>, members: Arc<ChannelMembers>) -> Self {
        Self {
            members: Some(members),
            ..Self::new(db, secrets)
        }
    }

    pub fn members(&self) -> Option<Arc<ChannelMembers>> {
        self.members.clone()
    }

    pub fn set_prefixes(&self, prefixes: &'static [&'static str]) {
        *self.prefixes.write().expect("provider prefixes") = prefixes;
    }

    fn strip<'m>(&self, model: &'m str) -> &'m str {
        let prefixes = *self.prefixes.read().expect("provider prefixes");
        base_model(model, prefixes)
    }

    /// 此刻能派的供应商。
    fn serving_pool(&self) -> Vec<KeyProvider> {
        enabled(&self.db, self.members.as_deref(), self.format_filter)
    }

    /// 队里有没有一家能接。
    pub fn has_candidates(&self) -> bool {
        !self.serving_pool().is_empty()
    }

    fn credential(&self, p: &KeyProvider) -> Result<Credential, UpstreamError> {
        let secret = key_providers::load_key(self.secrets.as_ref(), &p.id).map_err(|_| {
            UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("供应商「{}」的钥匙读不出来，重新填一次。", p.name),
            )
        })?;
        // WorkBuddy 账号采用只读 JWT exp 校验：无 refresh_token 且已过期直接判不可用并跳过，绝不盲目刷新导致上游吊销；
        // 若携带 refresh_token，则放行至出站层执行按需单飞刷新。
        if p.api_format == ApiFormat::Workbuddy
            && workbuddy::is_token_expired(secret.expose(), 0)
            && !workbuddy::WorkBuddyCredentials::parse(secret.expose()).has_refresh_token()
        {
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("WorkBuddy 账号「{}」JWT 访问令牌已过期且无 refresh_token（只读跳过，未触发刷新）", p.name),
            ));
        }
        Ok(Credential {
            label: p.name.clone(),
            access_token: secret.expose().to_string(),
            identity: DeviceIdentity::derived(&p.id),
        })
    }

    /// 清掉冷却与停用记录（钥匙刚换过、刚充了值）。
    pub fn reset(&self) {
        let mut st = self.state.lock().expect("provider lane");
        st.cooled.clear();
        st.down.clear();
    }

    /// 用户点了「用这家」：它声明的每个模型都先找它，冷却记录一并清掉。
    pub fn prefer(&self, name: &str) {
        let Some(p) = key_providers::find_by_name(&self.db, name).ok().flatten() else {
            return;
        };
        let key = p.name.to_ascii_lowercase();
        let mut st = self.state.lock().expect("provider lane");
        for m in &p.models {
            st.sticky.insert(m.to_ascii_lowercase(), p.name.clone());
        }
        st.down.remove(&key);
        st.cooled.retain(|(prov, _), _| *prov != key);
        st.last = Some(p.name.clone());
    }

    /// 一家被删 / 停用：关于它的记录一起忘。
    pub fn forget(&self, name: &str) {
        let key = name.to_ascii_lowercase();
        let mut st = self.state.lock().expect("provider lane");
        st.down.remove(&key);
        st.cooled.retain(|(p, _), _| *p != key);
        st.sticky.retain(|_, v| !v.eq_ignore_ascii_case(name));
        if st
            .last
            .as_deref()
            .is_some_and(|l| l.eq_ignore_ascii_case(name))
        {
            st.last = None;
        }
    }

    pub fn snapshot(&self) -> LaneSnapshot {
        let all: Vec<KeyProvider> = key_providers::list(&self.db)
            .unwrap_or_default()
            .into_iter()
            .filter(|p| self.format_filter.is_none_or(|fmt| p.api_format == fmt))
            .collect();
        let now = Instant::now();
        let mut st = self.state.lock().expect("provider lane");
        st.prune(now);
        let mut candidates = Vec::new();
        let mut available = Vec::new();
        let mut missing = Vec::new();
        if let Some(members) = &self.members {
            // 成员里有、但已经删掉的那几家：照样列出来，用户加过的不该悄悄少一行。
            for m in members.list() {
                if !all.iter().any(|p| p.id == m.id) {
                    missing.push(m.label.to_lowercase());
                }
            }
        }
        for p in all {
            let member = self.members.as_ref().is_none_or(|m| m.contains_id(&p.id));
            if !member {
                available.push(AvailableView {
                    label: p.name.clone(),
                    source: "provider",
                    pinned: false,
                    percent_used: None,
                });
                continue;
            }
            if !p.enabled {
                if self.members.is_some() {
                    missing.push(p.name.to_lowercase());
                } else {
                    available.push(AvailableView {
                        label: p.name.clone(),
                        source: "provider",
                        pinned: false,
                        percent_used: None,
                    });
                }
                continue;
            }
            let key = p.name.to_ascii_lowercase();
            let state = if let Some(h) = st.down.get(&key) {
                CandidateState::Exhausted {
                    reason: h.reason.clone(),
                    retry_in_secs: h.until.saturating_duration_since(now).as_secs(),
                }
            } else {
                let cooled: Vec<(&String, &Hold)> = st
                    .cooled
                    .iter()
                    .filter(|((prov, _), _)| *prov == key)
                    .map(|((_, m), h)| (m, h))
                    .collect();
                if !cooled.is_empty() {
                    let secs_left = cooled
                        .iter()
                        .map(|(_, h)| h.until.saturating_duration_since(now).as_secs())
                        .max()
                        .unwrap_or(0);
                    let mut models: Vec<String> =
                        cooled.iter().map(|(m, _)| (*m).clone()).collect();
                    models.sort();
                    CandidateState::Cooled { models, secs_left }
                } else if st
                    .last
                    .as_deref()
                    .is_some_and(|l| l.eq_ignore_ascii_case(&p.name))
                {
                    CandidateState::Current
                } else {
                    CandidateState::Ready
                }
            };
            let health_score = match &state {
                CandidateState::Exhausted { .. } | CandidateState::QuotaLine => 0,
                CandidateState::Cooled { .. } => 40,
                _ => 100,
            };
            candidates.push(CandidateView {
                label: p.name.clone(),
                source: "provider",
                pinned: false,
                stored_id: Some(p.id.clone()),
                percent_used: None,
                health_score,
                inflight: 0,
                ok_count: 0,
                err_count: 0,
                state,
            });
        }
        LaneSnapshot {
            current: st.last.clone(),
            candidates,
            missing,
            available,
        }
    }
}

impl Lane for ProviderLane {
    fn acquire<'a>(&'a self, model: &'a str) -> BoxFuture<'a, Result<Credential, UpstreamError>> {
        self.acquire_preferred(model, None, &[])
    }

    fn acquire_preferred<'a>(
        &'a self,
        model: &'a str,
        preferred_label: Option<&'a str>,
        exclude_labels: &'a [String],
    ) -> BoxFuture<'a, Result<Credential, UpstreamError>> {
        Box::pin(async move {
            let want = self.strip(model).to_string();
            let wb_rewritten = workbuddy::rewrite_legacy_model(&want);
            let copilot_rewritten = copilot::normalize_copilot_model(&want);
            let kimi_rewritten = kimicode::normalize_upstream_model(&want);
            let doubao_key = doubao::resolve_model_key(&want);
            let doubao_friendly = doubao::resolve_model_spec(&want).friendly_id;
            let aq_route = amazon_quick::match_known_model_route(&want);
            let aq_canonical =
                aq_route.map(|(mode, effort)| amazon_quick_canonical_id(mode, effort));
            let providers = self.serving_pool();
            if providers.is_empty() {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    503,
                    if self.members.as_ref().is_some_and(|m| m.is_empty()) {
                        "这条供应商通道里还没有供应商：在「通道」页编辑它，把要用的供应商加进来。"
                    } else if self.members.is_some() {
                        "这条供应商通道里的供应商都停用或删掉了：到「账号 → 供应商」打开它们，或在「通道」页换几家进来。"
                    } else {
                        "供应商通道里还没有启用的供应商。去「账号 → 供应商」添加一家。"
                    },
                ));
            }
            let mut serving: Vec<&KeyProvider> = providers
                .iter()
                .filter(|p| {
                    p.serves(&want)
                        || (p.api_format == ApiFormat::Workbuddy && p.serves(wb_rewritten))
                        || (p.api_format == ApiFormat::Copilot && p.serves(&copilot_rewritten))
                        || (p.api_format == ApiFormat::Kimicode
                            && (p.serves(&kimi_rewritten)
                                || p.models.iter().any(|m| {
                                    kimicode::normalize_upstream_model(m)
                                        .eq_ignore_ascii_case(&kimi_rewritten)
                                })))
                        || (p.api_format == ApiFormat::Doubao
                            && (p.serves(&doubao_key) || p.serves(&doubao_friendly)))
                        || (p.api_format == ApiFormat::AmazonQuick
                            && aq_route.is_some_and(|(mode, _)| {
                                aq_canonical.is_some_and(|c| p.serves(c)) || p.serves(mode)
                            }))
                })
                .collect();
            if serving.is_empty() {
                if self.format_filter.is_some() {
                    // 内置同构号池（如 doubao/、workbuddy/、trae/ 等）：优先选声明匹配的账号，
                    // 若本地清单尚未同步则回退到全部启用账号，交由上游裁决并在不支持时按单模型冷却。
                    serving = providers.iter().collect();
                } else {
                    return Err(UpstreamError::new(
                        UpstreamKind::ModelUnsupported,
                        404,
                        format!(
                            "没有哪家供应商的模型清单里有 {want}。在「账号 → 供应商」里把它加进某一家。"
                        ),
                    ));
                }
            }
            let m = want.to_ascii_lowercase();
            let order: Vec<KeyProvider> = {
                let now = Instant::now();
                let mut st = self.state.lock().expect("provider lane");
                st.prune(now);
                let sticky = preferred_label
                    .map(str::to_string)
                    .or_else(|| st.sticky.get(&m).cloned());
                let mut list: Vec<KeyProvider> = Vec::with_capacity(serving.len());
                if let Some(s) = &sticky {
                    list.extend(
                        serving
                            .iter()
                            .copied()
                            .filter(|p| p.name.eq_ignore_ascii_case(s))
                            .cloned(),
                    );
                }
                list.extend(
                    serving
                        .iter()
                        .copied()
                        .filter(|p| {
                            sticky
                                .as_deref()
                                .is_none_or(|s| !p.name.eq_ignore_ascii_case(s))
                        })
                        .cloned(),
                );
                list
            };

            let mut cred_err: Option<UpstreamError> = None;
            for p in &order {
                if exclude_labels
                    .iter()
                    .any(|ex| ex.eq_ignore_ascii_case(&p.name))
                {
                    continue;
                }
                let key = p.name.to_ascii_lowercase();
                let available = {
                    let st = self.state.lock().expect("provider lane");
                    !st.down.contains_key(&key)
                        && !st.cooled.contains_key(&(key.clone(), m.clone()))
                };
                if !available {
                    continue;
                }
                match self.credential(p) {
                    Ok(cred) => return Ok(cred),
                    Err(e) => {
                        tracing::warn!(
                            provider = %p.name,
                            kind = e.kind.as_str(),
                            "取凭证失败（如 JWT 过期），标记冷却并跳过至下一个有效账号"
                        );
                        let mut st = self.state.lock().expect("provider lane");
                        st.down.insert(
                            key,
                            Hold {
                                until: Instant::now() + AUTH_HOLD,
                                reason: e.message.chars().take(160).collect(),
                            },
                        );
                        cred_err = Some(e);
                    }
                }
            }
            if let Some(e) = cred_err {
                return Err(e);
            }
            let now = Instant::now();
            let st = self.state.lock().expect("provider lane");
            let why = order
                .iter()
                .filter_map(|p| {
                    let key = p.name.to_ascii_lowercase();
                    st.down
                        .get(&key)
                        .or_else(|| st.cooled.get(&(key, m.clone())))
                        .map(|h| {
                            format!(
                                "{}：{}（{} 秒后再试）",
                                p.name,
                                h.reason,
                                h.until.saturating_duration_since(now).as_secs()
                            )
                        })
                })
                .collect::<Vec<_>>()
                .join("；");
            Err(UpstreamError::new(
                UpstreamKind::RateLimit,
                429,
                format!("能跑 {want} 的供应商都在歇着——{why}"),
            ))
        })
    }

    fn acquire_label<'a>(
        &'a self,
        label: &'a str,
    ) -> BoxFuture<'a, Result<Credential, UpstreamError>> {
        Box::pin(async move {
            let found = key_providers::find_by_name(&self.db, label)
                .ok()
                .flatten()
                .ok_or_else(|| {
                    UpstreamError::new(
                        UpstreamKind::Upstream,
                        404,
                        format!("没有叫「{label}」的供应商"),
                    )
                })?;
            self.credential(&found)
        })
    }

    fn report(&self, credential: &Credential, model: &str, outcome: Outcome<'_>) {
        let key = credential.label.to_ascii_lowercase();
        let m = self.strip(model).to_ascii_lowercase();
        let now = Instant::now();
        let mut st = self.state.lock().expect("provider lane");
        match outcome {
            Outcome::Ok(_) => {
                st.sticky.insert(m.clone(), credential.label.clone());
                st.cooled.remove(&(key.clone(), m));
                st.down.remove(&key);
                st.last = Some(credential.label.clone());
            }
            Outcome::Err(e) => {
                let hold = |d: Duration| Hold {
                    until: now + d,
                    reason: e.message.chars().take(160).collect(),
                };
                let quota_until = e
                    .reset_at_ms
                    .map(|ms| {
                        let left = ms - crate::media::now_ms();
                        Duration::from_millis(left.max(0) as u64)
                            .min(Duration::from_secs(24 * 3600))
                    })
                    .unwrap_or(QUOTA_HOLD);
                match e.kind {
                    UpstreamKind::Auth | UpstreamKind::Forbidden => {
                        st.down.insert(key.clone(), hold(AUTH_HOLD));
                    }
                    UpstreamKind::Quota => {
                        st.down.insert(key.clone(), hold(quota_until));
                    }
                    UpstreamKind::RateLimit | UpstreamKind::Provider => {
                        let rate_hold = e
                            .reset_at_ms
                            .map(|ms| {
                                let left_ms =
                                    ms.saturating_sub(crate::media::now_ms()).max(0) as u64;
                                Duration::from_millis(left_ms).clamp(RATE_MIN_HOLD, MAX_RESET_HOLD)
                            })
                            .unwrap_or(RATE_HOLD);
                        if m.is_empty()
                            || (e.reset_at_ms.is_some()
                                && rate_hold >= ACCOUNT_LEVEL_RATE_HOLD_THRESHOLD)
                        {
                            st.down.insert(key.clone(), hold(rate_hold));
                        } else {
                            st.cooled.insert((key.clone(), m.clone()), hold(rate_hold));
                        }
                    }
                    UpstreamKind::ModelUnsupported => {
                        let model_hold = e
                            .reset_at_ms
                            .map(|ms| {
                                let left = ms - crate::media::now_ms();
                                Duration::from_millis(left.max(0) as u64)
                                    .min(Duration::from_secs(24 * 3600))
                            })
                            .unwrap_or(MODEL_HOLD);
                        st.cooled.insert((key.clone(), m.clone()), hold(model_hold));
                    }
                    UpstreamKind::Upstream | UpstreamKind::Timeout => {
                        st.cooled
                            .insert((key.clone(), m.clone()), hold(UPSTREAM_HOLD));
                    }
                    UpstreamKind::BadRequest | UpstreamKind::Canceled => return,
                }
                if st
                    .sticky
                    .get(&m)
                    .is_some_and(|s| s.eq_ignore_ascii_case(&key))
                {
                    st.sticky.remove(&m);
                }
            }
        }
    }

    fn switch_helps_on_upstream_error(&self) -> bool {
        true
    }
}

pub struct ProviderUpstream {
    db: Arc<Db>,
    secrets: Arc<dyn SecretStore>,
}

fn build_provider_target(
    p: KeyProvider,
    credential: &Credential,
    request: &ChatRequest,
    secrets: Option<Arc<dyn SecretStore>>,
) -> wire::Target {
    let mut extra_headers = Vec::new();
    if p.api_format == key_providers::ApiFormat::Anthropic
        && aetherhub_claude::protocol::wants_one_million(&request.model)
    {
        extra_headers.push(("anthropic-beta".into(), "context-1m-2025-08-07".into()));
    }
    let raw_model = base_model(&request.model, &[]);
    let upstream_model = match p.api_format {
        key_providers::ApiFormat::Workbuddy => {
            workbuddy::rewrite_legacy_model(raw_model).to_string()
        }
        key_providers::ApiFormat::Copilot => copilot::normalize_copilot_model(raw_model),
        key_providers::ApiFormat::Kimicode => kimicode::normalize_upstream_model(raw_model),
        _ => raw_model.to_string(),
    };
    let scope_prefix = p.api_format.builtin_pool_id().unwrap_or("provider");
    let provider_id = p.id;
    wire::Target {
        name: p.name,
        provider_id: Some(provider_id.clone()),
        secrets,
        scope_key: Some(format!("{scope_prefix}:{provider_id}")),
        base_url: p.base_url,
        api_key: credential.access_token.clone(),
        format: p.api_format,
        auth: p.auth_field,
        // 选路已经剥掉了通道前缀；这里只防一手直接拿全名来的调用方。
        upstream_model,
        extra_headers,
        claude_oauth: None,
    }
}

impl Upstream for ProviderUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(async move {
            let p = key_providers::find_by_name(&self.db, &credential.label)
                .ok()
                .flatten()
                .or_else(|| {
                    key_providers::list(&self.db).ok().and_then(|all| {
                        all.into_iter()
                            .find(|item| item.name.eq_ignore_ascii_case(&credential.label))
                    })
                })
                .ok_or_else(|| {
                    UpstreamError::new(
                        UpstreamKind::Upstream,
                        404,
                        format!("供应商「{}」刚被删掉了", credential.label),
                    )
                })?;
            let target = build_provider_target(p, credential, request, Some(self.secrets.clone()));
            wire::execute(&target, request, on_delta).await
        })
    }
}

/// 供应商通道。lane 单独交回去：服务层要拿它出状态快照、清冷却。门禁和号队看的是同一份成员。
pub fn provider_channel(lane: Arc<ProviderLane>, db: Arc<Db>) -> Channel {
    let members = lane.members();
    let format_filter = lane.format_filter;
    let secrets = lane.secrets.clone();
    Channel {
        id: PROVIDER,
        platform: PROVIDER,
        label: "供应商",
        vendor: "provider",
        prefixes: PREFIXES,
        lane,
        upstream: Arc::new(ProviderUpstream {
            db: db.clone(),
            secrets,
        }),
        gate: Arc::new(ProviderGate {
            db,
            members,
            format_filter,
        }),
        passthrough: false,
    }
}

pub const WORKBUDDY_PREFIXES: &[&str] = &["workbuddy/", "wb/", "codebuddy/"];
pub const DOUBAO_PREFIXES: &[&str] = &["doubao/", "db/"];
pub const LOOMY_PREFIXES: &[&str] = &["loomy/", "xunfei/", "iflytek/"];
pub const QUWORK_PREFIXES: &[&str] = &["quwork/", "qurwork/"];
pub const RACCOON_PREFIXES: &[&str] = &["raccoon/", "xhx/", "xiaohuanxiong/"];
pub const KIMICODE_PREFIXES: &[&str] = &["kimicode/", "kimi-code/", "kimi-cli/"];
pub const CODEARTS_PREFIXES: &[&str] = &["codearts/", "madao/"];
pub const TRAE_PREFIXES: &[&str] = &["trae/", "trae-cn/", "trae-sg/", "trae-solo/"];
pub const CATPAW_PREFIXES: &[&str] = &["catpaw/", "catdesk/", "maozhua/"];
pub const AMAZON_QUICK_PREFIXES: &[&str] = &["amazon-quick/", "aws-quick/", "quickwork/", "quick/"];
pub const QWEN_CODE_PREFIXES: &[&str] = &["qwen-code/", "qwen_code/", "qwencode/"];
pub const IFLOW_PREFIXES: &[&str] = &["iflow/", "iflow-cli/", "xinliu/"];
pub const BAILIAN_CODING_PREFIXES: &[&str] =
    &["bailian-coding/", "bailian_coding/", "dashscope-coding/"];
pub const OPENCODE_ZEN_PREFIXES: &[&str] = &["opencode-zen/", "opencode_zen/", "zen/"];

/// 统一描述所有内置独立号池渠道的元信息（免除 15 份重复通道与池逻辑）。
#[derive(Debug, Clone, Copy)]
pub struct BuiltinPoolSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub short_label: &'static str,
    pub vendor: &'static str,
    pub format: ApiFormat,
    pub prefixes: &'static [&'static str],
    pub default_base_url: &'static str,
    pub website: &'static str,
    pub default_models: &'static [&'static str],
}

pub const BUILTIN_POOL_SPECS: &[BuiltinPoolSpec] = &[
    BuiltinPoolSpec {
        id: AMAZON_QUICK,
        label: "Amazon Quick 号池",
        short_label: "Amazon Quick",
        vendor: "amazon-quick",
        format: ApiFormat::AmazonQuick,
        prefixes: AMAZON_QUICK_PREFIXES,
        default_base_url: amazon_quick::DEFAULT_BASE_URL,
        website: amazon_quick::WEBSITE,
        default_models: amazon_quick::SEED_MODELS,
    },
    BuiltinPoolSpec {
        id: TRAE,
        label: "Trae IDE 号池",
        short_label: "Trae",
        vendor: "trae",
        format: ApiFormat::Trae,
        prefixes: TRAE_PREFIXES,
        default_base_url: trae::DEFAULT_CN_BASE_URL,
        website: trae::WEBSITE_CN,
        default_models: trae::CN_SEED_MODELS,
    },
    BuiltinPoolSpec {
        id: LOOMY,
        label: "科大讯飞 Loomy 号池",
        short_label: "Loomy",
        vendor: "loomy",
        format: ApiFormat::Loomy,
        prefixes: LOOMY_PREFIXES,
        default_base_url: loomy::DEFAULT_BASE_URL,
        website: loomy::WEBSITE,
        default_models: loomy::SEED_MODELS,
    },
    BuiltinPoolSpec {
        id: QUWORK,
        label: "微服 QuWork 号池",
        short_label: "QuWork",
        vendor: "quwork",
        format: ApiFormat::Quwork,
        prefixes: QUWORK_PREFIXES,
        default_base_url: quwork::DEFAULT_BASE_URL,
        website: quwork::WEBSITE,
        default_models: quwork::SEED_MODELS,
    },
    BuiltinPoolSpec {
        id: RACCOON,
        label: "商汤小浣熊号池",
        short_label: "商汤小浣熊",
        vendor: "raccoon",
        format: ApiFormat::Raccoon,
        prefixes: RACCOON_PREFIXES,
        default_base_url: raccoon::DEFAULT_BASE_URL,
        website: raccoon::ORIGIN,
        default_models: raccoon::SEED_MODELS,
    },
    BuiltinPoolSpec {
        id: CODEARTS,
        label: "华为云 CodeArts 号池",
        short_label: "CodeArts",
        vendor: "codearts",
        format: ApiFormat::Codearts,
        prefixes: CODEARTS_PREFIXES,
        default_base_url: codearts::DEFAULT_BASE_URL,
        website: codearts::WEBSITE,
        default_models: codearts::SEED_MODELS,
    },
    BuiltinPoolSpec {
        id: KIMICODE,
        label: "Kimi Code CLI 号池",
        short_label: "Kimi Code",
        vendor: "kimicode",
        format: ApiFormat::Kimicode,
        prefixes: KIMICODE_PREFIXES,
        default_base_url: kimicode::DEFAULT_BASE_URL,
        website: "https://www.kimi.com/coding",
        default_models: kimicode::SEED_MODELS,
    },
    BuiltinPoolSpec {
        id: CATPAW,
        label: "美团 CatPaw 号池",
        short_label: "美团 CatPaw",
        vendor: "catpaw",
        format: ApiFormat::Catpaw,
        prefixes: CATPAW_PREFIXES,
        default_base_url: catpaw::DEFAULT_BASE_URL,
        website: catpaw::WEBSITE,
        default_models: catpaw::SEED_MODELS,
    },
    BuiltinPoolSpec {
        id: WORKBUDDY,
        label: "WorkBuddy 号池",
        short_label: "WorkBuddy",
        vendor: "workbuddy",
        format: ApiFormat::Workbuddy,
        prefixes: WORKBUDDY_PREFIXES,
        default_base_url: WORKBUDDY_DEFAULT_BASE_URL_CN,
        website: "https://www.workbuddy.cn",
        default_models: WORKBUDDY_DEFAULT_MODELS,
    },
    BuiltinPoolSpec {
        id: DOUBAO,
        label: "豆包桌面端号池",
        short_label: "豆包",
        vendor: "doubao",
        format: ApiFormat::Doubao,
        prefixes: DOUBAO_PREFIXES,
        default_base_url: doubao::DEFAULT_ORIGIN,
        website: doubao::DEFAULT_ORIGIN,
        default_models: doubao::SEED_MODELS,
    },
    BuiltinPoolSpec {
        id: COPILOT,
        label: "GitHub Copilot 号池",
        short_label: "GitHub Copilot",
        vendor: "copilot",
        format: ApiFormat::Copilot,
        prefixes: copilot::COPILOT_PREFIXES,
        default_base_url: copilot::COPILOT_DEFAULT_API_BASE,
        website: "https://github.com/features/copilot",
        default_models: copilot::COPILOT_DEFAULT_MODELS,
    },
    BuiltinPoolSpec {
        id: QWEN_CODE,
        label: "通义 Qwen Code 号池",
        short_label: "Qwen Code",
        vendor: "qwen-code",
        format: ApiFormat::QwenCode,
        prefixes: QWEN_CODE_PREFIXES,
        default_base_url: qwen_code::DEFAULT_BASE_URL,
        website: qwen_code::WEBSITE,
        default_models: qwen_code::DEFAULT_MODELS,
    },
    BuiltinPoolSpec {
        id: IFLOW,
        label: "心流 iFlow 号池",
        short_label: "iFlow",
        vendor: "iflow",
        format: ApiFormat::Iflow,
        prefixes: IFLOW_PREFIXES,
        default_base_url: iflow::DEFAULT_BASE_URL,
        website: iflow::WEBSITE_URL,
        default_models: iflow::DEFAULT_MODELS,
    },
    BuiltinPoolSpec {
        id: BAILIAN_CODING,
        label: "百炼 Coding Plan 号池",
        short_label: "百炼 Coding Plan",
        vendor: "bailian-coding",
        format: ApiFormat::BailianCoding,
        prefixes: BAILIAN_CODING_PREFIXES,
        default_base_url: bailian_coding::DEFAULT_BASE_URL_CN,
        website: bailian_coding::WEBSITE_URL,
        default_models: bailian_coding::DEFAULT_MODELS,
    },
    BuiltinPoolSpec {
        id: OPENCODE_ZEN,
        label: "OpenCode Zen 号池",
        short_label: "OpenCode Zen",
        vendor: "opencode-zen",
        format: ApiFormat::OpencodeZen,
        prefixes: OPENCODE_ZEN_PREFIXES,
        default_base_url: opencode_zen::DEFAULT_BASE_URL,
        website: opencode_zen::WEBSITE_URL,
        default_models: opencode_zen::DEFAULT_MODELS,
    },
];

pub fn builtin_pool_spec(id_or_alias: &str) -> Option<&'static BuiltinPoolSpec> {
    let canonical = crate::channel::parse_id(id_or_alias)?;
    BUILTIN_POOL_SPECS.iter().find(|s| s.id == canonical)
}

pub fn builtin_pool_channel_with_lane(
    spec: &BuiltinPoolSpec,
    lane: Arc<ProviderLane>,
    db: Arc<Db>,
) -> Channel {
    let secrets = lane.secrets.clone();
    Channel {
        id: spec.id,
        platform: spec.id,
        label: spec.label,
        vendor: spec.vendor,
        prefixes: spec.prefixes,
        lane,
        upstream: Arc::new(ProviderUpstream {
            db: db.clone(),
            secrets,
        }),
        gate: Arc::new(ProviderGate {
            db,
            members: None,
            format_filter: Some(spec.format),
        }),
        passthrough: false,
    }
}

fn build_pool_existing_snapshot(
    db: &Db,
    secrets: &dyn SecretStore,
    format: ApiFormat,
    platform_id: &str,
) -> crate::bundle_guard::ExistingCredSnapshot {
    let mut snap = crate::bundle_guard::ExistingCredSnapshot::new();
    for p in key_providers::list(db).unwrap_or_default() {
        if p.api_format != format {
            continue;
        }
        let raw_key = secrets
            .get(&aetherhub_store::keys::key_provider_secret(&p.id))
            .ok()
            .flatten()
            .map(|s| s.expose().to_string())
            .unwrap_or_default();
        let mut jwt_exp_unix = crate::bundle_guard::extract_jwt_exp_unix(&raw_key);
        let mut has_refresh = raw_key.contains("refresh_token") || raw_key.contains("refreshToken");
        if raw_key.trim_start().starts_with('{') {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw_key) {
                for k in [
                    "accessToken",
                    "access_token",
                    "token",
                    "id_token",
                    "idToken",
                ] {
                    if jwt_exp_unix.is_none() {
                        if let Some(s) = v.get(k).and_then(|x| x.as_str()) {
                            jwt_exp_unix = crate::bundle_guard::extract_jwt_exp_unix(s);
                        }
                    }
                }
                if !has_refresh {
                    has_refresh = v
                        .get("refresh_token")
                        .or_else(|| v.get("refreshToken"))
                        .and_then(|x| x.as_str())
                        .is_some_and(|s| !s.trim().is_empty());
                }
            }
        }
        let info = crate::bundle_guard::ExistingCredInfo {
            jwt_exp_unix,
            has_refresh,
            enabled: p.enabled,
        };
        snap.insert(platform_id, p.name.as_str(), info.clone());
        snap.insert(platform_id, p.id.as_str(), info);
    }
    snap
}

fn split_named_plain_line(line: &str) -> (Option<String>, String) {
    if let Some((left, right)) = line.split_once("----") {
        (
            Some(left.trim().to_string()).filter(|s| !s.is_empty()),
            right.trim().to_string(),
        )
    } else {
        (None, line.trim().to_string())
    }
}

/// 为号池批量导入分配下一个未占用的顺序名称（`{prefix}-1`, `{prefix}-2`, ...），
/// 即使此前删除了 `#1` 只剩 `#2`，也不会用 `count + 1` 与 `#2` 撞名覆盖已有条目。
pub fn next_unused_pool_name(existing: &[KeyProvider], prefix: &str) -> String {
    let mut used: std::collections::HashSet<String> = existing
        .iter()
        .map(|p| p.name.to_ascii_lowercase())
        .collect();
    next_unused_name_in(&mut used, prefix)
}

fn next_unused_name_in(used: &mut std::collections::HashSet<String>, prefix: &str) -> String {
    let mut n = 1usize;
    loop {
        let candidate = format!("{prefix}-{n}");
        if used.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
        n += 1;
    }
}

fn resolve_pool_item_name(
    custom_name: Option<String>,
    used: &mut std::collections::HashSet<String>,
    prefix: &str,
) -> String {
    match custom_name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        Some(base) => {
            let existing: Vec<String> = used.iter().cloned().collect();
            let chosen = common::next_unused_name(&existing, &base);
            used.insert(chosen.to_ascii_lowercase());
            chosen
        }
        None => next_unused_name_in(used, prefix),
    }
}

fn run_guarded_pool_batch_import(
    db: &Db,
    secrets: &dyn SecretStore,
    format: ApiFormat,
    platform_id: &str,
    lines: &str,
    mut build_input: impl FnMut(
        crate::bundle_guard::PreparedPayload,
        &mut std::collections::HashSet<String>,
    ) -> Option<KeyProviderInput>,
) -> PoolBatchImportResult {
    let snap = build_pool_existing_snapshot(db, secrets, format, platform_id);
    let audited = crate::bundle_guard::audit_and_sanitize(
        lines,
        &crate::bundle_guard::GuardOptions {
            platform_hint: Some(platform_id.to_string()),
            safe_disabled: false,
            protect_existing: true,
            allow_expired: false,
        },
        &snap,
    );

    let existing = key_providers::list(db).unwrap_or_default();
    let mut used_names: std::collections::HashSet<String> = existing
        .iter()
        .map(|p| p.name.to_ascii_lowercase())
        .collect();
    let mut imported = 0usize;
    let mut skipped = audited.inspect.blocked_count + audited.inspect.protected_count;
    let mut errors: Vec<String> = audited
        .inspect
        .items
        .iter()
        .filter(|it| {
            matches!(
                it.status,
                crate::bundle_guard::AuditItemStatus::Blocked
                    | crate::bundle_guard::AuditItemStatus::Protected
            )
        })
        .map(|it| format!("{}：{}", it.label, it.notes.join("；")))
        .collect();

    for (idx, item) in audited.ready.into_iter().enumerate() {
        let Some(input) = build_input(item.payload, &mut used_names) else {
            skipped += 1;
            continue;
        };
        let name = input.name.clone();
        match key_providers::save(db, secrets, input) {
            Ok(_) => imported += 1,
            Err(e) => errors.push(format!("第 {} 条（{}）：{}", idx + 1, name, e)),
        }
    }

    PoolBatchImportResult {
        imported,
        skipped,
        errors,
    }
}

/// 规范化 `QwenCode` / `Iflow` 的导入凭证 JSON：
/// - `QwenCode`：解包 `{ "oauth_creds": { ... } }` 并补齐外层缺失的身份/域名字段；
/// - 两者：若 `creds.api_key`/`apiKey` 是 AetherHub 导出的 JSON 对象字符串则直接解包，避免双重包裹；
/// - `Iflow`：若 `creds.api_key`/`apiKey` 是 `BXAuth=...` / `Cookie: ...` / Netscape Cookie 文本，
///   改写为 `bx_auth` + `cookie` 字段，防止被误当作 Bearer `api_key`；
/// - `QwenCode`：若仅含 `api_key`/`apiKey`（如纯文本行导入），改写为 `access_token` 字段。
pub(crate) fn serialize_qwen_or_iflow_creds(
    format: ApiFormat,
    item: &Value,
    creds: &Value,
) -> Option<String> {
    if !matches!(format, ApiFormat::QwenCode | ApiFormat::Iflow) {
        return None;
    }

    if format == ApiFormat::QwenCode {
        let oauth_obj = creds
            .get("oauth_creds")
            .or_else(|| creds.get("oauthCreds"))
            .or_else(|| item.get("oauth_creds"))
            .or_else(|| item.get("oauthCreds"))
            .and_then(Value::as_object);
        if let Some(inner) = oauth_obj {
            let mut merged = inner.clone();
            for src in [creds, item] {
                if let Some(m) = src.as_object() {
                    for k in [
                        "resource_url",
                        "resourceUrl",
                        "email",
                        "user_id",
                        "userId",
                        "uid",
                        "device_id",
                        "deviceId",
                        "base_url",
                        "baseUrl",
                    ] {
                        if !merged.contains_key(k) {
                            if let Some(v) = m.get(k).filter(|v| !v.is_null()) {
                                merged.insert(k.to_string(), v.clone());
                            }
                        }
                    }
                }
            }
            return serde_json::to_string(&Value::Object(merged)).ok();
        }
    }

    if let Some(raw_k) = creds
        .get("api_key")
        .or_else(|| creds.get("apiKey"))
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_start_matches('\u{feff}').trim())
        .filter(|s| !s.is_empty())
    {
        if raw_k.starts_with('{') {
            if let Ok(Value::Object(_)) = serde_json::from_str::<Value>(raw_k) {
                return Some(raw_k.to_string());
            }
        }
        if format == ApiFormat::Iflow {
            let parsed_rk = iflow::IflowCredentials::parse(raw_k);
            if parsed_rk.bx_auth.is_some() {
                let mut obj = creds.as_object().cloned().unwrap_or_default();
                obj.remove("api_key");
                obj.remove("apiKey");
                if let Some(bx) = parsed_rk.bx_auth {
                    obj.entry("bx_auth".to_string())
                        .or_insert(Value::String(bx));
                }
                if let Some(cookie) = parsed_rk.cookie {
                    obj.entry("cookie".to_string())
                        .or_insert(Value::String(cookie));
                }
                return serde_json::to_string(&Value::Object(obj)).ok();
            }
        } else if format == ApiFormat::QwenCode {
            let has_qwen_token_or_rt = creds.as_object().is_some_and(|m| {
                [
                    "access_token",
                    "accessToken",
                    "token",
                    "refresh_token",
                    "refreshToken",
                ]
                .iter()
                .any(|k| {
                    m.get(*k)
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty())
                })
            });
            if !has_qwen_token_or_rt {
                let mut obj = creds.as_object().cloned().unwrap_or_default();
                obj.remove("api_key");
                obj.remove("apiKey");
                obj.insert("access_token".to_string(), Value::String(raw_k.to_string()));
                return serde_json::to_string(&Value::Object(obj)).ok();
            }
        }
    }

    serde_json::to_string(creds).ok()
}

/// 通用内置号池批量导入（经由 `bundle_guard` 离线清洗脏 JSON、JWT 优先过期校验、防共用指纹与防降级保护）。
pub fn batch_import_builtin_pool(
    db: &Db,
    secrets: &dyn SecretStore,
    platform: &str,
    lines: &str,
    base_url: Option<&str>,
    models: Option<Vec<String>>,
) -> PoolBatchImportResult {
    let Some(spec) = builtin_pool_spec(platform) else {
        return PoolBatchImportResult {
            imported: 0,
            skipped: 0,
            errors: vec![format!("未知的内置号池平台：{platform}")],
        };
    };
    match spec.format {
        ApiFormat::Workbuddy => {
            return batch_import_workbuddy(db, secrets, lines, base_url, models)
        }
        ApiFormat::Doubao => return batch_import_doubao(db, secrets, lines, models),
        ApiFormat::Copilot => return batch_import_copilot(db, secrets, lines, models),
        _ => {}
    }

    let effective_lines: std::borrow::Cow<'_, str> = if spec.format == ApiFormat::Quwork
        && !lines.trim_start().starts_with('{')
        && !lines.trim_start().starts_with('[')
        && lines.lines().count() > 1
        && lines.to_ascii_lowercase().contains("qurivs_llm_api_key:")
    {
        let yaml_key_lines = lines
            .lines()
            .filter(|l| {
                let t = l.trim().trim_start_matches('-').trim();
                t.split_once(':').is_some_and(|(k, _)| {
                    k.trim()
                        .trim_matches(|c| c == '"' || c == '\'')
                        .eq_ignore_ascii_case("QURIVS_LLM_API_KEY")
                })
            })
            .count();
        if yaml_key_lines == 1 {
            let parsed = quwork::QuworkCredentials::parse(lines);
            if !parsed.llm_key.is_empty() {
                std::borrow::Cow::Owned(parsed.llm_key)
            } else {
                std::borrow::Cow::Borrowed(lines)
            }
        } else {
            std::borrow::Cow::Borrowed(lines)
        }
    } else {
        std::borrow::Cow::Borrowed(lines)
    };

    run_guarded_pool_batch_import(
        db,
        secrets,
        spec.format,
        spec.id,
        effective_lines.as_ref(),
        |payload, used_names| {
            let (custom_name, cred, item_kimi_base_url) = match payload {
                crate::bundle_guard::PreparedPayload::Json(v) => {
                    let merged_codearts_creds: Option<Value> = if spec.format == ApiFormat::Codearts
                    {
                        v.get("credentials")
                            .and_then(Value::as_object)
                            .map(|c_obj| {
                                let mut merged = c_obj.clone();
                                for k in [
                                    "refresh_token",
                                    "refreshToken",
                                    "code_verifier",
                                    "codeVerifier",
                                    "dpop_private_key_jwk",
                                    "dpopPrivateKeyJwk",
                                    "dpopKeyPair",
                                    "dpop_key_pair",
                                ] {
                                    if !merged.contains_key(k) {
                                        if let Some(val) = v.get(k).filter(|val| !val.is_null()) {
                                            merged.insert(k.to_string(), val.clone());
                                        }
                                    }
                                }
                                Value::Object(merged)
                            })
                    } else {
                        None
                    };
                    let creds = merged_codearts_creds
                        .as_ref()
                        .or_else(|| v.get("credentials").filter(|c| c.is_object()))
                        .unwrap_or(&v);
                    let custom_name = v
                        .get("name")
                        .or_else(|| v.get("label"))
                        .or_else(|| v.get("email"))
                        .or_else(|| creds.get("name"))
                        .or_else(|| creds.get("email"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let preserve_quwork_full_json = spec.format == ApiFormat::Quwork
                        && creds.as_object().is_some_and(|m| {
                            m.contains_key("accessToken")
                                || m.contains_key("access_token")
                                || m.contains_key("refreshToken")
                                || m.contains_key("refresh_token")
                                || m.contains_key("user")
                                || m.contains_key("userInfo")
                                || m.contains_key("llmToken")
                                || m.contains_key("llm_token")
                        });
                    let serialized = if let Some(norm) =
                        serialize_qwen_or_iflow_creds(spec.format, &v, creds)
                    {
                        norm
                    } else if preserve_quwork_full_json {
                        serde_json::to_string(creds).unwrap_or_default()
                    } else if spec.format == ApiFormat::OpencodeZen {
                        creds
                            .get("api_key")
                            .or_else(|| creds.get("apiKey"))
                            .or_else(|| creds.get("key"))
                            .or_else(|| creds.get("token"))
                            .and_then(|x| x.as_str())
                            .map(str::trim)
                            .unwrap_or_default()
                            .to_string()
                    } else if spec.format == ApiFormat::BailianCoding {
                        let mut parsed =
                            bailian_coding::BailianCodingCredentials::parse(&v.to_string());
                        if parsed.api_key.is_none() {
                            parsed.api_key = creds
                                .get("access_token")
                                .or_else(|| creds.get("accessToken"))
                                .or_else(|| v.get("access_token"))
                                .or_else(|| v.get("accessToken"))
                                .and_then(|x| x.as_str())
                                .map(common::strip_bearer)
                                .filter(|s| {
                                    !s.is_empty()
                                        && s.is_ascii()
                                        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
                                });
                        }
                        if parsed
                            .api_key
                            .as_deref()
                            .is_none_or(|k| k.trim().is_empty())
                        {
                            String::new()
                        } else {
                            parsed.to_stored_json()
                        }
                    } else {
                        creds
                            .get("api_key")
                            .or_else(|| creds.get("apiKey"))
                            .and_then(|x| x.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .or_else(|| serde_json::to_string(creds).ok())
                            .unwrap_or_default()
                    };
                    let item_kimi_base_url = if spec.format == ApiFormat::Kimicode {
                        kimicode::KimiCodeCredentials::parse(&v.to_string()).base_url
                    } else if spec.format == ApiFormat::BailianCoding {
                        let parsed =
                            bailian_coding::BailianCodingCredentials::parse(&v.to_string());
                        Some(bailian_coding::effective_base_url(&parsed, None))
                    } else {
                        None
                    };
                    (custom_name, serialized, item_kimi_base_url)
                }
                crate::bundle_guard::PreparedPayload::PlainLine(line) => {
                    let (custom_name, cred) = split_named_plain_line(&line);
                    (custom_name, cred, None)
                }
            };
            if cred.trim().is_empty() {
                return None;
            }
            let name = resolve_pool_item_name(custom_name, used_names, spec.short_label);
            let explicit_base = base_url.map(str::trim).filter(|s| !s.is_empty());
            let resolved_url =
                if spec.format == ApiFormat::Kimicode || spec.format == ApiFormat::BailianCoding {
                    let cred_base = if spec.format == ApiFormat::Kimicode {
                        kimicode::KimiCodeCredentials::parse(&cred)
                            .base_url
                            .or(item_kimi_base_url)
                    } else {
                        let parsed = bailian_coding::BailianCodingCredentials::parse(&cred);
                        item_kimi_base_url
                            .or_else(|| Some(bailian_coding::effective_base_url(&parsed, None)))
                    };
                    let is_default_arg = explicit_base.is_none_or(|u| {
                        u.trim_end_matches('/')
                            .eq_ignore_ascii_case(spec.default_base_url.trim_end_matches('/'))
                    });
                    if is_default_arg {
                        cred_base.unwrap_or_else(|| spec.default_base_url.to_string())
                    } else {
                        explicit_base
                            .map(str::to_string)
                            .or(cred_base)
                            .unwrap_or_else(|| spec.default_base_url.to_string())
                    }
                } else {
                    explicit_base.map(str::to_string).unwrap_or_else(|| {
                        if spec.format == ApiFormat::Trae {
                            trae::TraeCredentials::parse(&cred)
                                .map(|c| c.default_base_url().to_string())
                                .unwrap_or_else(|_| spec.default_base_url.to_string())
                        } else if spec.format == ApiFormat::AmazonQuick {
                            amazon_quick::AmazonQuickCredentials::parse(
                                &cred,
                                Some(spec.default_base_url),
                            )
                            .map(|c| {
                                format!(
                                    "https://{}",
                                    c.effective_ws_host(Some(spec.default_base_url))
                                )
                            })
                            .unwrap_or_else(|_| spec.default_base_url.to_string())
                        } else if spec.format == ApiFormat::QwenCode {
                            let parsed = qwen_code::QwenCodeCredentials::parse(&cred);
                            qwen_code::effective_base_url(&parsed, None)
                        } else if spec.format == ApiFormat::Iflow {
                            let parsed = iflow::IflowCredentials::parse(&cred);
                            iflow::effective_base_url(&parsed, None)
                        } else if spec.format == ApiFormat::OpencodeZen {
                            let parsed = opencode_zen::OpencodeZenCredentials::parse(&cred);
                            opencode_zen::effective_base_url(&parsed, None)
                        } else {
                            spec.default_base_url.to_string()
                        }
                    })
                };
            let model_list: Vec<String> =
                models.clone().filter(|m| !m.is_empty()).unwrap_or_else(|| {
                    if spec.format == ApiFormat::Trae
                        && !resolved_url.contains("mchost.guru")
                        && !resolved_url.contains(".cn")
                    {
                        trae::INTL_SEED_MODELS
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect()
                    } else {
                        spec.default_models
                            .iter()
                            .map(|s| (*s).to_string())
                            .collect()
                    }
                });
            Some(KeyProviderInput {
                id: None,
                name,
                website: Some(spec.website.to_string()),
                base_url: resolved_url,
                api_format: spec.format,
                auth_field: AuthField::AuthToken,
                api_key: Some(cred),
                models: model_list,
                enabled: Some(true),
            })
        },
    )
}

pub const WORKBUDDY_DEFAULT_BASE_URL_CN: &str = "https://copilot.tencent.com";
pub const WORKBUDDY_DEFAULT_BASE_URL_INTL: &str = "https://www.workbuddy.ai";
pub const WORKBUDDY_DEFAULT_MODELS: &[&str] = workbuddy::CN_SEED_MODELS;

fn builtin_pool_channel_for(id: &str, db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Channel {
    let spec = builtin_pool_spec(id).expect("builtin pool spec");
    let lane = Arc::new(ProviderLane::with_format(
        db.clone(),
        secrets,
        spec.format,
        spec.prefixes,
    ));
    builtin_pool_channel_with_lane(spec, lane, db)
}

/// WorkBuddy 独立号池通道（`workbuddy/`），自动轮换所有启用的 `ApiFormat::Workbuddy` 账号。
pub fn workbuddy_pool_channel(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Channel {
    builtin_pool_channel_for(WORKBUDDY, db, secrets)
}

pub fn workbuddy_pool_channel_with_lane(lane: Arc<ProviderLane>, db: Arc<Db>) -> Channel {
    builtin_pool_channel_with_lane(
        builtin_pool_spec(WORKBUDDY).expect("workbuddy spec"),
        lane,
        db,
    )
}

/// 豆包本地桌面客户端独立号池通道（`doubao/`），自动轮换所有启用的 `ApiFormat::Doubao` 账号。
pub fn doubao_pool_channel(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Channel {
    builtin_pool_channel_for(DOUBAO, db, secrets)
}

pub fn doubao_pool_channel_with_lane(lane: Arc<ProviderLane>, db: Arc<Db>) -> Channel {
    builtin_pool_channel_with_lane(builtin_pool_spec(DOUBAO).expect("doubao spec"), lane, db)
}

/// GitHub Copilot 独立号池通道（`copilot/`），自动轮换所有启用的 `ApiFormat::Copilot` 账号。
pub fn copilot_pool_channel(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Channel {
    builtin_pool_channel_for(COPILOT, db, secrets)
}

pub fn copilot_pool_channel_with_lane(lane: Arc<ProviderLane>, db: Arc<Db>) -> Channel {
    builtin_pool_channel_with_lane(builtin_pool_spec(COPILOT).expect("copilot spec"), lane, db)
}

/// 批量导入 GitHub Copilot 号池（每行支持 `ghu_...` / `gho_...` 或 `名称----token`）。
pub fn batch_import_copilot(
    db: &Db,
    secrets: &dyn SecretStore,
    lines: &str,
    models: Option<Vec<String>>,
) -> PoolBatchImportResult {
    let model_list: Vec<String> = models.filter(|m| !m.is_empty()).unwrap_or_else(|| {
        copilot::COPILOT_DEFAULT_MODELS
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    });
    let existing = key_providers::list(db).unwrap_or_default();
    let mut used_names: std::collections::HashSet<String> = existing
        .iter()
        .map(|p| p.name.to_ascii_lowercase())
        .collect();
    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut errors = Vec::new();

    for (idx, raw_line) in lines.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (custom_name, raw_tok) = if let Some((left, right)) = line.split_once("----") {
            (Some(left.trim()), right.trim())
        } else {
            (None, line)
        };
        let token = copilot::clean_github_token(raw_tok);
        if token.is_empty() {
            skipped += 1;
            continue;
        }
        let name = resolve_pool_item_name(
            custom_name.filter(|s| !s.is_empty()).map(str::to_string),
            &mut used_names,
            "Copilot",
        );
        let input = KeyProviderInput {
            id: None,
            name: name.clone(),
            website: Some("https://github.com/features/copilot".into()),
            base_url: copilot::COPILOT_DEFAULT_API_BASE.into(),
            api_format: ApiFormat::Copilot,
            auth_field: AuthField::AuthToken,
            api_key: Some(token),
            models: model_list.clone(),
            enabled: Some(true),
        };
        match key_providers::save(db, secrets, input) {
            Ok(_) => imported += 1,
            Err(e) => errors.push(format!("第 {} 行（{}）：{}", idx + 1, name, e)),
        }
    }
    PoolBatchImportResult {
        imported,
        skipped,
        errors,
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolBatchImportResult {
    pub imported: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// 批量导入 WorkBuddy 号池（支持脏 JSON、导出数组、`token`、`token::uid`、`名称----token::uid`；
/// 经 `bundle_guard` 离线执行 JWT 优先过期修复与过期/残缺 JWT 拦截，防 401 误刷新封号）。
pub fn batch_import_workbuddy(
    db: &Db,
    secrets: &dyn SecretStore,
    lines: &str,
    base_url: Option<&str>,
    models: Option<Vec<String>>,
) -> PoolBatchImportResult {
    let default_url = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(WORKBUDDY_DEFAULT_BASE_URL_CN)
        .to_string();
    let explicit_models = models.filter(|m| !m.is_empty());

    run_guarded_pool_batch_import(
        db,
        secrets,
        ApiFormat::Workbuddy,
        WORKBUDDY,
        lines,
        |payload, used_names| {
            let (custom_name, cred, item_url) = match payload {
                crate::bundle_guard::PreparedPayload::Json(v) => {
                    let creds = v.get("credentials").filter(|c| c.is_object()).unwrap_or(&v);
                    let custom_name = v
                        .get("name")
                        .or_else(|| v.get("label"))
                        .or_else(|| v.get("email"))
                        .or_else(|| creds.get("name"))
                        .or_else(|| creds.get("email"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let tok = creds
                        .get("accessToken")
                        .or_else(|| creds.get("access_token"))
                        .or_else(|| creds.get("token"))
                        .or_else(|| creds.get("apiKey"))
                        .or_else(|| creds.get("api_key"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    let uid = creds
                        .get("uid")
                        .or_else(|| creds.get("userId"))
                        .or_else(|| creds.get("user_id"))
                        .or_else(|| v.get("uid"))
                        .or_else(|| v.get("userId"))
                        .and_then(|x| {
                            x.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .or_else(|| x.as_i64().map(|n| n.to_string()))
                                .or_else(|| x.as_u64().map(|n| n.to_string()))
                        });
                    let refresh_tok = creds
                        .get("refreshToken")
                        .or_else(|| creds.get("refresh_token"))
                        .or_else(|| v.get("refreshToken"))
                        .or_else(|| v.get("refresh_token"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let device_id = creds
                        .get("deviceId")
                        .or_else(|| creds.get("device_id"))
                        .or_else(|| v.get("deviceId"))
                        .or_else(|| v.get("device_id"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let raw_realm = v
                        .get("realm")
                        .or_else(|| v.get("region"))
                        .or_else(|| creds.get("realm"))
                        .or_else(|| creds.get("region"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let enterprise_id = creds
                        .get("enterpriseId")
                        .or_else(|| creds.get("enterprise_id"))
                        .or_else(|| creds.get("orgId"))
                        .or_else(|| creds.get("org_id"))
                        .or_else(|| creds.get("corpId"))
                        .or_else(|| creds.get("corp_id"))
                        .or_else(|| v.get("enterpriseId"))
                        .or_else(|| v.get("enterprise_id"))
                        .or_else(|| v.get("orgId"))
                        .or_else(|| v.get("org_id"))
                        .or_else(|| v.get("corpId"))
                        .or_else(|| v.get("corp_id"))
                        .and_then(|x| {
                            x.as_str()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .or_else(|| x.as_i64().map(|n| n.to_string()))
                                .or_else(|| x.as_u64().map(|n| n.to_string()))
                        });
                    let client_surface = creds
                        .get("clientSurface")
                        .or_else(|| creds.get("client_surface"))
                        .or_else(|| creds.get("surface"))
                        .or_else(|| v.get("clientSurface"))
                        .or_else(|| v.get("client_surface"))
                        .or_else(|| v.get("surface"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let cred = if tok.is_empty() {
                        String::new()
                    } else if refresh_tok.is_some()
                        || device_id.is_some()
                        || raw_realm.is_some()
                        || enterprise_id.is_some()
                        || client_surface.is_some()
                    {
                        let (bare_tok, parsed_uid) = workbuddy::parse_token_and_uid(tok);
                        let wb = workbuddy::WorkBuddyCredentials {
                            expires_at: workbuddy::jwt_exp_unix(&bare_tok),
                            access_token: bare_tok,
                            uid: uid.or(parsed_uid),
                            refresh_token: refresh_tok.map(str::to_string),
                            device_id: device_id.map(str::to_string),
                            realm: raw_realm.map(str::to_string),
                            enterprise_id,
                            domain: None,
                            client_surface: client_surface
                                .or_else(|| Some("codebuddy-cli".to_string())),
                        };
                        wb.to_stored_json()
                    } else if let Some(u) = uid.filter(|_| !tok.contains("::")) {
                        format!("{tok}::{u}")
                    } else {
                        tok.to_string()
                    };
                    let url = creds
                        .get("base_url")
                        .or_else(|| creds.get("baseUrl"))
                        .or_else(|| v.get("base_url"))
                        .or_else(|| v.get("baseUrl"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            if workbuddy::is_intl_realm_hint(raw_realm) {
                                WORKBUDDY_DEFAULT_BASE_URL_INTL.to_string()
                            } else {
                                default_url.clone()
                            }
                        });
                    (custom_name, cred, url)
                }
                crate::bundle_guard::PreparedPayload::PlainLine(line) => {
                    let (n, c) = split_named_plain_line(&line);
                    (n, c, default_url.clone())
                }
            };
            if cred.is_empty() {
                return None;
            }
            let name = resolve_pool_item_name(custom_name, used_names, "WorkBuddy");
            let item_models: Vec<String> = explicit_models.clone().unwrap_or_else(|| {
                workbuddy::seed_models_for_base_url(&item_url)
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect()
            });
            Some(KeyProviderInput {
                id: None,
                name,
                website: Some(if workbuddy::is_cn_realm(&item_url) {
                    "https://www.workbuddy.cn".into()
                } else {
                    "https://www.workbuddy.ai".into()
                }),
                base_url: item_url,
                api_format: ApiFormat::Workbuddy,
                auth_field: AuthField::AuthToken,
                api_key: Some(cred),
                models: item_models,
                enabled: Some(true),
            })
        },
    )
}

/// 批量导入豆包号池（支持脏 JSON、导出数组、`Cookie` 或 `名称----Cookie`；
/// 经 `bundle_guard` 离线清洗换行并拦截缺失 `sessionid`/`sid_guard` 的残缺 Cookie）。
pub fn batch_import_doubao(
    db: &Db,
    secrets: &dyn SecretStore,
    lines: &str,
    models: Option<Vec<String>>,
) -> PoolBatchImportResult {
    let model_list: Vec<String> = models.filter(|m| !m.is_empty()).unwrap_or_else(|| {
        doubao::SEED_MODELS
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    });

    run_guarded_pool_batch_import(
        db,
        secrets,
        ApiFormat::Doubao,
        DOUBAO,
        lines,
        |payload, used_names| {
            let (custom_name, cookie) = match payload {
                crate::bundle_guard::PreparedPayload::Json(v) => {
                    let creds = v.get("credentials").filter(|c| c.is_object()).unwrap_or(&v);
                    let custom_name = v
                        .get("name")
                        .or_else(|| v.get("label"))
                        .or_else(|| creds.get("name"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let cookie = creds
                        .get("cookie")
                        .or_else(|| creds.get("api_key"))
                        .or_else(|| creds.get("apiKey"))
                        .or_else(|| creds.get("token"))
                        .or_else(|| v.get("cookie"))
                        .and_then(|x| x.as_str())
                        .map(str::trim)
                        .unwrap_or("")
                        .to_string();
                    (custom_name, cookie)
                }
                crate::bundle_guard::PreparedPayload::PlainLine(line) => {
                    split_named_plain_line(&line)
                }
            };
            if cookie.is_empty() {
                return None;
            }
            let name = resolve_pool_item_name(custom_name, used_names, "豆包");
            Some(KeyProviderInput {
                id: None,
                name,
                website: Some(doubao::DEFAULT_ORIGIN.into()),
                base_url: doubao::DEFAULT_ORIGIN.into(),
                api_format: ApiFormat::Doubao,
                auth_field: AuthField::AuthToken,
                api_key: Some(cookie),
                models: model_list.clone(),
                enabled: Some(true),
            })
        },
    )
}

/// 高性价比划算渠道一键预设（共享 `ProviderLane` 多 Key 接力与统一单 Key 优先级路由）。
pub fn batch_import_preset_provider(
    db: &Db,
    secrets: &dyn SecretStore,
    preset_id: &str,
    lines: &str,
    models: Option<Vec<String>>,
) -> PoolBatchImportResult {
    let (label, website, base_url, api_format, default_models): (
        &str,
        &str,
        &str,
        ApiFormat,
        &[&str],
    ) = match preset_id.trim().to_ascii_lowercase().as_str() {
        "deepseek" => (
            "DeepSeek",
            "https://platform.deepseek.com",
            "https://api.deepseek.com/v1",
            ApiFormat::OpenaiChat,
            &[
                "deepseek-chat",
                "deepseek-reasoner",
                "deepseek-r1",
                "deepseek-v3",
            ],
        ),
        "siliconflow" => (
            "硅基流动",
            "https://cloud.siliconflow.cn",
            "https://api.siliconflow.cn/v1",
            ApiFormat::OpenaiChat,
            &[
                "Pro/deepseek-ai/DeepSeek-R1",
                "Pro/deepseek-ai/DeepSeek-V3",
                "Qwen/Qwen3-235B-A22B",
                "deepseek-r1",
            ],
        ),
        "openrouter" => (
            "OpenRouter",
            "https://openrouter.ai",
            "https://openrouter.ai/api/v1",
            ApiFormat::OpenaiChat,
            &[
                "anthropic/claude-sonnet-4.5",
                "openai/gpt-5",
                "google/gemini-2.5-pro",
                "deepseek/deepseek-r1",
            ],
        ),
        "zhipu" => (
            "智谱GLM",
            "https://open.bigmodel.cn",
            "https://open.bigmodel.cn/api/paas/v4",
            ApiFormat::OpenaiChat,
            &["glm-4.5", "glm-4-plus", "glm-4-flash"],
        ),
        "bailian" => (
            "阿里云百炼",
            "https://bailian.console.aliyun.com",
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            ApiFormat::OpenaiChat,
            &["qwen3-coder-plus", "qwen-max", "deepseek-r1"],
        ),
        "ark" => (
            "火山方舟",
            "https://console.volcengine.com/ark",
            "https://ark.cn-beijing.volces.com/api/v3",
            ApiFormat::OpenaiChat,
            &[
                "doubao-seed-2.0-pro",
                "doubao-1-5-pro-32k-250115",
                "deepseek-r1",
            ],
        ),
        "ark-coding" => (
            "火山方舟 Coding",
            "https://console.volcengine.com/ark",
            "https://ark.cn-beijing.volces.com/api/coding/v3",
            ApiFormat::OpenaiChat,
            &[
                "ark-code-latest",
                "doubao-seed-code",
                "doubao-seed-2.0-pro",
                "deepseek-v3.2",
                "glm-4.7",
                "kimi-k2.5",
            ],
        ),
        "ark-coding-anthropic" => (
            "火山方舟 Coding (Claude)",
            "https://console.volcengine.com/ark",
            "https://ark.cn-beijing.volces.com/api/coding",
            ApiFormat::Anthropic,
            &[
                "ark-code-latest",
                "doubao-seed-code",
                "doubao-seed-2.0-pro",
                "deepseek-v3.2",
                "glm-4.7",
                "kimi-k2.5",
            ],
        ),
        "moonshot" => (
            "Kimi",
            "https://platform.moonshot.cn",
            "https://api.moonshot.cn/v1",
            ApiFormat::OpenaiChat,
            &["kimi-k2-0905-preview", "moonshot-v1-128k"],
        ),
        "gemini" => (
            "Google AI Studio",
            "https://aistudio.google.com",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            ApiFormat::OpenaiChat,
            &["gemini-2.5-pro", "gemini-2.5-flash", "gemini-2.0-flash"],
        ),
        "nvidia" => (
            "NVIDIA NIM",
            "https://build.nvidia.com",
            "https://integrate.api.nvidia.com/v1",
            ApiFormat::OpenaiChat,
            &[
                "deepseek-ai/deepseek-r1",
                "qwen/qwen3-235b-a22b",
                "meta/llama-3.3-70b-instruct",
            ],
        ),
        "groq" => (
            "Groq",
            "https://console.groq.com",
            "https://api.groq.com/openai/v1",
            ApiFormat::OpenaiChat,
            &[
                "llama-3.3-70b-versatile",
                "deepseek-r1-distill-llama-70b",
                "qwen/qwen3-32b",
            ],
        ),
        "modelscope" => (
            "魔搭 ModelScope",
            "https://modelscope.cn",
            "https://api-inference.modelscope.cn/v1",
            ApiFormat::OpenaiChat,
            &[
                "Qwen/Qwen3-235B-A22B",
                "deepseek-ai/DeepSeek-R1",
                "deepseek-ai/DeepSeek-V3",
            ],
        ),
        "minimax" => (
            "MiniMax",
            "https://platform.minimaxi.com",
            "https://api.minimax.chat/v1",
            ApiFormat::OpenaiChat,
            &["MiniMax-Text-01", "abab6.5s-chat"],
        ),
        "xai" => (
            "xAI Grok",
            "https://console.x.ai",
            "https://api.x.ai/v1",
            ApiFormat::OpenaiChat,
            &["grok-4", "grok-4-fast", "grok-3-mini"],
        ),
        "cerebras" => (
            "Cerebras",
            "https://cloud.cerebras.ai",
            "https://api.cerebras.ai/v1",
            ApiFormat::OpenaiChat,
            &["qwen-3-235b-a22b", "gpt-oss-120b", "llama-3.3-70b"],
        ),
        "mistral" => (
            "Mistral Codestral",
            "https://console.mistral.ai",
            "https://api.mistral.ai/v1",
            ApiFormat::OpenaiChat,
            &[
                "codestral-latest",
                "devstral-medium-latest",
                "mistral-large-latest",
            ],
        ),
        "infini" => (
            "无问芯穹 Infini-AI",
            "https://cloud.infini-ai.com",
            "https://cloud.infini-ai.com/maas/v1",
            ApiFormat::OpenaiChat,
            &["deepseek-v3", "deepseek-r1", "qwen3-235b-a22b"],
        ),
        "stepfun" => (
            "阶跃星辰 StepFun",
            "https://platform.stepfun.com",
            "https://api.stepfun.com/v1",
            ApiFormat::OpenaiChat,
            &["step-3", "step-2-16k", "step-1o-turbo-vision"],
        ),
        "together" => (
            "Together AI",
            "https://api.together.ai",
            "https://api.together.xyz/v1",
            ApiFormat::OpenaiChat,
            &[
                "deepseek-ai/DeepSeek-R1",
                "Qwen/Qwen3-235B-A22B-fp8-tput",
                "meta-llama/Llama-4-Maverick-17B-128E-Instruct-FP8",
            ],
        ),
        "fireworks" => (
            "Fireworks AI",
            "https://fireworks.ai",
            "https://api.fireworks.ai/inference/v1",
            ApiFormat::OpenaiChat,
            &[
                "accounts/fireworks/models/deepseek-r1-0528",
                "accounts/fireworks/models/qwen3-235b-a22b",
                "accounts/fireworks/models/llama4-maverick-instruct-basic",
            ],
        ),
        "perplexity" => (
            "Perplexity Sonar",
            "https://docs.perplexity.ai",
            "https://api.perplexity.ai",
            ApiFormat::OpenaiChat,
            &["sonar-pro", "sonar-reasoning-pro", "sonar"],
        ),
        "hunyuan" => (
            "腾讯混元",
            "https://cloud.tencent.com/product/hunyuan",
            "https://api.hunyuan.cloud.tencent.com/v1",
            ApiFormat::OpenaiChat,
            &["hunyuan-turbos-latest", "hunyuan-t1-latest", "hunyuan-pro"],
        ),
        "lmstudio" => (
            "本地 LM Studio",
            "https://lmstudio.ai",
            "http://127.0.0.1:1234/v1",
            ApiFormat::OpenaiChat,
            &["local-model"],
        ),
        "ollama" => (
            "本地 Ollama",
            "https://ollama.com",
            "http://127.0.0.1:11434/v1",
            ApiFormat::OpenaiChat,
            &["qwen3:latest", "deepseek-r1:latest", "llama3.3:latest"],
        ),
        other => {
            return PoolBatchImportResult {
                imported: 0,
                skipped: 0,
                errors: vec![format!("未知的划算渠道预设：{other}")],
            };
        }
    };

    let model_list: Vec<String> = models
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| default_models.iter().map(|s| (*s).to_string()).collect());
    let existing = key_providers::list(db).unwrap_or_default();
    let mut used_names: std::collections::HashSet<String> = existing
        .iter()
        .map(|p| p.name.to_ascii_lowercase())
        .collect();
    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut errors = Vec::new();

    for (idx, raw_line) in lines.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (custom_name, key) = if let Some((left, right)) = line.split_once("----") {
            (Some(left.trim()), right.trim())
        } else if let Some((left, right)) = line.split_once('|') {
            (Some(left.trim()), right.trim())
        } else {
            (None, line)
        };
        let key = key
            .strip_prefix("Bearer ")
            .or_else(|| key.strip_prefix("bearer "))
            .unwrap_or(key)
            .trim();
        if key.is_empty() {
            skipped += 1;
            continue;
        }
        let name = resolve_pool_item_name(
            custom_name.filter(|s| !s.is_empty()).map(str::to_string),
            &mut used_names,
            label,
        );
        let input = KeyProviderInput {
            id: None,
            name: name.clone(),
            website: Some(website.to_string()),
            base_url: base_url.to_string(),
            api_format,
            auth_field: AuthField::AuthToken,
            api_key: Some(key.to_string()),
            models: model_list.clone(),
            enabled: Some(true),
        };
        match key_providers::save(db, secrets, input) {
            Ok(_) => imported += 1,
            Err(e) => errors.push(format!("第 {} 行（{}）：{}", idx + 1, name, e)),
        }
    }
    PoolBatchImportResult {
        imported,
        skipped,
        errors,
    }
}

/// 单个供应商/号池账号实时同步模型目录结果。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncProviderModelsOutcome {
    pub provider: KeyProvider,
    pub total: usize,
    pub added: usize,
    pub source: String,
}

const CODEARTS_GATEWAY_CONFIG_URL: &str =
    "https://opengw.developer.huaweicloud.com/api/v1/gateway/config";

/// 统一供应商/内置号池模型目录拉取（桌面端与无头服务端共用 SSOT，全量遵循账号级代理隔离、
/// 临期刷新、401 强制自愈重试、`Set-Cookie` 轮换写回与 HTTP 200 业务错误识别）。
pub async fn probe_provider_models(
    _db: &Db,
    secrets: &dyn SecretStore,
    provider_id: Option<&str>,
    base_url: &str,
    api_format: ApiFormat,
    auth_field: AuthField,
    api_key: &str,
) -> CoreResult<Vec<String>> {
    if api_format == ApiFormat::AmazonQuick {
        return Ok(amazon_quick::SEED_MODELS
            .iter()
            .map(|s| (*s).to_string())
            .collect());
    }

    let raw_base = if base_url.trim().is_empty() {
        match api_format {
            ApiFormat::Doubao => doubao::DEFAULT_ORIGIN,
            ApiFormat::Workbuddy => WORKBUDDY_DEFAULT_BASE_URL_CN,
            ApiFormat::Trae => trae::DEFAULT_CN_BASE_URL,
            ApiFormat::Codearts => codearts::DEFAULT_BASE_URL,
            ApiFormat::Loomy => loomy::DEFAULT_BASE_URL,
            ApiFormat::Quwork => quwork::DEFAULT_BASE_URL,
            ApiFormat::Raccoon => raccoon::DEFAULT_BASE_URL,
            ApiFormat::Kimicode => kimicode::DEFAULT_BASE_URL,
            ApiFormat::QwenCode => qwen_code::DEFAULT_BASE_URL,
            ApiFormat::Iflow => iflow::DEFAULT_BASE_URL,
            ApiFormat::BailianCoding => bailian_coding::DEFAULT_BASE_URL_CN,
            ApiFormat::OpencodeZen => opencode_zen::DEFAULT_BASE_URL,
            ApiFormat::Catpaw => catpaw::DEFAULT_BASE_URL,
            ApiFormat::Copilot => copilot::COPILOT_DEFAULT_API_BASE,
            _ => base_url,
        }
    } else {
        base_url
    };
    let base = key_providers::normalize_base_url(raw_base, api_format)?;
    let pid = provider_id.map(str::trim).filter(|s| !s.is_empty());
    let key = if !api_key.trim().is_empty() {
        api_key.trim().to_string()
    } else if let Some(id) = pid {
        key_providers::load_key(secrets, id)?.expose().to_string()
    } else {
        return Err(AppError::invalid("先填 API Key。"));
    };

    let scope = pid
        .map(|id| {
            format!(
                "{}:{id}",
                api_format.builtin_pool_id().unwrap_or("provider")
            )
        })
        .unwrap_or_default();
    let scope_opt = (!scope.is_empty()).then_some(scope.as_str());
    if !scope.is_empty()
        && crate::outbound::strict_proxy_isolation_enabled()
        && !crate::outbound::has_bound_proxy_for_scope(&scope)
        && pid
            .is_none_or(|id| !crate::outbound::has_bound_proxy_for_scope(&format!("provider:{id}")))
    {
        return Err(AppError::invalid(
            "强隔离守卫已拦截：当前账号未绑定独立代理节点，请先在「线路与体检」或账号抽屉为其绑定专属线路",
        ));
    }
    let http = if scope.is_empty() {
        crate::outbound::http_client()
    } else {
        crate::outbound::http_client_for_account(&scope)
    };

    match api_format {
        ApiFormat::Doubao => {
            let ids = doubao::fetch_live_model_catalog_with_origin(&base, &key, scope_opt)
                .await
                .map_err(AppError::upstream)?;
            if ids.is_empty() {
                return Err(AppError::upstream("豆包未返回可用模型列表。"));
            }
            return Ok(ids);
        }
        ApiFormat::Workbuddy => {
            let mut effective_key = key.clone();
            if let Some(id) = pid {
                if workbuddy::WorkBuddyCredentials::parse(&key).has_refresh_token() {
                    if let Ok(Some(fresh)) = workbuddy::refresh_if_due(
                        id,
                        &key,
                        &base,
                        secrets,
                        workbuddy::DEFAULT_REFRESH_MARGIN_SECS,
                    )
                    .await
                    {
                        effective_key = fresh;
                    }
                }
            }
            let ids = workbuddy::fetch_live_model_catalog(&base, &effective_key, scope_opt)
                .await
                .map_err(AppError::upstream)?;
            if ids.is_empty() {
                return Err(AppError::upstream("WorkBuddy 未返回可用模型列表。"));
            }
            return Ok(ids);
        }
        ApiFormat::Trae => {
            let mut effective_key = key.clone();
            if let Ok(creds) = trae::TraeCredentials::parse_with_base_url(&key, &base) {
                let creds = if let Some(scope) = scope_opt {
                    creds.with_pinned_machine_id(scope)
                } else {
                    creds
                };
                if let Ok(fresh) = trae::refresh_token_if_needed(
                    &http,
                    scope_opt.unwrap_or("trae"),
                    creds,
                    Some(&base),
                    false,
                    pid,
                    Some(secrets),
                )
                .await
                {
                    if let Ok(serialized) = serde_json::to_string(&fresh) {
                        effective_key = serialized;
                    }
                }
            }
            let ids = trae::fetch_live_model_catalog(&base, &effective_key, scope_opt)
                .await
                .map_err(AppError::upstream)?;
            if ids.is_empty() {
                return Err(AppError::upstream("Trae 未返回可用模型列表。"));
            }
            return Ok(ids);
        }
        ApiFormat::Catpaw => {
            let creds = catpaw::CatpawCredentials::parse(&key).map_err(AppError::invalid)?;
            let catalog = catpaw::fetch_model_catalog_fresh_with_persist(
                &http,
                &base,
                &creds,
                pid,
                Some(secrets),
                Some(&key),
            )
            .await
            .map_err(|e| AppError::upstream(e.message))?;
            let ids: Vec<String> = catalog.into_iter().map(|(name, _)| name).collect();
            if ids.is_empty() {
                return Err(AppError::upstream("CatPaw 未返回可用模型列表。"));
            }
            return Ok(ids);
        }
        ApiFormat::Codearts => {
            let mut effective_key = key.clone();
            if let Some(id) = pid {
                if let Ok(Some(fresh)) =
                    codearts::refresh_if_due(id, &key, &base, secrets, 600, false).await
                {
                    effective_key = fresh;
                }
            }
            let root = codearts::origin_root(&base);
            let builtin_url = format!("{root}/v1/model/builtin");
            let mut builtin_err: Option<AppError> = None;
            let mut merged_ids: Vec<String> = Vec::new();
            let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

            for attempt in 0..2 {
                let mut req = http.get(&builtin_url).timeout(Duration::from_secs(30));
                for (k, v) in codearts::build_models_headers(&builtin_url, &effective_key) {
                    req = req.header(k, v);
                }
                match req.send().await {
                    Ok(resp) => {
                        let status = resp.status().as_u16();
                        let text = resp.text().await.unwrap_or_default();
                        let classified =
                            codearts::classify_codearts_error("CodeArts", status, &text);
                        let is_auth = classified
                            .as_ref()
                            .map_or(matches!(status, 401 | 403), |e| {
                                e.kind == UpstreamKind::Auth
                            });
                        if is_auth && attempt == 0 {
                            if let Some(id) = pid {
                                if codearts::CodeArtsCredentials::parse(&effective_key)
                                    .can_refresh()
                                {
                                    if let Ok(Some(fresh)) = codearts::refresh_if_due(
                                        id,
                                        &effective_key,
                                        &base,
                                        secrets,
                                        600,
                                        true,
                                    )
                                    .await
                                    {
                                        effective_key = fresh;
                                        continue;
                                    }
                                }
                            }
                        }
                        if let Some(err) = classified {
                            builtin_err = Some(AppError::upstream(err.message));
                            break;
                        }
                        if !(200..300).contains(&status) {
                            builtin_err = Some(probe_upstream_error(status, &text));
                            break;
                        }
                        let ids = serde_json::from_str::<Value>(&text)
                            .map(|v| codearts::parse_builtin_models(&v))
                            .unwrap_or_default();
                        for id in ids {
                            let low = id.to_ascii_lowercase();
                            if seen_ids.insert(low) {
                                merged_ids.push(id);
                            }
                        }
                        break;
                    }
                    Err(e) => {
                        builtin_err =
                            Some(AppError::network(format!("连不上 CodeArts 模型目录：{e}")));
                        break;
                    }
                }
            }

            // 同步拉取并合并华为云开放网关配置端点（/api/v1/gateway/config），而非仅在 builtin 失败时回退
            let mut gw_req = http
                .get(CODEARTS_GATEWAY_CONFIG_URL)
                .timeout(Duration::from_secs(20));
            for (k, v) in
                codearts::build_models_headers(CODEARTS_GATEWAY_CONFIG_URL, &effective_key)
            {
                gw_req = gw_req.header(k, v);
            }
            if let Ok(gw_resp) = gw_req.send().await {
                if gw_resp.status().is_success() {
                    if let Ok(gw_text) = gw_resp.text().await {
                        if let Ok(v) = serde_json::from_str::<Value>(&gw_text) {
                            for id in codearts::parse_gateway_config_models(&v) {
                                let low = id.to_ascii_lowercase();
                                if seen_ids.insert(low) {
                                    merged_ids.push(id);
                                }
                            }
                        }
                    }
                }
            }
            if !merged_ids.is_empty() {
                return Ok(merged_ids);
            }
            return Err(builtin_err.unwrap_or_else(|| {
                AppError::upstream("CodeArts 未返回可用模型列表。")
                    .with_hint("请确认凭证有效后重试，或手动填写模型 ID。")
            }));
        }
        ApiFormat::Raccoon => {
            let url = key_providers::endpoint(&base, api_format, Endpoint::Models);
            let prov_key = scope_opt.unwrap_or("raccoon");
            let mut creds = raccoon::resolve_credentials(&http, prov_key, &key, pid, Some(secrets))
                .await
                .map_err(|e| AppError::upstream(e.message))?;
            for attempt in 0..2 {
                let mut req = http.get(&url).timeout(Duration::from_secs(30));
                for (k, v) in raccoon::build_headers(&creds) {
                    req = req.header(k, v);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| AppError::network(format!("连不上商汤小浣熊模型目录：{e}")))?;
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                let classified = raccoon::classify_raccoon_error("商汤小浣熊", status, &text);
                let is_auth = classified
                    .as_ref()
                    .map_or(matches!(status, 401 | 403), |e| {
                        e.kind == UpstreamKind::Auth
                    });
                if is_auth && attempt == 0 {
                    if let Ok(fresh) = raccoon::resolve_credentials_forced(
                        &http,
                        prov_key,
                        &key,
                        pid,
                        Some(secrets),
                    )
                    .await
                    {
                        creds = fresh;
                        continue;
                    }
                }
                if let Some(err) = classified {
                    return Err(AppError::upstream(err.message));
                }
                if !(200..300).contains(&status) {
                    return Err(probe_upstream_error(status, &text));
                }
                let ids = serde_json::from_str::<Value>(&text)
                    .map(|v| raccoon::parse_model_catalog(&v))
                    .unwrap_or_default();
                if ids.is_empty() {
                    return Err(AppError::upstream("商汤小浣熊未返回可用模型列表。"));
                }
                return Ok(ids);
            }
            return Err(AppError::upstream("商汤小浣熊模型目录拉取失败。"));
        }
        ApiFormat::Kimicode => {
            let url = key_providers::endpoint(&base, api_format, Endpoint::Models);
            let prov_key = scope_opt.unwrap_or("kimicode");
            let (mut access, mut device_id) =
                kimicode::resolve_access_token(&http, &base, prov_key, &key, pid, Some(secrets))
                    .await
                    .map_err(|e| AppError::upstream(e.message))?;
            for attempt in 0..2 {
                let mut req = http.get(&url).timeout(Duration::from_secs(30));
                for (k, v) in kimicode::oauth_and_chat_headers(Some(&access), &device_id) {
                    req = req.header(k, v);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| AppError::network(format!("连不上 Kimi Code 模型目录：{e}")))?;
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                let classified = kimicode::classify_kimicode_error("Kimi Code", status, &text);
                let is_auth = status == 401
                    || classified
                        .as_ref()
                        .is_some_and(|e| e.kind == UpstreamKind::Auth);
                if is_auth && attempt == 0 {
                    if let Ok((fresh_access, fresh_dev)) = kimicode::resolve_access_token_after_401(
                        &http,
                        &base,
                        prov_key,
                        &key,
                        pid,
                        Some(secrets),
                        &access,
                    )
                    .await
                    {
                        access = fresh_access;
                        device_id = fresh_dev;
                        continue;
                    }
                }
                if let Some(err) = classified {
                    return Err(AppError::upstream(err.message));
                }
                if !(200..300).contains(&status) {
                    return Err(probe_upstream_error(status, &text));
                }
                let ids = parse_probe_model_ids(&text);
                if ids.is_empty() {
                    return Err(AppError::upstream("Kimi Code 未返回可用模型列表。"));
                }
                return Ok(ids);
            }
            return Err(AppError::upstream("Kimi Code 模型目录拉取失败。"));
        }
        ApiFormat::QwenCode => {
            let prov_key = scope_opt.unwrap_or("qwen-code");
            let sec_opt = pid.map(|_| secrets);
            let (mut access, mut eff_base) =
                qwen_code::ensure_valid_access_token(&http, &base, prov_key, &key, pid, sec_opt)
                    .await
                    .map_err(|e| AppError::upstream(e.message))?;
            for attempt in 0..2 {
                let mut creds = qwen_code::QwenCodeCredentials::parse(&key);
                creds.access_token = access.clone();
                let url = key_providers::endpoint(&eff_base, api_format, Endpoint::Models);
                let mut req = http.get(&url).timeout(Duration::from_secs(30));
                for (k, v) in qwen_code::request_headers(&creds, prov_key) {
                    req = req.header(k, v);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| AppError::network(format!("连不上 Qwen Code 模型目录：{e}")))?;
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                let classified = qwen_code::classify_qwen_code_error("Qwen Code", status, &text);
                let is_auth = status == 401
                    || classified
                        .as_ref()
                        .is_some_and(|e| e.kind == UpstreamKind::Auth);
                if is_auth && attempt == 0 {
                    if let Ok((fresh_access, fresh_base)) = qwen_code::force_refresh_on_401(
                        &http, &base, prov_key, &key, pid, sec_opt, &access,
                    )
                    .await
                    {
                        access = fresh_access;
                        eff_base = fresh_base;
                        continue;
                    }
                }
                if let Some(err) = classified {
                    return Err(AppError::upstream(err.message));
                }
                if !(200..300).contains(&status) {
                    return Err(probe_upstream_error(status, &text));
                }
                let ids = parse_probe_model_ids(&text);
                if ids.is_empty() {
                    return Ok(qwen_code::DEFAULT_MODELS
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect());
                }
                return Ok(ids);
            }
            return Err(AppError::upstream("Qwen Code 模型目录拉取失败。"));
        }
        ApiFormat::Iflow => {
            let prov_id = pid.unwrap_or("iflow");
            let scope_key = scope_opt.unwrap_or("iflow");
            let sec_opt = pid.map(|_| secrets);
            let mut active_key =
                iflow::ensure_valid_api_key(&http, prov_id, &key, Some(&base), sec_opt)
                    .await
                    .map_err(|e| AppError::upstream(e.message))?;
            for attempt in 0..2 {
                let mut creds = iflow::IflowCredentials::parse(&key);
                creds.api_key = Some(active_key.clone());
                let eff_base = iflow::effective_base_url(&creds, Some(&base));
                let url = key_providers::endpoint(&eff_base, api_format, Endpoint::Models);
                let mut req = http.get(&url).timeout(Duration::from_secs(30));
                for (k, v) in iflow::request_headers(&creds, scope_key) {
                    req = req.header(k, v);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| AppError::network(format!("连不上 iFlow 模型目录：{e}")))?;
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                if status == 401 && attempt == 0 {
                    if let Ok(fresh_key) = iflow::force_refresh_on_401(
                        &http,
                        prov_id,
                        &key,
                        Some(&base),
                        sec_opt,
                        &active_key,
                    )
                    .await
                    {
                        active_key = fresh_key;
                        continue;
                    }
                }
                if !(200..300).contains(&status) {
                    return Err(probe_upstream_error(status, &text));
                }
                let ids = parse_probe_model_ids(&text);
                if ids.is_empty() {
                    return Ok(iflow::DEFAULT_MODELS
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect());
                }
                return Ok(ids);
            }
            return Err(AppError::upstream("iFlow 模型目录拉取失败。"));
        }
        ApiFormat::BailianCoding => {
            let scope_key = scope_opt.unwrap_or("bailian-coding");
            let creds = bailian_coding::BailianCodingCredentials::parse(&key);
            let eff_base = bailian_coding::effective_base_url(&creds, Some(&base));
            let url = key_providers::endpoint(&eff_base, api_format, Endpoint::Models);
            let extra = bailian_coding::request_headers(&creds, scope_key);
            let has_auth = extra
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
            let mut req = http.get(&url).timeout(Duration::from_secs(30));
            for (k, v) in extra {
                req = req.header(k, v);
            }
            if !has_auth {
                req = req.bearer_auth(&key);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| AppError::network(format!("连不上百炼 Coding Plan 模型目录：{e}")))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if !(200..300).contains(&status) {
                return Err(probe_upstream_error(status, &text));
            }
            let ids = parse_probe_model_ids(&text);
            if ids.is_empty() {
                return Ok(bailian_coding::DEFAULT_MODELS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect());
            }
            return Ok(ids);
        }
        ApiFormat::OpencodeZen => {
            let scope_key = scope_opt.unwrap_or("opencode-zen");
            let creds = opencode_zen::OpencodeZenCredentials::parse(&key);
            let eff_base = opencode_zen::effective_base_url(&creds, Some(&base));
            let url = key_providers::endpoint(&eff_base, api_format, Endpoint::Models);
            let extra = opencode_zen::request_headers(&creds, scope_key);
            let has_auth = extra
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
            let mut req = http.get(&url).timeout(Duration::from_secs(30));
            for (k, v) in extra {
                req = req.header(k, v);
            }
            if !has_auth {
                req = req.bearer_auth(&key);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| AppError::network(format!("连不上 OpenCode Zen 模型目录：{e}")))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if !(200..300).contains(&status) {
                return Err(probe_upstream_error(status, &text));
            }
            let ids = parse_probe_model_ids(&text);
            if ids.is_empty() {
                return Ok(opencode_zen::DEFAULT_MODELS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect());
            }
            return Ok(ids);
        }
        ApiFormat::Loomy => {
            let url = key_providers::endpoint(&base, api_format, Endpoint::Models);
            let mut req = http.get(&url).timeout(Duration::from_secs(30));
            for (k, v) in loomy::build_headers(&key) {
                req = req.header(k, v);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| AppError::network(format!("连不上 Loomy 模型目录：{e}")))?;
            let status = resp.status().as_u16();
            let resp_headers = resp.headers().clone();
            let text = resp.text().await.unwrap_or_default();
            if let Some(id) = pid {
                loomy::absorb_loomy_set_cookies(secrets, id, &key, &resp_headers);
            }
            if let Some(err) = loomy::classify_loomy_error("Loomy", status, &text) {
                return Err(AppError::upstream(err.message));
            }
            if !(200..300).contains(&status) {
                return Err(probe_upstream_error(status, &text));
            }
            let ids = serde_json::from_str::<Value>(&text)
                .map(|v| loomy::parse_loomy_models(&v))
                .unwrap_or_default();
            if ids.is_empty() {
                return Err(AppError::upstream("Loomy 未返回可用模型列表。"));
            }
            return Ok(ids);
        }
        ApiFormat::Quwork => {
            let url = key_providers::endpoint(&base, api_format, Endpoint::Models);
            let mut req = http.get(&url).timeout(Duration::from_secs(30));
            for (k, v) in quwork::build_headers(&key) {
                req = req.header(k, v);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| AppError::network(format!("连不上 QuWork 模型目录：{e}")))?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if let Some(err) = quwork::classify_quwork_error("QuWork", status, &text) {
                return Err(AppError::upstream(err.message));
            }
            if !(200..300).contains(&status) {
                return Err(probe_upstream_error(status, &text));
            }
            let ids = parse_probe_model_ids(&text);
            if ids.is_empty() {
                return Err(AppError::upstream("QuWork 未返回可用模型列表。"));
            }
            return Ok(ids);
        }
        _ => {}
    }

    let url = key_providers::endpoint(&base, api_format, Endpoint::Models);
    let resp = match api_format {
        ApiFormat::Copilot => {
            let tok = copilot::resolve_copilot_token(&http, "copilot", &key)
                .await
                .map_err(|e| AppError::upstream(e.message))?;
            let eff_url = if base
                .trim_end_matches('/')
                .eq_ignore_ascii_case(copilot::COPILOT_DEFAULT_API_BASE)
            {
                format!("{}/models", tok.api_base.trim_end_matches('/'))
            } else {
                url.clone()
            };
            let mut req = http.get(&eff_url).timeout(Duration::from_secs(30));
            for (k, v) in copilot::build_chat_headers(&tok.token, false) {
                req = req.header(k, v);
            }
            req.send()
                .await
                .map_err(|e| AppError::network(format!("连不上 GitHub Copilot 模型目录：{e}")))?
        }
        ApiFormat::Anthropic if auth_field == AuthField::ApiKey => http
            .get(&url)
            .timeout(Duration::from_secs(30))
            .header("x-api-key", &key)
            .header("anthropic-version", "2023-06-01")
            .send()
            .await
            .map_err(|e| {
                AppError::network(format!("连不上这个地址：{e}")).with_hint("检查请求地址和网络。")
            })?,
        ApiFormat::Anthropic => http
            .get(&url)
            .timeout(Duration::from_secs(30))
            .header("authorization", format!("Bearer {key}"))
            .header("anthropic-version", "2023-06-01")
            .send()
            .await
            .map_err(|e| {
                AppError::network(format!("连不上这个地址：{e}")).with_hint("检查请求地址和网络。")
            })?,
        _ => http
            .get(&url)
            .timeout(Duration::from_secs(30))
            .header("authorization", format!("Bearer {key}"))
            .send()
            .await
            .map_err(|e| {
                AppError::network(format!("连不上这个地址：{e}")).with_hint("检查请求地址和网络。")
            })?,
    };

    let text = read_probe_response_ok(resp).await?;
    let ids = parse_probe_model_ids(&text);
    if ids.is_empty() {
        return Err(AppError::upstream("这个地址没有返回模型列表。")
            .with_hint("有的中转不开放 /models，模型 id 照它文档手动填就行。"));
    }
    Ok(ids)
}

/// 在线同步指定供应商 / 号池账号的模型列表并持久化至 SQLite `key_providers.models_json`。
pub async fn sync_provider_models(
    db: &Db,
    secrets: &Arc<dyn SecretStore>,
    provider_id: &str,
) -> CoreResult<SyncProviderModelsOutcome> {
    let provider = key_providers::get(db, provider_id)?;
    let old_set: std::collections::HashSet<String> = provider
        .models
        .iter()
        .map(|m| m.to_ascii_lowercase())
        .collect();

    if provider.api_format == ApiFormat::AmazonQuick {
        let seed_list: Vec<String> = amazon_quick::SEED_MODELS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let merged = merge_synced_models(provider.api_format, &provider.models, seed_list);
        let added = merged
            .iter()
            .filter(|m| !old_set.contains(&m.to_ascii_lowercase()))
            .count();
        let updated = key_providers::update_models(db, &provider.id, merged)?;
        return Ok(SyncProviderModelsOutcome {
            total: updated.models.len(),
            added,
            provider: updated,
            source: "seed".to_string(),
        });
    }

    let live = probe_provider_models(
        db,
        secrets.as_ref(),
        Some(&provider.id),
        &provider.base_url,
        provider.api_format,
        provider.auth_field,
        "",
    )
    .await?;

    let merged = merge_synced_models(provider.api_format, &provider.models, live);
    if merged.is_empty() {
        return Err(AppError::upstream("上游返回了空的模型列表，已保留原目录。"));
    }
    let added = merged
        .iter()
        .filter(|m| !old_set.contains(&m.to_ascii_lowercase()))
        .count();
    let updated = key_providers::update_models(db, &provider.id, merged)?;
    Ok(SyncProviderModelsOutcome {
        total: updated.models.len(),
        added,
        provider: updated,
        source: "live".to_string(),
    })
}

/// 统一供应商/内置号池实时探活（返回 `(reply_text, model, duration_ms)`）：
/// - 严格校验强隔离守卫并通过 `http_client_for_account` 走账号隔离代理；
/// - 所有 15 条内置号池（WorkBuddy / 豆包 / Copilot / Loomy / QuWork / 小浣熊 / Kimi Code / CodeArts / Trae / CatPaw / Amazon Quick / Qwen Code / iFlow / 百炼 Coding Plan / OpenCode Zen）
///   统一经由真实网关 `wire::execute` 探活，自动覆盖 `doubao::completion_url`、单飞刷新、原生协议与 `Set-Cookie` 吸收。
pub async fn ping_provider_live(
    _db: &Db,
    secrets: &Arc<dyn SecretStore>,
    provider: &KeyProvider,
    model: Option<&str>,
) -> CoreResult<(String, String, u64)> {
    let model = model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if provider.api_format == ApiFormat::Doubao {
                provider
                    .models
                    .iter()
                    .find(|m| !is_legacy_doubao_model(m))
                    .cloned()
                    .or_else(|| Some("doubao-2.1-pro".to_string()))
            } else {
                provider.models.first().cloned()
            }
        })
        .ok_or_else(|| AppError::invalid("这家还没有模型。"))?;
    let secret = key_providers::load_key(secrets.as_ref(), &provider.id)?;
    let scope_prefix = provider.api_format.builtin_pool_id().unwrap_or("provider");
    let scope = format!("{scope_prefix}:{}", provider.id);
    if crate::outbound::strict_proxy_isolation_enabled()
        && !crate::outbound::has_bound_proxy_for_scope(&scope)
        && !crate::outbound::has_bound_proxy_for_scope(&format!("provider:{}", provider.id))
    {
        return Err(AppError::invalid(format!(
            "强隔离守卫已拦截：「{}」未绑定独立代理节点，请先在「线路与体检」或账号抽屉为其绑定专属线路",
            provider.name
        )));
    }

    let started = Instant::now();
    if provider.api_format.builtin_pool_id().is_some() {
        let upstream_model = match provider.api_format {
            ApiFormat::Workbuddy => workbuddy::rewrite_legacy_model(&model).to_string(),
            ApiFormat::Copilot => copilot::normalize_copilot_model(&model),
            ApiFormat::Kimicode => kimicode::normalize_upstream_model(&model),
            _ => model.clone(),
        };
        let target = wire::Target {
            name: provider.name.clone(),
            provider_id: Some(provider.id.clone()),
            secrets: Some(secrets.clone()),
            scope_key: Some(scope),
            base_url: provider.base_url.clone(),
            api_key: secret.expose().to_string(),
            format: provider.api_format,
            auth: provider.auth_field,
            upstream_model,
            extra_headers: Vec::new(),
            claude_oauth: None,
        };
        let req = ChatRequest {
            model: model.clone(),
            messages: vec![Message::text(Role::User, "Reply with exactly: pong")],
            tools: Vec::new(),
            tool_choice: ToolChoice::Auto,
            sampling: Sampling {
                max_output_tokens: Some(64),
                ..Default::default()
            },
            conversation_id: None,
            raw_responses: None,
            client_headers: HashMap::new(),
            raw_inbound: None,
        };
        let mut streamed = String::new();
        let mut sink = |d: Delta| {
            if let Delta::Text(t) = d {
                streamed.push_str(&t);
            }
        };
        let done = wire::execute(&target, &req, &mut sink)
            .await
            .map_err(|e| AppError::upstream(e.message))?;
        let duration_ms = started.elapsed().as_millis() as u64;
        let reply = if !done.text.trim().is_empty() {
            done.text
        } else if !streamed.trim().is_empty() {
            streamed
        } else {
            "（上游连通，未返回正文）".into()
        };
        return Ok((reply.chars().take(2000).collect(), model, duration_ms));
    }

    let url = key_providers::endpoint(&provider.base_url, provider.api_format, Endpoint::Chat);
    let body = match provider.api_format {
        ApiFormat::Anthropic => serde_json::json!({
            "model": model,
            "max_tokens": 32,
            "messages": [{ "role": "user", "content": "Reply with exactly: pong" }],
        }),
        ApiFormat::OpenaiResponses => serde_json::json!({
            "model": model,
            "input": "Reply with exactly: pong",
            "max_output_tokens": 32,
        }),
        _ => serde_json::json!({
            "model": model,
            "max_tokens": 32,
            "messages": [{ "role": "user", "content": "Reply with exactly: pong" }],
        }),
    };
    let http = crate::outbound::http_client_for_account(&scope);
    let req = http.post(&url).timeout(Duration::from_secs(40)).json(&body);
    let req = match (provider.api_format, provider.auth_field) {
        (ApiFormat::Anthropic, AuthField::ApiKey) => req
            .header("x-api-key", secret.expose())
            .header("anthropic-version", "2023-06-01"),
        (ApiFormat::Anthropic, AuthField::AuthToken) => req
            .header("authorization", format!("Bearer {}", secret.expose()))
            .header("anthropic-version", "2023-06-01"),
        _ => req.header("authorization", format!("Bearer {}", secret.expose())),
    };
    let resp = req.send().await.map_err(|e| {
        AppError::network(format!("连不上这个地址：{e}")).with_hint("检查请求地址和网络。")
    })?;
    let text = read_probe_response_ok(resp).await?;
    let duration_ms = started.elapsed().as_millis() as u64;
    let reply = extract_probe_text(provider.api_format, &text)
        .unwrap_or_else(|| "（上游没有返回文本）".into());
    Ok((reply.chars().take(2000).collect(), model, duration_ms))
}

async fn read_probe_response_ok(resp: reqwest::Response) -> CoreResult<String> {
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| AppError::network(format!("读响应失败：{e}")))?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err(AppError::upstream("上游的响应太大了。"));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if !status.is_success() {
        return Err(probe_upstream_error(status.as_u16(), &text));
    }
    Ok(text)
}

fn probe_upstream_error(status: u16, body: &str) -> AppError {
    let detail = if let Ok(v) = serde_json::from_str::<Value>(body) {
        v.get("error")
            .and_then(|e| {
                e.get("message")
                    .or_else(|| e.get("msg"))
                    .and_then(Value::as_str)
                    .or_else(|| e.as_str())
            })
            .or_else(|| v.get("message").and_then(Value::as_str))
            .map(str::to_string)
    } else {
        None
    };
    let detail = detail.unwrap_or_else(|| {
        body.chars()
            .filter(|c| !c.is_control())
            .take(180)
            .collect::<String>()
    });
    let message = if detail.is_empty() {
        format!("上游返回 {status}")
    } else {
        format!("上游 {status}：{detail}")
    };
    let err = AppError::upstream(message);
    match status {
        401 | 403 => {
            err.with_hint("核对 API Key；Anthropic 格式再看认证字段是 Bearer 还是 x-api-key。")
        }
        404 => err.with_hint("核对请求地址和 API 格式；OpenAI 格式的地址一般要带 /v1。"),
        _ => err,
    }
}

fn parse_probe_model_ids(body: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let Some(arr) = v
        .get("data")
        .or_else(|| v.get("models"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| item.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(id) = id {
            if !out.iter().any(|e: &String| e == id) {
                out.push(id.to_string());
            }
        }
        if out.len() >= key_providers::MAX_MODELS {
            break;
        }
    }
    out
}

fn extract_probe_text(format: ApiFormat, body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    match format {
        ApiFormat::Anthropic => v.get("content").and_then(Value::as_array).and_then(|arr| {
            arr.iter()
                .find_map(|part| part.get("text").and_then(Value::as_str).map(str::to_string))
        }),
        ApiFormat::OpenaiResponses => v
            .get("output_text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                v.get("output").and_then(Value::as_array).and_then(|items| {
                    items.iter().find_map(|i| {
                        i.pointer("/content/0/text")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                })
            }),
        _ => v
            .pointer("/choices/0/message/content")
            .and_then(|val| match val {
                Value::String(s) => Some(s.clone()),
                Value::Array(parts) => parts
                    .iter()
                    .find_map(|p| p.get("text").and_then(Value::as_str).map(str::to_string)),
                _ => None,
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalized::Usage;
    use aetherhub_store::key_providers::{ApiFormat, AuthField, KeyProviderInput};
    use aetherhub_store::SqliteSecrets;

    fn setup(providers: &[(&str, &[&str])]) -> (Arc<Db>, ProviderLane) {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        for (name, models) in providers {
            key_providers::save(
                &db,
                secrets.as_ref(),
                KeyProviderInput {
                    id: None,
                    name: (*name).into(),
                    website: None,
                    base_url: "https://x.example/v1".into(),
                    api_format: ApiFormat::OpenaiChat,
                    auth_field: AuthField::AuthToken,
                    models: models.iter().map(|m| m.to_string()).collect(),
                    enabled: None,
                    api_key: Some(format!("sk-{name}-0000")),
                },
            )
            .unwrap();
            // created_at 精度到秒：同一秒里建的几家按名字排，测试里名字就按想要的顺序起。
        }
        let lane = ProviderLane::new(db.clone(), secrets);
        (db, lane)
    }

    fn err(kind: UpstreamKind) -> UpstreamError {
        UpstreamError::new(kind, 500, "boom")
    }

    #[tokio::test]
    async fn picks_a_provider_that_declares_the_model() {
        let (_db, lane) = setup(&[("a-one", &["m1"]), ("b-two", &["m2"])]);
        assert_eq!(lane.acquire("m2").await.unwrap().label, "b-two");
        assert_eq!(lane.acquire("provider/M2").await.unwrap().label, "b-two");
        let e = lane.acquire("nope").await.unwrap_err();
        assert_eq!(e.kind, UpstreamKind::ModelUnsupported);
        assert_eq!(
            lane.acquire("m1[1m]").await.unwrap().access_token,
            "sk-a-one-0000"
        );
    }

    #[tokio::test]
    async fn fails_over_and_sticks_to_what_worked() {
        let (_db, lane) = setup(&[("a-one", &["m"]), ("b-two", &["m"])]);
        let first = lane.acquire("m").await.unwrap();
        assert_eq!(first.label, "a-one");
        lane.report(&first, "m", Outcome::Err(&err(UpstreamKind::Quota)));
        let second = lane.acquire("m").await.unwrap();
        assert_eq!(second.label, "b-two");
        lane.report(&second, "m", Outcome::Ok(&Usage::default()));
        // a-one 停着、b-two 粘住。
        assert_eq!(lane.acquire("m").await.unwrap().label, "b-two");
        let snap = lane.snapshot();
        assert_eq!(snap.current.as_deref(), Some("b-two"));
        assert!(matches!(
            snap.candidates[0].state,
            CandidateState::Exhausted { .. }
        ));
        assert!(matches!(snap.candidates[1].state, CandidateState::Current));
        lane.reset();
        assert!(matches!(
            lane.snapshot().candidates[0].state,
            CandidateState::Ready
        ));
    }

    #[tokio::test]
    async fn a_rate_limit_only_cools_that_model() {
        let (_db, lane) = setup(&[("a-one", &["m", "n"])]);
        let c = lane.acquire("m").await.unwrap();
        lane.report(&c, "m", Outcome::Err(&err(UpstreamKind::RateLimit)));
        let e = lane.acquire("m").await.unwrap_err();
        assert_eq!(e.status, 429);
        assert!(e.message.contains("a-one"));
        assert_eq!(lane.acquire("n").await.unwrap().label, "a-one");
        // 请求本身的问题不罚供应商。
        let c = lane.acquire("n").await.unwrap();
        lane.report(&c, "n", Outcome::Err(&err(UpstreamKind::BadRequest)));
        assert!(lane.acquire("n").await.is_ok());
    }

    #[tokio::test]
    async fn disabled_providers_are_skipped_and_listed_as_available() {
        let (db, lane) = setup(&[("a-one", &["m"]), ("b-two", &["m"])]);
        let a = key_providers::find_by_name(&db, "a-one").unwrap().unwrap();
        key_providers::set_enabled(&db, &a.id, false).unwrap();
        assert_eq!(lane.acquire("m").await.unwrap().label, "b-two");
        let snap = lane.snapshot();
        assert_eq!(snap.candidates.len(), 1);
        assert_eq!(snap.available[0].label, "a-one");
        let gate = ProviderGate {
            db: db.clone(),
            members: None,
            format_filter: None,
        };
        assert!(gate.claims_bare("M"));
        assert!(!gate.claims_bare("other"));
        assert_eq!(gate.models(Capability::Chat), vec!["m".to_string()]);
    }

    #[tokio::test]
    async fn a_provider_channel_only_dispatches_its_members_and_strips_its_own_prefix() {
        use crate::lane::Member;
        let (db, _) = setup(&[("a-one", &["m"]), ("b-two", &["m", "n"])]);
        let b = key_providers::find_by_name(&db, "b-two").unwrap().unwrap();
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let members = Arc::new(ChannelMembers::new(vec![
            Member {
                id: b.id.clone(),
                label: "b-two".into(),
            },
            Member {
                id: "deleted".into(),
                label: "Gone".into(),
            },
        ]));
        let lane = Arc::new(ProviderLane::bound(db.clone(), secrets, members.clone()));
        lane.set_prefixes(crate::channel::intern_prefixes(&["team-a/".to_string()]));
        assert_eq!(lane.acquire("team-a/m").await.unwrap().label, "b-two");
        assert_eq!(
            lane.acquire("m").await.unwrap().label,
            "b-two",
            "a-one 不在这条通道里"
        );
        let snap = lane.snapshot();
        assert_eq!(snap.candidates.len(), 1);
        assert_eq!(snap.available[0].label, "a-one");
        assert_eq!(snap.missing, vec!["gone".to_string()]);

        let ch = provider_channel(lane.clone(), db.clone());
        assert!(ch.gate.claims_bare("n"));
        members.replace(vec![]);
        assert!(!ch.gate.ready(), "门禁和号队看同一份成员");
        let e = lane.acquire("m").await.unwrap_err();
        assert!(e.message.contains("还没有供应商"), "{}", e.message);
    }

    #[test]
    fn anthropic_provider_attaches_1m_context_beta_when_model_requests_1m() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let p_anth = key_providers::save(
            &db,
            secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "Anth".into(),
                website: None,
                base_url: "https://api.anthropic.com".into(),
                api_format: ApiFormat::Anthropic,
                auth_field: AuthField::ApiKey,
                models: vec!["claude-sonnet-4-6".into()],
                enabled: None,
                api_key: Some("sk-ant".into()),
            },
        )
        .unwrap();
        let cred = Credential {
            label: "anth".into(),
            access_token: "sk-ant".into(),
            identity: DeviceIdentity::derived("anth"),
        };
        let req_1m = ChatRequest {
            model: "provider/claude-sonnet-4-6[1m]".into(),
            ..ChatRequest::default()
        };
        let target = build_provider_target(p_anth, &cred, &req_1m, Some(secrets));
        assert_eq!(target.upstream_model, "claude-sonnet-4-6");
        assert!(target.provider_id.is_some());
        assert!(target.secrets.is_some());
        assert_eq!(
            target.extra_headers,
            vec![("anthropic-beta".into(), "context-1m-2025-08-07".into())]
        );
    }

    #[tokio::test]
    async fn workbuddy_lane_skips_expired_jwt_and_filters_snapshot_by_format() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let expired_jwt = format!(
            "hdr.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"uid":"u1","exp":1000}"#)
        );
        let valid_jwt = format!(
            "hdr.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"uid":"u2","exp":4102444800}"#)
        );
        let lines = format!("wb-expired----{expired_jwt}\nwb-valid----{valid_jwt}");
        let res = batch_import_workbuddy(&db, secrets.as_ref(), &lines, None, None);
        assert_eq!(res.imported, 2);

        // 另存一条豆包号验证 snapshot 严格按 format_filter 隔离
        let db_res = batch_import_doubao(&db, secrets.as_ref(), "db-1----sessionid=a; b=c", None);
        assert_eq!(db_res.imported, 1);

        let wb_lane = ProviderLane::with_format(
            db.clone(),
            secrets.clone(),
            ApiFormat::Workbuddy,
            WORKBUDDY_PREFIXES,
        );
        let snap = wb_lane.snapshot();
        assert_eq!(snap.candidates.len(), 2);
        assert!(snap.candidates.iter().all(|c| c.label.starts_with("wb-")));

        // 取号时自动跳过过期 JWT 的 wb-expired，成功拿到 wb-valid（绝不瘫痪整池）
        let cred = wb_lane.acquire("workbuddy/hy3").await.unwrap();
        assert_eq!(cred.label, "wb-valid");
    }

    #[test]
    fn batch_import_supports_new_free_and_cheap_presets() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        for preset in [
            "gemini",
            "nvidia",
            "groq",
            "modelscope",
            "minimax",
            "xai",
            "cerebras",
            "mistral",
            "infini",
            "stepfun",
            "together",
            "fireworks",
            "perplexity",
            "hunyuan",
            "lmstudio",
            "ollama",
            "ark-coding",
            "ark-coding-anthropic",
        ] {
            let res = batch_import_preset_provider(
                &db,
                secrets.as_ref(),
                preset,
                &format!("sk-test-{preset}-123456"),
                None,
            );
            assert_eq!(
                res.imported, 1,
                "preset {preset} should import: {:?}",
                res.errors
            );
        }
    }

    #[test]
    fn merge_cookie_header_and_absorb_persist_set_cookies_work() {
        let existing = "Cookie: sessionid=old_sid; ttwid=keep_me";
        // 无变化返回 None
        assert_eq!(
            merge_cookie_header(existing, &["sessionid=old_sid; Path=/".into()]),
            None
        );
        // 忽略空值 / deleted / Max-Age=0 删除指令
        assert_eq!(
            merge_cookie_header(
                existing,
                &[
                    "sessionid=; Path=/; Max-Age=0".into(),
                    "ttwid=deleted; Path=/".into(),
                    "sid_guard=foo; Max-Age=0".into(),
                ]
            ),
            None
        );
        // 合并更新与新增
        let merged = merge_cookie_header(
            existing,
            &[
                "sessionid=new_sid; Path=/; HttpOnly".into(),
                "sid_tt=fresh_tt; Domain=.doubao.com".into(),
            ],
        )
        .expect("should produce merged cookie");
        assert_eq!(merged, "sessionid=new_sid; ttwid=keep_me; sid_tt=fresh_tt");

        // 写回 SQLite 验证
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let saved = key_providers::save(
            &db,
            secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "db-cookie-test".into(),
                website: None,
                base_url: doubao::DEFAULT_ORIGIN.into(),
                api_format: ApiFormat::Doubao,
                auth_field: AuthField::AuthToken,
                models: vec!["doubao-seed-2.0-pro".into()],
                enabled: Some(true),
                api_key: Some("sessionid=s1; ttwid=t1".into()),
            },
        )
        .unwrap();

        let mut hdrs = reqwest::header::HeaderMap::new();
        hdrs.append(
            reqwest::header::SET_COOKIE,
            "sessionid=s2; Path=/; HttpOnly".parse().unwrap(),
        );
        hdrs.append(
            reqwest::header::SET_COOKIE,
            "ttwid=deleted; Max-Age=0".parse().unwrap(),
        );
        assert!(absorb_and_persist_set_cookies(
            secrets.as_ref(),
            &saved.id,
            "sessionid=s1; ttwid=t1",
            &hdrs,
        ));
        let stored = key_providers::load_key(secrets.as_ref(), &saved.id).unwrap();
        assert_eq!(stored.expose(), "sessionid=s2; ttwid=t1");
        // 相同 Set-Cookie 再次吸收不重复写回
        assert!(!absorb_and_persist_set_cookies(
            secrets.as_ref(),
            &saved.id,
            stored.expose(),
            &hdrs,
        ));
    }

    #[test]
    fn batch_import_workbuddy_preserves_refresh_token_json() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let valid_jwt = format!(
            "hdr.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"uid":"u_wb","exp":4102444800}"#)
        );
        let input = serde_json::json!({
            "name": "wb-with-rt",
            "accessToken": valid_jwt,
            "refreshToken": "rt_secret_999",
            "uid": "u_wb",
            "deviceId": "dev_wb_01",
            "realm": "cn"
        })
        .to_string();
        let res = batch_import_workbuddy(&db, secrets.as_ref(), &input, None, None);
        assert_eq!(res.imported, 1, "{:?}", res.errors);
        let p = key_providers::find_by_name(&db, "wb-with-rt")
            .unwrap()
            .unwrap();
        let stored = key_providers::load_key(secrets.as_ref(), &p.id).unwrap();
        let parsed = workbuddy::WorkBuddyCredentials::parse(stored.expose());
        assert_eq!(parsed.access_token, valid_jwt);
        assert_eq!(parsed.refresh_token.as_deref(), Some("rt_secret_999"));
        assert_eq!(parsed.uid.as_deref(), Some("u_wb"));
        assert_eq!(parsed.device_id.as_deref(), Some("dev_wb_01"));
        assert_eq!(parsed.realm.as_deref(), Some("cn"));
        assert_eq!(parsed.expires_at, Some(4102444800));
    }

    #[tokio::test]
    async fn rate_limit_honors_raccoon_long_whole_account_cooldown_and_codearts_30s_backoff() {
        let (_db, lane) = setup(&[("a-one", &["m", "n"]), ("b-two", &["m", "n"])]);

        // 1. 商汤小浣熊 200109（3.5h 风险冷却 >= 1800s）-> 整号进入 st.down，同号另一模型 n 也不可用
        let c1 = lane.acquire("m").await.unwrap();
        assert_eq!(c1.label, "a-one");
        let now_ms = crate::media::now_ms();
        let raccoon_err = UpstreamError::new(UpstreamKind::RateLimit, 429, "raccoon 200109 risk")
            .with_reset_at_ms(now_ms + 3 * 3600 * 1000 + 1800 * 1000);
        lane.report(&c1, "m", Outcome::Err(&raccoon_err));

        let snap = lane.snapshot();
        match &snap.candidates[0].state {
            CandidateState::Exhausted { retry_in_secs, .. } => {
                assert!(
                    *retry_in_secs >= 12_500 && *retry_in_secs <= 12_700,
                    "expected ~3.5h whole-account hold, got {retry_in_secs}s"
                );
            }
            other => panic!("expected whole-account Exhausted for Raccoon 200109, got {other:?}"),
        }
        // 同号另一模型 n 自动切去 b-two，绝不回打风控中的 a-one
        assert_eq!(lane.acquire("n").await.unwrap().label, "b-two");

        // 2. 华为云 CodeArts TM.00001041（30s 软退避 < 1800s）-> 仅单模型按 ~30s 冷却，不拉黑整号
        let c2 = lane.acquire("m").await.unwrap();
        assert_eq!(c2.label, "b-two");
        let codearts_err = UpstreamError::new(UpstreamKind::RateLimit, 429, "TM.00001041")
            .with_reset_at_ms(crate::media::now_ms() + 30 * 1000);
        lane.report(&c2, "m", Outcome::Err(&codearts_err));

        let snap2 = lane.snapshot();
        match &snap2.candidates[1].state {
            CandidateState::Cooled { models, secs_left } => {
                assert_eq!(models, &vec!["m".to_string()]);
                assert!(
                    *secs_left >= 25 && *secs_left <= 31,
                    "expected ~30s model-only backoff (not 60s), got {secs_left}s"
                );
            }
            other => panic!("expected model-only Cooled for CodeArts 30s backoff, got {other:?}"),
        }
        // 另一模型 n 在 b-two 上仍可正常服务
        assert_eq!(lane.acquire("n").await.unwrap().label, "b-two");
    }

    #[test]
    fn next_unused_pool_name_avoids_collisions_after_deleting_first() {
        let mk = |id: &str, name: &str| KeyProvider {
            id: id.into(),
            name: name.into(),
            website: None,
            base_url: "https://example.com".into(),
            api_format: ApiFormat::Trae,
            auth_field: AuthField::AuthToken,
            models: vec![],
            enabled: true,
            key_tail: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        // 已有 Trae-1 和 Trae-2 -> 下一个应为 Trae-3
        let two = vec![mk("1", "Trae-1"), mk("2", "Trae-2")];
        assert_eq!(next_unused_pool_name(&two, "Trae"), "Trae-3");

        // 删除 Trae-1 后只剩 Trae-2 -> 绝不能用 count+1=2 撞名 Trae-2，应复用空闲槽 Trae-1
        let after_delete_first = vec![mk("2", "Trae-2")];
        let picked = next_unused_pool_name(&after_delete_first, "Trae");
        assert_eq!(picked, "Trae-1");
        assert_ne!(picked, "Trae-2");

        // 连续分配两条（Trae-2, Trae-3 已存在）-> 先填 Trae-1，再跳到 Trae-4
        let mut used: std::collections::HashSet<String> =
            ["trae-2".into(), "trae-3".into()].into_iter().collect();
        assert_eq!(next_unused_name_in(&mut used, "Trae"), "Trae-1");
        assert_eq!(next_unused_name_in(&mut used, "Trae"), "Trae-4");
    }

    #[tokio::test]
    async fn builtin_pool_lane_falls_back_to_enabled_accounts_and_gate_unions_seeds() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        // 模拟老库中停留在旧版火山方舟 14 模型名的豆包号
        key_providers::save(
            &db,
            secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "Doubao-Legacy".into(),
                website: Some(doubao::DEFAULT_ORIGIN.into()),
                base_url: doubao::DEFAULT_ORIGIN.into(),
                api_format: ApiFormat::Doubao,
                auth_field: AuthField::AuthToken,
                models: vec!["doubao-seed-2.0-pro".into(), "deepseek-v3.2".into()],
                enabled: Some(true),
                api_key: Some("sessionid=old_db_sid".into()),
            },
        )
        .unwrap();

        let gate = ProviderGate {
            db: db.clone(),
            members: None,
            format_filter: Some(ApiFormat::Doubao),
        };
        let models = gate.models(Capability::Chat);
        assert!(models.iter().any(|m| m == "kimi-k3.1-pro"));
        assert!(models.iter().any(|m| m == "deepseek-v4.1-flash"));
        assert!(gate.owns(Capability::Chat, "kimi-k3.1-pro"));

        // 内置同构号池即使 DB 未包含新模型也放行，不硬 404
        let lane = ProviderLane::with_format(
            db.clone(),
            secrets.clone(),
            ApiFormat::Doubao,
            DOUBAO_PREFIXES,
        );
        assert_eq!(
            lane.acquire("doubao/kimi-k3.1-pro").await.unwrap().label,
            "Doubao-Legacy"
        );
        assert_eq!(
            lane.acquire("doubao/brand-new-upstream-model")
                .await
                .unwrap()
                .label,
            "Doubao-Legacy"
        );

        // WorkBuddy Gate 支持 hy3 / hy4-preview-f 重写与 CN/INTL 种子并集
        key_providers::save(
            &db,
            secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "WB-Intl".into(),
                website: Some("https://www.workbuddy.ai".into()),
                base_url: WORKBUDDY_DEFAULT_BASE_URL_INTL.into(),
                api_format: ApiFormat::Workbuddy,
                auth_field: AuthField::AuthToken,
                models: vec!["hy4flash-free".into()],
                enabled: Some(true),
                api_key: Some("wb_tok_intl".into()),
            },
        )
        .unwrap();
        let wb_gate = ProviderGate {
            db: db.clone(),
            members: None,
            format_filter: Some(ApiFormat::Workbuddy),
        };
        assert!(wb_gate.owns(Capability::Chat, "hy3"));
        assert!(wb_gate.owns(Capability::Chat, "hy4-preview-f"));
        let wb_models = wb_gate.models(Capability::Chat);
        assert!(wb_models.iter().any(|m| m == "gpt-6.2-astra"));
    }

    #[test]
    fn batch_import_workbuddy_supports_numeric_uid_and_intl_realm_seeds() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let valid_jwt = format!(
            "hdr.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"uid":123456,"exp":4102444800}"#)
        );
        let input = serde_json::json!({
            "name": "wb-num-uid",
            "accessToken": valid_jwt,
            "uid": 987654321u64,
            "realm": "intl"
        })
        .to_string();
        let res = batch_import_workbuddy(&db, secrets.as_ref(), &input, None, None);
        assert_eq!(res.imported, 1, "{:?}", res.errors);
        let p = key_providers::find_by_name(&db, "wb-num-uid")
            .unwrap()
            .unwrap();
        assert_eq!(p.base_url, WORKBUDDY_DEFAULT_BASE_URL_INTL);
        assert!(p.models.iter().any(|m| m == "gpt-6.2-astra"));
        let stored = key_providers::load_key(secrets.as_ref(), &p.id).unwrap();
        let parsed = workbuddy::WorkBuddyCredentials::parse(stored.expose());
        assert_eq!(parsed.uid.as_deref(), Some("987654321"));
    }

    #[tokio::test]
    async fn sync_provider_models_replaces_legacy_doubao_and_seeds_amazon_quick() {
        let merged = merge_synced_models(
            ApiFormat::Doubao,
            &[
                "doubao-seed-2.0-pro".into(),
                "doubao-1.5-pro-32k".into(),
                "deepseek-v3.2".into(),
                "my-custom-bot".into(),
            ],
            vec!["doubao-2.1-pro".into(), "kimi-k3.1-pro".into()],
        );
        assert_eq!(
            merged,
            vec!["doubao-2.1-pro", "kimi-k3.1-pro", "my-custom-bot"]
        );

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let aq = key_providers::save(
            &db,
            secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "AQ-1".into(),
                website: Some(amazon_quick::WEBSITE.into()),
                base_url: amazon_quick::DEFAULT_BASE_URL.into(),
                api_format: ApiFormat::AmazonQuick,
                auth_field: AuthField::AuthToken,
                models: vec!["quick-balanced".into()],
                enabled: Some(true),
                api_key: Some("aq_tok".into()),
            },
        )
        .unwrap();
        let out = sync_provider_models(&db, &secrets, &aq.id).await.unwrap();
        assert_eq!(out.source, "seed");
        assert_eq!(out.total, amazon_quick::SEED_MODELS.len());
        assert_eq!(out.added, amazon_quick::SEED_MODELS.len() - 1);
    }

    #[test]
    fn batch_import_disambiguates_duplicate_custom_names_against_db_and_same_batch() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));

        // Seed an existing provider named "TeamKey" in DB
        key_providers::save(
            &db,
            secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "TeamKey".into(),
                website: Some("https://github.com/features/copilot".into()),
                base_url: copilot::COPILOT_DEFAULT_API_BASE.into(),
                api_format: ApiFormat::Copilot,
                auth_field: AuthField::AuthToken,
                api_key: Some("ghu_existing_001".into()),
                models: vec!["gpt-4.1".into()],
                enabled: Some(true),
            },
        )
        .unwrap();

        // Paste two lines with the exact same colliding custom label "TeamKey"
        let lines = "TeamKey----ghu_new_002\nTeamKey----ghu_new_003";
        let res = batch_import_copilot(&db, secrets.as_ref(), lines, None);
        assert_eq!(res.imported, 2, "errors: {:?}", res.errors);
        assert!(res.errors.is_empty());

        let mut names: Vec<String> = key_providers::list(&db)
            .unwrap()
            .into_iter()
            .map(|p| p.name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["TeamKey", "TeamKey-2", "TeamKey-3"]);
    }

    #[test]
    fn merge_cookie_handles_json_wrapped_and_absorbs_x_ms_token() {
        // JSON object wrapper preserved cleanly without corruption
        let wrapped = r#"{"cookie":"sessionid=s1; ttwid=t1","label":"acc1"}"#;
        let merged = merge_cookie_header(wrapped, &["msToken=ms_new_123".into()]).unwrap();
        let parsed: Value = serde_json::from_str(&merged).expect("must remain valid JSON");
        assert_eq!(parsed["label"], "acc1");
        assert!(parsed["cookie"].as_str().unwrap().contains("sessionid=s1"));
        assert!(parsed["cookie"]
            .as_str()
            .unwrap()
            .contains("msToken=ms_new_123"));

        // absorb_and_persist_set_cookies absorbs x-ms-token header into msToken cookie
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let saved = key_providers::save(
            &db,
            secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "Doubao-MsTok".into(),
                website: Some(doubao::DEFAULT_ORIGIN.into()),
                base_url: doubao::DEFAULT_ORIGIN.into(),
                api_format: ApiFormat::Doubao,
                auth_field: AuthField::AuthToken,
                api_key: Some("sessionid=s_abc".into()),
                models: vec!["doubao-2.1-pro".into()],
                enabled: Some(true),
            },
        )
        .unwrap();
        let mut hdrs = reqwest::header::HeaderMap::new();
        hdrs.insert("x-ms-token", "rotated_ms_tok_99".parse().unwrap());
        assert!(absorb_and_persist_set_cookies(
            secrets.as_ref(),
            &saved.id,
            "sessionid=s_abc",
            &hdrs,
        ));
        let stored = key_providers::load_key(secrets.as_ref(), &saved.id).unwrap();
        assert!(stored.expose().contains("msToken=rotated_ms_tok_99"));
        assert!(stored.expose().contains("sessionid=s_abc"));
    }

    #[test]
    fn batch_import_workbuddy_supports_client_surface_and_codebuddy_ai_realm() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        use base64::Engine;

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let valid_jwt = format!(
            "hdr.{}.sig",
            URL_SAFE_NO_PAD.encode(r#"{"uid":"u_cb","exp":4102444800}"#)
        );
        let input = serde_json::json!({
            "name": "wb-cb-ai",
            "accessToken": valid_jwt,
            "uid": "u_cb",
            "realm": "codebuddy.ai",
            "clientSurface": "codebuddy-ide"
        })
        .to_string();
        let res = batch_import_workbuddy(&db, secrets.as_ref(), &input, None, None);
        assert_eq!(res.imported, 1, "{:?}", res.errors);
        let p = key_providers::find_by_name(&db, "wb-cb-ai")
            .unwrap()
            .unwrap();
        assert_eq!(p.base_url, WORKBUDDY_DEFAULT_BASE_URL_INTL);
        let stored = key_providers::load_key(secrets.as_ref(), &p.id).unwrap();
        let parsed = workbuddy::WorkBuddyCredentials::parse(stored.expose());
        assert_eq!(parsed.client_surface.as_deref(), Some("codebuddy-ide"));
    }

    #[test]
    fn amazon_quick_gate_owns_strict_and_never_hijacks_unrelated_models() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        key_providers::save(
            &db,
            secrets.as_ref(),
            KeyProviderInput {
                id: None,
                name: "AQ-1".into(),
                website: Some(amazon_quick::WEBSITE.into()),
                base_url: amazon_quick::DEFAULT_BASE_URL.into(),
                api_format: ApiFormat::AmazonQuick,
                auth_field: AuthField::AuthToken,
                api_key: Some("aq_tok_1".into()),
                models: amazon_quick::SEED_MODELS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
                enabled: Some(true),
            },
        )
        .unwrap();

        let gate = ProviderGate {
            db: db.clone(),
            members: None,
            format_filter: Some(ApiFormat::AmazonQuick),
        };
        assert!(gate.owns(Capability::Chat, "quick-balanced"));
        assert!(gate.owns(Capability::Chat, "quick-smart-think"));
        assert!(gate.owns(Capability::Chat, "fast"));
        assert!(!gate.owns(Capability::Chat, "gpt-5"));
        assert!(!gate.owns(Capability::Chat, "deepseek-chat"));
        assert!(!gate.owns(Capability::Chat, "gemini-2.5-pro"));
        assert!(!gate.owns(Capability::Chat, "claude-sonnet-4-6"));
    }

    #[test]
    fn kimicode_reverse_normalized_owns_and_kimi_ai_base_url_import() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let input = serde_json::json!({
            "name": "kimi-ai-1",
            "access_token": "kimi_tok_1",
            "domain": "kimi.ai"
        })
        .to_string();
        let res = batch_import_builtin_pool(
            &db,
            secrets.as_ref(),
            "kimicode",
            &input,
            Some(kimicode::DEFAULT_BASE_URL),
            None,
        );
        assert_eq!(res.imported, 1, "{:?}", res.errors);
        let p = key_providers::find_by_name(&db, "kimi-ai-1")
            .unwrap()
            .unwrap();
        assert!(
            p.base_url.contains("kimi.ai"),
            "expected kimi.ai base_url, got {}",
            p.base_url
        );

        let gate = ProviderGate {
            db: db.clone(),
            members: None,
            format_filter: Some(ApiFormat::Kimicode),
        };
        assert!(gate.owns(Capability::Chat, "k3.1-pro"));
        assert!(gate.owns(Capability::Chat, "k2.5"));
        assert!(!gate.owns(Capability::Chat, "gpt-5"));
    }

    #[test]
    fn batch_import_quwork_yaml_and_full_json_and_codearts_merge() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));

        // 1. Multi-line QuWork .credentials.yaml imports as 1 single account
        let yaml = "# QuWork CLI\nQURIVS_ENV: prod\nQURIVS_LLM_API_KEY: qw_yaml_key_999\nQURIVS_BASE_URL: https://llm.quwork.cn/v1\n";
        let res = batch_import_builtin_pool(&db, secrets.as_ref(), "quwork", yaml, None, None);
        assert_eq!(res.imported, 1, "{:?}", res.errors);
        assert_eq!(res.skipped, 0);

        // 2. QuWork JSON with apiKey + accessToken + user keeps full JSON
        let qw_json = serde_json::json!({
            "name": "qw-full",
            "apiKey": "qw_k_1",
            "accessToken": "qw_at_1",
            "refreshToken": "qw_rt_1",
            "user": { "id": "uid_42" }
        })
        .to_string();
        let res2 = batch_import_builtin_pool(&db, secrets.as_ref(), "quwork", &qw_json, None, None);
        assert_eq!(res2.imported, 1, "{:?}", res2.errors);
        let qw_p = key_providers::find_by_name(&db, "qw-full")
            .unwrap()
            .unwrap();
        let qw_secret = key_providers::load_key(secrets.as_ref(), &qw_p.id).unwrap();
        let qw_parsed = quwork::QuworkCredentials::parse(qw_secret.expose());
        assert_eq!(qw_parsed.llm_key, "qw_k_1");
        assert_eq!(qw_parsed.access_token.as_deref(), Some("qw_at_1"));
        assert_eq!(qw_parsed.user_id.as_deref(), Some("uid_42"));

        // 3. CodeArts nested credentials + top-level refresh_token/code_verifier/dpop_private_key_jwk
        let ca_json = serde_json::json!({
            "name": "ca-session",
            "credentials": {
                "access": "AK_TEST_1",
                "secret": "SK_TEST_1",
                "securitytoken": "STS_TEST_1"
            },
            "refresh_token": "ca_rt_1",
            "code_verifier": "ca_cv_1",
            "dpop_private_key_jwk": { "kty": "EC", "crv": "P-256" }
        })
        .to_string();
        let res3 =
            batch_import_builtin_pool(&db, secrets.as_ref(), "codearts", &ca_json, None, None);
        assert_eq!(res3.imported, 1, "{:?}", res3.errors);
        let ca_p = key_providers::find_by_name(&db, "ca-session")
            .unwrap()
            .unwrap();
        let ca_secret = key_providers::load_key(secrets.as_ref(), &ca_p.id).unwrap();
        let ca_val: Value = serde_json::from_str(ca_secret.expose()).unwrap();
        assert_eq!(ca_val["refresh_token"].as_str(), Some("ca_rt_1"));
        assert_eq!(ca_val["code_verifier"].as_str(), Some("ca_cv_1"));
        assert!(ca_val["dpop_private_key_jwk"].is_object());
    }

    #[test]
    fn merge_cookie_header_matches_cookie_names_case_insensitively() {
        let merged = merge_cookie_header(
            "SessionId=old1; sid_tt=keep",
            &[
                "sessionid=new2; Path=/; HttpOnly".to_string(),
                "SID_TT=keep; Path=/".to_string(),
            ],
        )
        .expect("value changed should return Some");
        assert_eq!(merged, "SessionId=new2; sid_tt=keep");
        assert_eq!(
            merge_cookie_header(&merged, &["SESSIONID=new2; Path=/".to_string()]),
            None
        );
    }

    #[test]
    fn serialize_qwen_or_iflow_creds_handles_all_import_shapes() {
        use serde_json::json;
        // 1. iFlow full JSON bundle with apiKey + bxAuth + cookie + expireTime + email + baseUrl
        let iflow_full = json!({
            "apiKey": "sk_test_123",
            "bxAuth": "bxauth_test_1",
            "cookie": "waf=1; BXAuth=bxauth_test_1",
            "expireTime": 1_900_000_000i64,
            "email": "dev@example.com",
            "baseUrl": "https://apis.iflow.cn/v1"
        });
        let s1 = serialize_qwen_or_iflow_creds(ApiFormat::Iflow, &iflow_full, &iflow_full).unwrap();
        let p1 = iflow::IflowCredentials::parse(&s1);
        assert_eq!(p1.api_key.as_deref(), Some("sk_test_123"));
        assert_eq!(p1.bx_auth.as_deref(), Some("bxauth_test_1"));
        assert_eq!(p1.cookie.as_deref(), Some("waf=1; BXAuth=bxauth_test_1"));
        assert_eq!(p1.expire_time, Some(1_900_000_000));
        assert_eq!(p1.email.as_deref(), Some("dev@example.com"));
        assert_eq!(p1.base_url.as_deref(), Some("https://apis.iflow.cn/v1"));

        // 2. iFlow plain BXAuth cookie wrapped in {"api_key": "BXAuth=..."}
        let iflow_wrapped_cookie = json!({
            "name": "iflow-cookie",
            "api_key": "BXAuth=bxauth_test_2; lang=zh"
        });
        let s2 = serialize_qwen_or_iflow_creds(
            ApiFormat::Iflow,
            &iflow_wrapped_cookie,
            &iflow_wrapped_cookie,
        )
        .unwrap();
        let p2 = iflow::IflowCredentials::parse(&s2);
        assert_eq!(p2.api_key, None);
        assert_eq!(p2.bx_auth.as_deref(), Some("bxauth_test_2"));
        assert_eq!(p2.cookie.as_deref(), Some("BXAuth=bxauth_test_2; lang=zh"));

        // 3. AetherHub export double-wrapped JSON string in creds["api_key"]
        let inner_qwen = json!({
            "access_token": "tok_test_1",
            "refresh_token": "rt-qwen-0123456789abcdef"
        })
        .to_string();
        let exported_qwen = json!({
            "api_key": inner_qwen,
            "base_url": "https://portal.qwen.ai/v1"
        });
        let s3 = serialize_qwen_or_iflow_creds(ApiFormat::QwenCode, &exported_qwen, &exported_qwen)
            .unwrap();
        let p3 = qwen_code::QwenCodeCredentials::parse(&s3);
        assert_eq!(p3.access_token, "tok_test_1");
        assert_eq!(
            p3.refresh_token.as_deref(),
            Some("rt-qwen-0123456789abcdef")
        );

        // 4. Qwen Code nested oauth_creds object
        let nested_qwen = json!({
            "email": "qwen@example.com",
            "oauth_creds": {
                "access_token": "tok_test_2",
                "refresh_token": "rt-qwen-0123456789abcdef"
            }
        });
        let s4 =
            serialize_qwen_or_iflow_creds(ApiFormat::QwenCode, &nested_qwen, &nested_qwen).unwrap();
        let p4 = qwen_code::QwenCodeCredentials::parse(&s4);
        assert_eq!(p4.access_token, "tok_test_2");
        assert_eq!(
            p4.refresh_token.as_deref(),
            Some("rt-qwen-0123456789abcdef")
        );
        assert_eq!(p4.email.as_deref(), Some("qwen@example.com"));

        // 5. Non-Qwen/iFlow formats return None
        assert!(
            serialize_qwen_or_iflow_creds(ApiFormat::Quwork, &iflow_full, &iflow_full).is_none()
        );
    }

    #[test]
    fn batch_import_bailian_coding_preserves_intl_url_metadata_and_access_token() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = aetherhub_store::SqliteSecrets::new(db.clone());
        let payload = r#"[
            {"access_token":"sk-sp-test1","region":"intl","label":"intl-acc","email":"dev@example.com"},
            {"env":{"ANTHROPIC_AUTH_TOKEN":"sk-sp-test2","ANTHROPIC_BASE_URL":"https://coding-intl.dashscope.aliyuncs.com/apps/anthropic"}}
        ]"#;
        let res = batch_import_builtin_pool(
            &db,
            &secrets,
            BAILIAN_CODING,
            payload,
            Some(bailian_coding::DEFAULT_BASE_URL_CN),
            None,
        );
        assert_eq!(res.imported, 2, "{:?}", res.errors);
        assert_eq!(res.skipped, 0);

        let providers = key_providers::list(&db).unwrap();
        assert_eq!(providers.len(), 2);
        for p in &providers {
            assert_eq!(p.api_format, ApiFormat::BailianCoding);
            assert_eq!(p.base_url, bailian_coding::DEFAULT_BASE_URL_INTL);
        }
        let first = providers
            .iter()
            .find(|p| {
                bailian_coding::BailianCodingCredentials::parse(
                    key_providers::load_key(&secrets, &p.id).unwrap().expose(),
                )
                .api_key
                .as_deref()
                    == Some("sk-sp-test1")
            })
            .unwrap();
        let first_creds = bailian_coding::BailianCodingCredentials::parse(
            key_providers::load_key(&secrets, &first.id)
                .unwrap()
                .expose(),
        );
        assert_eq!(first_creds.region.as_deref(), Some("intl"));
        assert_eq!(first_creds.email.as_deref(), Some("dev@example.com"));
        assert_eq!(first_creds.label.as_deref(), Some("intl-acc"));
    }
}
