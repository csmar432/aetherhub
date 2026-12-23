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

pub mod codearts;
pub mod doubao;
pub mod wire;
pub mod workbuddy;

use crate::channel::{Capability, Channel, ChannelGate, DOUBAO, PROVIDER, WORKBUDDY};
use crate::error::{UpstreamError, UpstreamKind};
use crate::identity::DeviceIdentity;
use crate::lane::{
    AvailableView, BoxFuture, CandidateState, CandidateView, ChannelMembers, Credential, Lane,
    LaneSnapshot, Outcome,
};
use crate::normalized::{ChatRequest, Completion};
use crate::upstream::{DeltaSink, Upstream};
use nexus_store::key_providers::{self, bare_model, ApiFormat, AuthField, KeyProvider, KeyProviderInput};
use nexus_store::{Db, SecretStore};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

pub const PREFIXES: &[&str] = &["provider/"];

/// 钥匙被拒（401 / 403）：整家先停这么久，别每个请求都去撞一次。
const AUTH_HOLD: Duration = Duration::from_secs(10 * 60);
/// 余额 / 额度没了。
const QUOTA_HOLD: Duration = Duration::from_secs(30 * 60);
/// 这家限流了这个模型。
const RATE_HOLD: Duration = Duration::from_secs(60);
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
        cap == Capability::Chat
            && enabled(&self.db, self.members.as_deref(), self.format_filter)
                .iter()
                .any(|p| p.serves(base_model))
    }

    fn models(&self, cap: Capability) -> Vec<String> {
        if cap != Capability::Chat {
            return Vec::new();
        }
        let mut out: Vec<String> = Vec::new();
        for p in enabled(&self.db, self.members.as_deref(), self.format_filter) {
            for m in p.models {
                if !out.iter().any(|e| e.eq_ignore_ascii_case(&m)) {
                    out.push(m);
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
        // WorkBuddy 账号采用只读 JWT exp 校验：已过期直接判不可用并跳过，绝不盲目刷新导致上游吊销。
        if p.api_format == ApiFormat::Workbuddy
            && workbuddy::is_token_expired(secret.expose(), 0)
        {
            return Err(UpstreamError::new(
                UpstreamKind::Auth,
                401,
                format!("WorkBuddy 账号「{}」JWT 访问令牌已过期（只读跳过，未触发刷新）", p.name),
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
        let all = key_providers::list(&self.db).unwrap_or_default();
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
            candidates.push(CandidateView {
                label: p.name.clone(),
                source: "provider",
                pinned: false,
                stored_id: Some(p.id.clone()),
                percent_used: None,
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
        Box::pin(async move {
            let want = self.strip(model).to_string();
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
            let serving: Vec<&KeyProvider> = providers.iter().filter(|p| p.serves(&want)).collect();
            if serving.is_empty() {
                return Err(UpstreamError::new(
                    UpstreamKind::ModelUnsupported,
                    404,
                    format!(
                        "没有哪家供应商的模型清单里有 {want}。在「账号 → 供应商」里把它加进某一家。"
                    ),
                ));
            }
            let pick = {
                let now = Instant::now();
                let mut st = self.state.lock().expect("provider lane");
                st.prune(now);
                let m = want.to_ascii_lowercase();
                let sticky = st.sticky.get(&m).cloned();
                let mut order: Vec<&KeyProvider> = Vec::with_capacity(serving.len());
                if let Some(s) = &sticky {
                    order.extend(
                        serving
                            .iter()
                            .copied()
                            .filter(|p| p.name.eq_ignore_ascii_case(s)),
                    );
                }
                order.extend(serving.iter().copied().filter(|p| {
                    sticky
                        .as_deref()
                        .is_none_or(|s| !p.name.eq_ignore_ascii_case(s))
                }));
                let free = order.iter().copied().find(|p| {
                    let key = p.name.to_ascii_lowercase();
                    !st.down.contains_key(&key) && !st.cooled.contains_key(&(key, m.clone()))
                });
                match free {
                    Some(p) => Ok((*p).clone()),
                    None => {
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
                    }
                }
            }?;
            self.credential(&pick)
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
                        st.cooled.insert((key.clone(), m.clone()), hold(RATE_HOLD));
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
}

fn build_provider_target(
    p: KeyProvider,
    credential: &Credential,
    request: &ChatRequest,
) -> wire::Target {
    let mut extra_headers = Vec::new();
    if p.api_format == key_providers::ApiFormat::Anthropic
        && nexus_claude::protocol::wants_one_million(&request.model)
    {
        extra_headers.push(("anthropic-beta".into(), "context-1m-2025-08-07".into()));
    }
    let raw_model = base_model(&request.model, &[]);
    let upstream_model = if p.api_format == key_providers::ApiFormat::Workbuddy {
        workbuddy::rewrite_legacy_model(raw_model).to_string()
    } else {
        raw_model.to_string()
    };
    wire::Target {
        name: p.name,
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
            let target = build_provider_target(p, credential, request);
            wire::execute(&target, request, on_delta).await
        })
    }
}

/// 供应商通道。lane 单独交回去：服务层要拿它出状态快照、清冷却。门禁和号队看的是同一份成员。
pub fn provider_channel(lane: Arc<ProviderLane>, db: Arc<Db>) -> Channel {
    let members = lane.members();
    let format_filter = lane.format_filter;
    Channel {
        id: PROVIDER,
        platform: PROVIDER,
        label: "供应商",
        vendor: "provider",
        prefixes: PREFIXES,
        lane,
        upstream: Arc::new(ProviderUpstream { db: db.clone() }),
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

pub const WORKBUDDY_DEFAULT_BASE_URL_CN: &str = "https://copilot.tencent.com/v1";
pub const WORKBUDDY_DEFAULT_BASE_URL_INTL: &str = "https://www.workbuddy.ai/v1";
pub const WORKBUDDY_DEFAULT_MODELS: &[&str] = &[
    "hy4flash-free",
    "glm-5.4",
    "claude-sonnet-4-6",
    "claude-opus-4-6",
    "deepseek-r1",
    "deepseek-v3",
    "gpt-5",
    "gemini-2.5-pro",
];

/// WorkBuddy 独立号池通道（`workbuddy/`），自动轮换所有启用的 `ApiFormat::Workbuddy` 账号。
pub fn workbuddy_pool_channel(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Channel {
    let lane = Arc::new(ProviderLane::with_format(
        db.clone(),
        secrets,
        ApiFormat::Workbuddy,
        WORKBUDDY_PREFIXES,
    ));
    Channel {
        id: WORKBUDDY,
        platform: WORKBUDDY,
        label: "WorkBuddy 号池",
        vendor: "workbuddy",
        prefixes: WORKBUDDY_PREFIXES,
        lane,
        upstream: Arc::new(ProviderUpstream { db: db.clone() }),
        gate: Arc::new(ProviderGate {
            db,
            members: None,
            format_filter: Some(ApiFormat::Workbuddy),
        }),
        passthrough: false,
    }
}

/// 豆包网页端独立号池通道（`doubao/`），自动轮换所有启用的 `ApiFormat::Doubao` 账号。
pub fn doubao_pool_channel(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Channel {
    let lane = Arc::new(ProviderLane::with_format(
        db.clone(),
        secrets,
        ApiFormat::Doubao,
        DOUBAO_PREFIXES,
    ));
    Channel {
        id: DOUBAO,
        platform: DOUBAO,
        label: "豆包号池",
        vendor: "doubao",
        prefixes: DOUBAO_PREFIXES,
        lane,
        upstream: Arc::new(ProviderUpstream { db: db.clone() }),
        gate: Arc::new(ProviderGate {
            db,
            members: None,
            format_filter: Some(ApiFormat::Doubao),
        }),
        passthrough: false,
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolBatchImportResult {
    pub imported: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

/// 批量导入 WorkBuddy 号池（每行支持 `token`、`token::uid`、`名称----token::uid`）。
pub fn batch_import_workbuddy(
    db: &Db,
    secrets: &dyn SecretStore,
    lines: &str,
    base_url: Option<&str>,
    models: Option<Vec<String>>,
) -> PoolBatchImportResult {
    let url = base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(WORKBUDDY_DEFAULT_BASE_URL_CN)
        .to_string();
    let model_list: Vec<String> = models
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| WORKBUDDY_DEFAULT_MODELS.iter().map(|s| (*s).to_string()).collect());
    let existing = key_providers::list(db).unwrap_or_default();
    let mut seq = existing
        .iter()
        .filter(|p| p.api_format == ApiFormat::Workbuddy)
        .count();
    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut errors = Vec::new();

    for (idx, raw_line) in lines.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (custom_name, cred) = if let Some((left, right)) = line.split_once("----") {
            (Some(left.trim()), right.trim())
        } else {
            (None, line)
        };
        if cred.is_empty() {
            skipped += 1;
            continue;
        }
        seq += 1;
        let name = custom_name
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("WorkBuddy-{seq}"));
        let input = KeyProviderInput {
            id: None,
            name: name.clone(),
            website: Some(if workbuddy::is_cn_realm(&url) {
                "https://www.workbuddy.cn".into()
            } else {
                "https://www.workbuddy.ai".into()
            }),
            base_url: url.clone(),
            api_format: ApiFormat::Workbuddy,
            auth_field: AuthField::AuthToken,
            api_key: Some(cred.to_string()),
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

/// 批量导入豆包号池（每行支持完整 `Cookie` 或 `名称----Cookie`）。
pub fn batch_import_doubao(
    db: &Db,
    secrets: &dyn SecretStore,
    lines: &str,
    models: Option<Vec<String>>,
) -> PoolBatchImportResult {
    let model_list: Vec<String> = models
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| doubao::SEED_MODELS.iter().map(|s| (*s).to_string()).collect());
    let existing = key_providers::list(db).unwrap_or_default();
    let mut seq = existing
        .iter()
        .filter(|p| p.api_format == ApiFormat::Doubao)
        .count();
    let mut imported = 0usize;
    let mut skipped = 0usize;
    let mut errors = Vec::new();

    for (idx, raw_line) in lines.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (custom_name, cookie) = if let Some((left, right)) = line.split_once("----") {
            (Some(left.trim()), right.trim())
        } else {
            (None, line)
        };
        if cookie.is_empty() {
            skipped += 1;
            continue;
        }
        seq += 1;
        let name = custom_name
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("豆包-{seq}"));
        let input = KeyProviderInput {
            id: None,
            name: name.clone(),
            website: Some(doubao::DEFAULT_ORIGIN.into()),
            base_url: format!("{}/chat/completion", doubao::DEFAULT_ORIGIN),
            api_format: ApiFormat::Doubao,
            auth_field: AuthField::AuthToken,
            api_key: Some(cookie.to_string()),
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

/// 高性价比划算渠道一键预设（共享 `ProviderLane` 多 Key 接力与统一单 Key 优先级路由）。
pub fn batch_import_preset_provider(
    db: &Db,
    secrets: &dyn SecretStore,
    preset_id: &str,
    lines: &str,
    models: Option<Vec<String>>,
) -> PoolBatchImportResult {
    let (label, website, base_url, default_models): (&str, &str, &str, &[&str]) =
        match preset_id.trim().to_ascii_lowercase().as_str() {
            "deepseek" => (
                "DeepSeek",
                "https://platform.deepseek.com",
                "https://api.deepseek.com/v1",
                &["deepseek-chat", "deepseek-reasoner", "deepseek-r1", "deepseek-v3"],
            ),
            "siliconflow" => (
                "硅基流动",
                "https://cloud.siliconflow.cn",
                "https://api.siliconflow.cn/v1",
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
                &["glm-4.5", "glm-4-plus", "glm-4-flash"],
            ),
            "bailian" => (
                "阿里云百炼",
                "https://bailian.console.aliyun.com",
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                &["qwen3-coder-plus", "qwen-max", "deepseek-r1"],
            ),
            "ark" => (
                "火山方舟",
                "https://console.volcengine.com/ark",
                "https://ark.cn-beijing.volces.com/api/v3",
                &["doubao-seed-2.0-pro", "doubao-1-5-pro-32k-250115", "deepseek-r1"],
            ),
            "moonshot" => (
                "Kimi",
                "https://platform.moonshot.cn",
                "https://api.moonshot.cn/v1",
                &["kimi-k2-0905-preview", "moonshot-v1-128k"],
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
    let mut seq = existing
        .iter()
        .filter(|p| p.name.starts_with(label))
        .count();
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
        seq += 1;
        let name = custom_name
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{label}-{seq}"));
        let input = KeyProviderInput {
            id: None,
            name: name.clone(),
            website: Some(website.to_string()),
            base_url: base_url.to_string(),
            api_format: ApiFormat::OpenaiChat,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalized::Usage;
    use nexus_store::key_providers::{ApiFormat, AuthField, KeyProviderInput};
    use nexus_store::SqliteSecrets;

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
        let target = build_provider_target(p_anth, &cred, &req_1m);
        assert_eq!(target.upstream_model, "claude-sonnet-4-6");
        assert_eq!(
            target.extra_headers,
            vec![("anthropic-beta".into(), "context-1m-2025-08-07".into())]
        );
    }
}
