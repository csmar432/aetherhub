//! 额度接力。
//!
//! 本地网关不需要负载均衡：一个用户一台机器，任何时刻一个号就够。它需要的是把几个号**串成
//! 一个大额度**——一直用当前号，额度耗尽才接力下一个。于是：会话粘性天然成立（同一时段只有
//! 一个号在出流量，上游对话缓存不会因换号失效）、换号频率极低（一周几次而不是每请求）、
//! 风控面小、也不必解析 protobuf 做 sticky。
//!
//! 三条规则：
//! 1. **粘住当前号**。它还能用，就一直用它。第一次成功的号自动成为当前号。
//! 2. **耗尽才接力**。上游说额度 / 鉴权 / 权限不行（`blames_account` 且不是限流），或者用量快照
//!    显示到线，才换下一个并把它记成当前号。耗尽记录带 TTL，到点自动再试——额度会重置，
//!    永久标死会让号白白闲着。
//! 3. **限流只绕行**。某个模型被限流（或这个号出不了这个模型）时，本次请求借别的号，
//!    **当前号不变**——限流是（号 × 模型）级的暂时状态，为它换号会让其他模型的对话丢缓存。
//!
//! 这里只管「下一次该给谁」。**同一次请求里**的换号在 server 层（`server::relay`）：上游一回
//! 怪号的错误，server 先 `report` 让这里记下耗尽 / 冷却，再 `acquire` 一次就自然拿到下一个号，
//! 客户端看不到中间那次失败。所以 `report` 必须在 `acquire` 之前、而且同步生效。
//!
//! 同一个号从两个来源来（Cursor 正登着 + 也存在「我的账号」里）按邮箱去重，先到的来源赢：
//! Cursor 登录排第一，因为它钉的是真机码。
//!
//! 来源给出的号只是**能**用的；真进接力队的只有名单（[`Roster`]）里的那些。名单外的号在
//! 快照里单列成 `available`，界面上就是「添加」弹窗里的候选。

use super::roster::Roster;
use super::sources::{Candidate, CandidateKind, QuotaHint, ResolvedToken, Source};
use super::{BoxFuture, Credential, Lane, Outcome};
use crate::error::{UpstreamError, UpstreamKind};
use crate::identity::DeviceIdentity;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 限流：这个号对这个模型歇多久（默认 60 秒，避免轻微频控锁死 5 分钟）。
pub const RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(60);
/// 出不了这个模型：多半是套餐差异，歇长一点。
pub const MODEL_UNSUPPORTED_COOLDOWN: Duration = Duration::from_secs(6 * 60 * 60);
/// 耗尽 / 鉴权失败：多久之后再试一次。
pub const EXHAUSTED_TTL: Duration = Duration::from_secs(30 * 60);
/// 上游短暂故障 / 超时（5xx / 504）：短暂绕行，让同次请求的自动重试立即换下一个号。
pub const UPSTREAM_COOLDOWN: Duration = Duration::from_secs(10);
/// 单号并发槽位全满时的最长排队等待时长，超时后返回 429 让客户端退避重试。
pub const DEFAULT_CONCURRENCY_WAIT: Duration = Duration::from_secs(15);
/// 在途请求槽位兜底超时：防止客户端异常断开未调 `report` 时永久占位（提升至 600s 覆盖长思考请求）。
const INFLIGHT_MAX_AGE: Duration = Duration::from_secs(600);

/// 限流退避上限（指数退避 1x → 2x → 4x → 8x，最高 15 分钟；借鉴 Copilot Tools 防风控退避）。
pub const RATE_LIMIT_MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone)]
struct Cooldown {
    until: Instant,
    kind: UpstreamKind,
}

/// 单账号实时健康遥测（借鉴 Antigravity-Tools 额度均衡与 Copilot-Tools 熔断退避）。
#[derive(Debug, Default, Clone)]
struct AccountHealth {
    ok_count: u64,
    err_count: u64,
    error_streak: u32,
    rate_limit_streak: u32,
    last_used_at: Option<Instant>,
}

impl AccountHealth {
    /// 0..=100 综合健康分：剩余额度裕度 + 连续报错惩罚 + 并发负载惩罚。
    fn score(&self, percent_used: Option<f64>, inflight: usize) -> u8 {
        let mut s: i32 = 100;
        // 连续出错熔断扣分（单次 -18，上限 -54）
        s -= (self.error_streak.min(3) * 18) as i32;
        // 高占用额度均衡扣分（超过 75% 逐步让位给更宽松的号）
        if let Some(pct) = percent_used {
            if pct.is_finite() && pct > 75.0 {
                s -= ((pct - 75.0) * 1.2).round() as i32;
            }
        }
        // 在途并发负载扣分（每个在途 -10，上限 -40）
        s -= (inflight.min(4) * 10) as i32;
        s.clamp(0, 100) as u8
    }
}

#[derive(Debug, Default)]
struct State {
    /// 当前号（小写邮箱）。
    current: Option<String>,
    /// 号 → (到点时刻, 原因)。
    exhausted: HashMap<String, (Instant, String)>,
    /// (号, 模型) → 冷却。
    cooldowns: HashMap<(String, String), Cooldown>,
    /// 号 → 正在处理中的请求起始时刻列表（用于并发分流）。
    inflight: HashMap<String, Vec<Instant>>,
    /// 号 → 实时健康与退避计数。
    health: HashMap<String, AccountHealth>,
}

impl State {
    fn sweep(&mut self, now: Instant) {
        self.exhausted.retain(|_, (until, _)| *until > now);
        self.cooldowns.retain(|_, c| c.until > now);
        self.inflight.retain(|_, slots| {
            slots.retain(|started| now.saturating_duration_since(*started) < INFLIGHT_MAX_AGE);
            !slots.is_empty()
        });
    }

    fn inflight_count(&self, label: &str) -> usize {
        self.inflight.get(label).map_or(0, Vec::len)
    }

    fn push_inflight(&mut self, label: &str, now: Instant) {
        self.inflight
            .entry(label.to_string())
            .or_default()
            .push(now);
    }

    fn pop_inflight(&mut self, label: &str) {
        if let Some(slots) = self.inflight.get_mut(label) {
            if !slots.is_empty() {
                slots.remove(0);
            }
            if slots.is_empty() {
                self.inflight.remove(label);
            }
        }
    }
}

/// 一个候选此刻为什么不能用。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Block {
    Exhausted(String),
    QuotaLine,
    Cooled { kind: UpstreamKind, secs_left: u64 },
    Tried,
}

enum PickOutcome {
    Picked((Arc<dyn Source>, Candidate)),
    AllBusy { eligible_count: usize, limit: usize },
}

pub struct RelayLane {
    sources: Vec<Arc<dyn Source>>,
    roster: Arc<Roster>,
    state: Arc<Mutex<State>>,
    rate_limit_cooldown: Duration,
    model_unsupported_cooldown: Duration,
    exhausted_ttl: Duration,
    max_inflight_per_account: Option<usize>,
    concurrency_wait: Duration,
    slot_notify: Arc<tokio::sync::Notify>,
}

impl RelayLane {
    /// `sources` 的顺序就是接力顺序；`roster` 决定其中哪些号真的进队。
    pub fn new(sources: Vec<Arc<dyn Source>>, roster: Arc<Roster>) -> Self {
        Self {
            sources,
            roster,
            state: Arc::new(Mutex::new(State::default())),
            rate_limit_cooldown: RATE_LIMIT_COOLDOWN,
            model_unsupported_cooldown: MODEL_UNSUPPORTED_COOLDOWN,
            exhausted_ttl: EXHAUSTED_TTL,
            max_inflight_per_account: None,
            concurrency_wait: DEFAULT_CONCURRENCY_WAIT,
            slot_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// 设置单个账号的最大并发在途请求数（`>= 1`）。超出时优先溢流到池内空闲号；全池均满则排队等待。
    pub fn with_max_inflight(mut self, max_per_account: usize) -> Self {
        self.max_inflight_per_account = Some(max_per_account.max(1));
        self
    }

    /// 设置全池单号并发已满时的最大排队等待时间。
    pub fn with_concurrency_wait(mut self, wait: Duration) -> Self {
        self.concurrency_wait = wait;
        self
    }

    pub fn roster(&self) -> &Roster {
        &self.roster
    }

    #[cfg(test)]
    fn with_timings(
        mut self,
        rate_limit: Duration,
        model_unsupported: Duration,
        exhausted: Duration,
    ) -> Self {
        self.rate_limit_cooldown = rate_limit;
        self.model_unsupported_cooldown = model_unsupported;
        self.exhausted_ttl = exhausted;
        self
    }

    /// 清掉全部耗尽 / 冷却与退避记录（用户手动，或知道额度刚重置）。当前号保留。
    pub fn reset(&self) {
        {
            let mut st = self.state.lock().expect("lane state");
            st.exhausted.clear();
            st.cooldowns.clear();
            st.inflight.clear();
            for h in st.health.values_mut() {
                h.error_streak = 0;
                h.rate_limit_streak = 0;
            }
        }
        self.slot_notify.notify_waiters();
    }

    /// 手动指定当前号（界面上点「用这个」）。不存在的号也记下——下次它出现就用它。
    pub fn set_current(&self, label: &str) {
        self.state.lock().expect("lane state").current = Some(label.trim().to_lowercase());
    }

    /// 号被移出名单：它不再是当前号，关于它的耗尽 / 冷却记录也一起忘掉——
    /// 下次再加回来，从干净状态开始。
    pub fn forget(&self, label: &str) {
        let k = label.trim().to_lowercase();
        {
            let mut st = self.state.lock().expect("lane state");
            if st.current.as_deref() == Some(k.as_str()) {
                st.current = None;
            }
            st.exhausted.remove(&k);
            st.cooldowns.retain(|(l, _), _| *l != k);
            st.inflight.remove(&k);
            st.health.remove(&k);
        }
        self.slot_notify.notify_waiters();
    }

    /// 合并各来源的候选：按邮箱去重，先到的赢，只把后来者的额度线索合并进去。
    /// **不看名单**——名单外的号也在，`snapshot` 要把它们列成「可添加」。
    fn all_candidates(&self) -> Vec<(Arc<dyn Source>, Candidate)> {
        let mut out: Vec<(Arc<dyn Source>, Candidate)> = Vec::new();
        for src in &self.sources {
            for mut c in src.candidates() {
                c.label = c.label.trim().to_lowercase();
                if c.label.is_empty() {
                    continue;
                }
                if let Some((_, existing)) = out.iter_mut().find(|(_, e)| e.label == c.label) {
                    if existing.quota == QuotaHint::default() {
                        existing.quota = c.quota;
                    }
                    continue;
                }
                out.push((src.clone(), c));
            }
        }
        out
    }

    /// 真进接力队的：名单里的那些。
    fn merged_candidates(&self) -> Vec<(Arc<dyn Source>, Candidate)> {
        self.all_candidates()
            .into_iter()
            .filter(|(_, c)| self.roster.admits(c))
            .collect()
    }

    /// 此刻队里有没有一个拿得出凭证的号。通道的「能不能接」就是这一句：
    /// 平台别的通道里有号，不代表这一条有。
    pub fn has_candidates(&self) -> bool {
        !self.merged_candidates().is_empty()
    }

    fn block_for(
        st: &State,
        c: &Candidate,
        model: &str,
        tried: &HashSet<String>,
        now: Instant,
    ) -> Option<Block> {
        if tried.contains(&c.label) {
            return Some(Block::Tried);
        }
        if let Some((_, reason)) = st.exhausted.get(&c.label) {
            return Some(Block::Exhausted(reason.clone()));
        }
        if c.quota.exhausted {
            return Some(Block::QuotaLine);
        }
        if let Some(cd) = st.cooldowns.get(&(c.label.clone(), model.to_string())) {
            return Some(Block::Cooled {
                kind: cd.kind,
                secs_left: cd.until.saturating_duration_since(now).as_secs(),
            });
        }
        None
    }

    /// 选号。规则见模块注释。
    fn pick_with_hints(
        &self,
        cands: &[(Arc<dyn Source>, Candidate)],
        model: &str,
        tried: &HashSet<String>,
        preferred_label: Option<&str>,
        exclude_labels: &[String],
    ) -> Result<PickOutcome, UpstreamError> {
        let mut st = self.state.lock().expect("lane state");
        let now = Instant::now();
        st.sweep(now);

        let is_excluded = |lbl: &str| {
            exclude_labels
                .iter()
                .any(|ex| ex.trim().eq_ignore_ascii_case(lbl))
        };

        let blocks: Vec<Option<Block>> = cands
            .iter()
            .map(|(_, c)| {
                if is_excluded(&c.label) {
                    Some(Block::Tried)
                } else {
                    Self::block_for(&st, c, model, tried, now)
                }
            })
            .collect();
        let eligible: Vec<usize> = (0..cands.len()).filter(|i| blocks[*i].is_none()).collect();
        if eligible.is_empty() {
            return Err(no_account_error(cands, &blocks, model, &self.roster));
        }

        let available: Vec<usize> = match self.max_inflight_per_account {
            Some(limit) => eligible
                .iter()
                .copied()
                .filter(|&i| st.inflight_count(&cands[i].1.label) < limit)
                .collect(),
            None => eligible.clone(),
        };
        if available.is_empty() {
            return Ok(PickOutcome::AllBusy {
                eligible_count: eligible.len(),
                limit: self.max_inflight_per_account.unwrap_or(1),
            });
        }

        // 会话亲和性优先：若调用方指定了同一会话绑定的健康且未满载账号，单次加锁直接命中并只记一次 inflight。
        if let Some(pref) = preferred_label.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(&pref_idx) = available
                .iter()
                .find(|&&i| cands[i].1.label.eq_ignore_ascii_case(pref))
            {
                let hit = cands[pref_idx].clone();
                st.push_inflight(&hit.1.label, now);
                return Ok(PickOutcome::Picked(hit));
            }
        }

        // 新老套餐混池保护（Grok Build X 订阅 vs 旧版 Cursor 套餐）：
        // 点名调用第三方模型（Claude / Gemini / GPT 等）时，若可用池里既有包含免费第三方月额度的旧版套餐号，
        // 也有按原价扣预充值积分的 X 订阅号（或 API 桶已满的旧号），优先把这类请求派给含免费额度的账号；
        // 若池里全都是 X 订阅号或未知，则不拦截、照常放行。
        let wants_included_3p = is_third_party_api_model(model);
        let preferred_available: Vec<usize> = if wants_included_3p {
            let with_included: Vec<usize> = available
                .iter()
                .copied()
                .filter(|&i| cands[i].1.quota.third_party_included == Some(true))
                .collect();
            if with_included.is_empty() {
                available.clone()
            } else {
                with_included
            }
        } else {
            available.clone()
        };
        let has_better_3p_pool = wants_included_3p
            && preferred_available
                .iter()
                .any(|&i| cands[i].1.quota.third_party_included == Some(true));

        // 智能健康分选号（借鉴 Antigravity-Tools 额度均衡与 Copilot-Tools 负载/健康分调度）：
        // 1) 最少在途并发优先；2) 综合健康分更高优先（低连续出错 + 高额度裕度）；
        // 3) 已知已用额度百分比更低优先；4) 同等条件下保持来源稳定顺序。
        let least_loaded = |st: &State| -> usize {
            *preferred_available
                .iter()
                .min_by_key(|&&idx| {
                    let cand = &cands[idx].1;
                    let load = st.inflight_count(&cand.label);
                    let score = st
                        .health
                        .get(&cand.label)
                        .map(|h| h.score(cand.quota.percent_used, load))
                        .unwrap_or_else(|| {
                            AccountHealth::default().score(cand.quota.percent_used, load)
                        });
                    // 仅当已知额度百分比时按用量升序均衡；未知时排在相同基准，不破坏稳定顺序。
                    let quota_rank: u16 = cand
                        .quota
                        .percent_used
                        .filter(|p| p.is_finite())
                        .map(|p| (p.clamp(0.0, 100.0) * 10.0).round() as u16)
                        .unwrap_or(500);
                    (load, std::cmp::Reverse(score), quota_rank, idx)
                })
                .expect("preferred_available is non-empty")
        };

        if let Some(cur) = st.current.clone() {
            if let Some(&cur_idx) = available.iter().find(|&&i| cands[i].1.label == cur) {
                if has_better_3p_pool && cands[cur_idx].1.quota.third_party_included == Some(false)
                {
                    let best_idx = least_loaded(&st);
                    let alt = cands[best_idx].clone();
                    tracing::info!(
                        current = %cur,
                        detour = %alt.1.label,
                        model,
                        "当前号无包含的第三方模型包月额度，本次绕行至含免费 API 额度的旧版套餐账号"
                    );
                    st.push_inflight(&alt.1.label, now);
                    return Ok(PickOutcome::Picked(alt));
                }
                let cur_load = st.inflight_count(&cur);
                if cur_load > 0 {
                    let best_idx = least_loaded(&st);
                    let best_load = st.inflight_count(&cands[best_idx].1.label);
                    if best_load < cur_load {
                        let alt = cands[best_idx].clone();
                        tracing::debug!(
                            current = %cur,
                            detour = %alt.1.label,
                            cur_load,
                            best_load,
                            "当前号有在途并发请求，临时分流到空闲号"
                        );
                        st.push_inflight(&alt.1.label, now);
                        return Ok(PickOutcome::Picked(alt));
                    }
                }
                st.push_inflight(&cur, now);
                return Ok(PickOutcome::Picked(cands[cur_idx].clone()));
            }
            // 当前号健康可用，仅因达到单号并发上限而暂不可选：临时溢流到未满账号，不改写粘性当前号。
            if eligible.iter().any(|&i| cands[i].1.label == cur) {
                let best_idx = least_loaded(&st);
                let alt = cands[best_idx].clone();
                tracing::debug!(
                    current = %cur,
                    detour = %alt.1.label,
                    "当前号并发已达单号上限，本次溢流到空闲账号"
                );
                st.push_inflight(&alt.1.label, now);
                return Ok(PickOutcome::Picked(alt));
            }
            // 当前号只是对这个模型冷却中：绕行，不换当前号。
            let cur_block = cands
                .iter()
                .position(|(_, c)| c.label == cur)
                .and_then(|i| blocks[i].clone());
            if let Some(Block::Cooled { kind, secs_left }) = cur_block {
                let best_idx = least_loaded(&st);
                let alt = cands[best_idx].clone();
                tracing::info!(
                    current = %cur, detour = %alt.1.label, model, kind = kind.as_str(), secs_left,
                    "当前号对此模型冷却中，本次绕行"
                );
                st.push_inflight(&alt.1.label, now);
                return Ok(PickOutcome::Picked(alt));
            }
            // 当前号耗尽 / 不在了 → 往下接力。
        }

        let best_idx = least_loaded(&st);
        let next = cands[best_idx].clone();
        tracing::info!(from = ?st.current, to = %next.1.label, source = next.0.name(), "接力");
        st.current = Some(next.1.label.clone());
        st.push_inflight(&next.1.label, now);
        Ok(PickOutcome::Picked(next))
    }

    pub fn snapshot(&self) -> LaneSnapshot {
        let all = self.all_candidates();
        let (cands, spare): (Vec<_>, Vec<_>) =
            all.into_iter().partition(|(_, c)| self.roster.admits(c));
        // 名单里有、但此刻没有任何来源给出凭证的：退出了登录、丢了 refresh_token、被从号池删了。
        // 它们仍然要出现在界面上——用户明明加过，列表却短了一行，那比一个「不可用」标签吓人。
        let present: Vec<&Candidate> = cands.iter().map(|(_, c)| c).collect();
        let missing: Vec<String> = self.roster.missing(&present);
        let available = spare
            .iter()
            .map(|(src, c)| AvailableView {
                label: c.label.clone(),
                source: src.name(),
                pinned: c.pinned_machine_id.is_some(),
                percent_used: c.quota.percent_used,
            })
            .collect();

        let mut st = self.state.lock().expect("lane state");
        let now = Instant::now();
        st.sweep(now);
        let current = st.current.clone();
        let candidates = cands
            .iter()
            .map(|(src, c)| {
                let cooled: Vec<(String, u64)> = st
                    .cooldowns
                    .iter()
                    .filter(|((label, _), _)| *label == c.label)
                    .map(|((_, model), cd)| {
                        (
                            model.clone(),
                            cd.until.saturating_duration_since(now).as_secs(),
                        )
                    })
                    .collect();
                let state = if let Some((until, reason)) = st.exhausted.get(&c.label) {
                    CandidateState::Exhausted {
                        reason: reason.clone(),
                        retry_in_secs: until.saturating_duration_since(now).as_secs(),
                    }
                } else if c.quota.exhausted {
                    CandidateState::QuotaLine
                } else if !cooled.is_empty() {
                    CandidateState::Cooled {
                        models: cooled.iter().map(|(m, _)| m.clone()).collect(),
                        secs_left: cooled.iter().map(|(_, s)| *s).max().unwrap_or(0),
                    }
                } else if current.as_deref() == Some(c.label.as_str()) {
                    CandidateState::Current
                } else {
                    CandidateState::Ready
                };
                let inflight = st.inflight_count(&c.label);
                let h = st.health.get(&c.label);
                let health_score = match &state {
                    CandidateState::Exhausted { .. } | CandidateState::QuotaLine => 0,
                    CandidateState::Cooled { .. } => h
                        .map(|x| x.score(c.quota.percent_used, inflight).min(45))
                        .unwrap_or(40),
                    _ => h
                        .map(|x| x.score(c.quota.percent_used, inflight))
                        .unwrap_or_else(|| {
                            AccountHealth::default().score(c.quota.percent_used, inflight)
                        }),
                };
                CandidateView {
                    label: c.label.clone(),
                    source: src.name(),
                    pinned: c.pinned_machine_id.is_some(),
                    stored_id: match &c.kind {
                        CandidateKind::Stored(id) => Some(id.as_str().to_string()),
                        CandidateKind::Subscription { id, .. } => Some(id.clone()),
                        CandidateKind::CursorLogin => None,
                    },
                    percent_used: c.quota.percent_used,
                    health_score,
                    inflight,
                    ok_count: h.map_or(0, |x| x.ok_count),
                    err_count: h.map_or(0, |x| x.err_count),
                    state,
                }
            })
            .collect();
        LaneSnapshot {
            current,
            candidates,
            missing,
            available,
        }
    }
}

fn is_third_party_api_model(model: &str) -> bool {
    let bare = model
        .trim()
        .rsplit(['/', ':'])
        .next()
        .unwrap_or(model)
        .trim()
        .to_ascii_lowercase();
    if bare.is_empty()
        || matches!(bare.as_str(), "default" | "auto" | "fast" | "small")
        || bare.starts_with("grok")
        || bare.starts_with("composer")
        || bare.starts_with("cursor")
        || bare.starts_with("xai")
    {
        return false;
    }
    bare.starts_with("claude")
        || bare.starts_with("sonnet")
        || bare.starts_with("opus")
        || bare.starts_with("haiku")
        || bare.starts_with("gemini")
        || bare.starts_with("gpt")
        || bare.starts_with("o1")
        || bare.starts_with("o3")
        || bare.starts_with("o4")
        || bare.starts_with("deepseek")
        || bare.starts_with("kimi")
        || bare.starts_with("qwen")
}

fn no_account_error(
    cands: &[(Arc<dyn Source>, Candidate)],
    blocks: &[Option<Block>],
    model: &str,
    roster: &Roster,
) -> UpstreamError {
    if cands.is_empty() {
        // 两种「一个号都没有」要分开说：名单是空的，和名单里的号此刻都拿不到凭证，
        // 用户要做的事完全不同。
        if roster.is_bound() {
            if roster.is_empty() {
                return UpstreamError::new(
                    UpstreamKind::Upstream,
                    503,
                    "这条通道里还没有账号：在「通道」页编辑它，把要用的号加进来",
                );
            }
            return UpstreamError::new(
                UpstreamKind::Upstream,
                503,
                format!(
                    "这条通道里的 {} 个号此刻都用不了：已暂停、要重新登录，或者已经删掉了。到「账号」页把它们恢复，或在「通道」页换几个号进来",
                    roster.list().len()
                ),
            );
        }
        if roster.is_open() {
            return UpstreamError::new(
                UpstreamKind::Upstream,
                503,
                "这条通道没有可用的账号：在「账号」对应的平台页签里授权登录一个，或把已有的号打开",
            );
        }
        if roster.is_empty() {
            return UpstreamError::new(
                UpstreamKind::Upstream,
                503,
                "网关号池是空的：在「本地网关」里把要接力的号加进来",
            );
        }
        return UpstreamError::new(
            UpstreamKind::Upstream,
            503,
            format!(
                "网关号池里的 {} 个号此刻都拿不到凭证：Cursor 已不是它们在登录，「账号」里的也没有可用的 refresh_token",
                roster.list().len()
            ),
        );
    }
    let reasons: Vec<String> = cands
        .iter()
        .zip(blocks)
        .map(|((_, c), b)| {
            let why = match b {
                Some(Block::Exhausted(r)) => format!("已耗尽（{r}）"),
                Some(Block::QuotaLine) => "用量快照显示额度到线".to_string(),
                Some(Block::Cooled { kind, secs_left }) => {
                    format!("对 {model} {}，{secs_left} 秒后再试", kind.as_str())
                }
                Some(Block::Tried) => "本次已试过".to_string(),
                None => "可用".to_string(),
            };
            format!("{} {why}", c.label)
        })
        .collect();
    // 每个号都只是在限流冷却：这是一次会自己好的限流，不是号池坏了。按 429 报、带上最早恢复的
    // 时刻，客户端据此退避重试，而不是当成服务端故障。
    let cooling: Option<Vec<u64>> = blocks
        .iter()
        .map(|b| match b {
            Some(Block::Cooled {
                kind: UpstreamKind::RateLimit | UpstreamKind::Provider,
                secs_left,
            }) => Some(*secs_left),
            _ => None,
        })
        .collect();
    if let Some(soonest) = cooling.and_then(|secs| secs.into_iter().min()) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let wait = soonest.max(1);
        return UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!(
                "{} 个账号都在限流冷却，{wait} 秒后再试：{}",
                cands.len(),
                reasons.join("；")
            ),
        )
        .with_reset_at_ms(now_ms + wait as i64 * 1000);
    }
    UpstreamError::new(
        UpstreamKind::Upstream,
        503,
        format!(
            "没有可用的账号（共 {} 个）：{}",
            cands.len(),
            reasons.join("；")
        ),
    )
}

/// 取凭证，放在独立任务里跑完。
///
/// 取凭证可能要换票：联网拿新 token，再把轮换后的 refresh token 落库。客户端中途断开时调用方
/// 会被丢掉；换票若跟着停在半路，上游已经作废旧票、这边却没存下新票，下次拿旧票去换就是
/// `invalid_grant`，好号被打成要重新登录。
async fn resolve_detached(
    source: &Arc<dyn Source>,
    cand: &Candidate,
) -> Result<ResolvedToken, UpstreamError> {
    let (src, c) = (source.clone(), cand.clone());
    tokio::spawn(async move { src.resolve(&c).await })
        .await
        .unwrap_or_else(|e| {
            Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("取凭证的任务意外中止：{e}"),
            ))
        })
}

impl Lane for RelayLane {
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
            let mut cands = self.merged_candidates();
            let mut tried: HashSet<String> = HashSet::new();
            let wait_deadline = Instant::now() + self.concurrency_wait;
            loop {
                let notified = self.slot_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();

                let (source, cand) = match self.pick_with_hints(
                    &cands,
                    model,
                    &tried,
                    preferred_label,
                    exclude_labels,
                )? {
                    PickOutcome::Picked(pair) => pair,
                    PickOutcome::AllBusy {
                        eligible_count,
                        limit,
                    } => {
                        let now = Instant::now();
                        if now >= wait_deadline {
                            let now_ms = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis() as i64)
                                .unwrap_or(0);
                            return Err(UpstreamError::new(
                                UpstreamKind::RateLimit,
                                429,
                                format!(
                                    "当前通道 {} 个账号并发已满（单号上限 {}），请稍后重试",
                                    eligible_count, limit
                                ),
                            )
                            .with_reset_at_ms(now_ms + 3_000));
                        }
                        let remaining = wait_deadline.saturating_duration_since(now);
                        let sleep_dur = remaining.min(Duration::from_secs(1));
                        let _ = tokio::time::timeout(sleep_dur, notified).await;
                        cands = self.merged_candidates();
                        continue;
                    }
                };
                match resolve_detached(&source, &cand).await {
                    Ok(token) => {
                        let identity = match &cand.pinned_machine_id {
                            Some(m) => DeviceIdentity::pinned(&token.access_token, m.clone()),
                            None => DeviceIdentity::derived(&token.access_token),
                        };
                        return Ok(Credential {
                            label: cand.label,
                            access_token: token.access_token,
                            identity,
                        });
                    }
                    Err(err) => {
                        // 拿不到 token 的号这轮别再碰；是账号自身的问题就记成耗尽，下次也别碰。
                        tracing::warn!(account = %cand.label, kind = err.kind.as_str(), "取凭证失败，换下一个");
                        tried.insert(cand.label.clone());
                        if err.kind == UpstreamKind::Auth {
                            source.invalidate(&cand.label);
                        }
                        {
                            let mut st = self.state.lock().expect("lane state");
                            st.pop_inflight(&cand.label);
                            if err.kind.blames_account() {
                                st.exhausted.insert(
                                    cand.label.clone(),
                                    (Instant::now() + self.exhausted_ttl, err.message.clone()),
                                );
                            }
                        }
                        self.slot_notify.notify_waiters();
                        if tried.len() >= cands.len() {
                            return Err(err);
                        }
                    }
                }
            }
        })
    }

    fn acquire_label<'a>(
        &'a self,
        label: &'a str,
    ) -> BoxFuture<'a, Result<Credential, UpstreamError>> {
        Box::pin(async move {
            let key = label.trim().to_lowercase();
            // 不看名单、不看耗尽：这是「查我之前提交的任务」，号即便已经到线也该能查。
            let Some((source, cand)) = self
                .all_candidates()
                .into_iter()
                .find(|(_, c)| c.label == key)
            else {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    404,
                    format!("账号 {label} 已不在这条通道里"),
                ));
            };
            let token = resolve_detached(&source, &cand).await?;
            let identity = match &cand.pinned_machine_id {
                Some(m) => DeviceIdentity::pinned(&token.access_token, m.clone()),
                None => DeviceIdentity::derived(&token.access_token),
            };
            Ok(Credential {
                label: cand.label,
                access_token: token.access_token,
                identity,
            })
        })
    }

    fn report(&self, credential: &Credential, model: &str, outcome: Outcome<'_>) {
        let key = credential.label.trim().to_lowercase();
        let mut heal_tasks = Vec::new();
        if matches!(outcome, Outcome::Err(e) if e.kind == UpstreamKind::Auth) {
            for src in &self.sources {
                if let Some(fut) = src.self_heal_auth(&key) {
                    heal_tasks.push(fut);
                }
                src.invalidate(&key);
            }
        }
        {
            let mut st = self.state.lock().expect("lane state");
            st.pop_inflight(&key);
            match outcome {
                Outcome::Ok(_) => {
                    // 第一次成功就钉住；成功了也说明这对（号, 模型）不再冷却并清空连错退避。
                    st.current.get_or_insert(key.clone());
                    st.cooldowns.remove(&(key.clone(), model.to_string()));
                    let h = st.health.entry(key.clone()).or_default();
                    h.ok_count = h.ok_count.saturating_add(1);
                    h.error_streak = 0;
                    h.rate_limit_streak = 0;
                    h.last_used_at = Some(Instant::now());
                }
                Outcome::Err(e) => match e.kind {
                    UpstreamKind::Quota => {
                        tracing::warn!(account = %key, kind = e.kind.as_str(), "号额度耗尽，下次接力");
                        {
                            let h = st.health.entry(key.clone()).or_default();
                            h.err_count = h.err_count.saturating_add(1);
                            h.error_streak = h.error_streak.saturating_add(1);
                        }
                        let ttl = e
                            .reset_at_ms
                            .and_then(|at| {
                                let now_ms = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(0);
                                (at > now_ms).then(|| {
                                    Duration::from_millis((at - now_ms).min(7 * 86_400_000) as u64)
                                        .max(Duration::from_secs(30))
                                })
                            })
                            .unwrap_or(self.exhausted_ttl);
                        st.exhausted
                            .insert(key.clone(), (Instant::now() + ttl, e.message.clone()));
                    }
                    UpstreamKind::Auth | UpstreamKind::Forbidden => {
                        tracing::warn!(account = %key, kind = e.kind.as_str(), "号鉴权 / 权限失效，下次接力");
                        {
                            let h = st.health.entry(key.clone()).or_default();
                            h.err_count = h.err_count.saturating_add(1);
                            h.error_streak = h.error_streak.saturating_add(1);
                        }
                        st.exhausted.insert(
                            key.clone(),
                            (Instant::now() + self.exhausted_ttl, e.message.clone()),
                        );
                    }
                    UpstreamKind::RateLimit => {
                        // 连续 429 自适应指数退避（1x → 2x → 4x → 8x，上限 15m；成功一次自动归零）。
                        let streak = {
                            let h = st.health.entry(key.clone()).or_default();
                            h.err_count = h.err_count.saturating_add(1);
                            h.error_streak = h.error_streak.saturating_add(1);
                            h.rate_limit_streak = h.rate_limit_streak.saturating_add(1);
                            h.rate_limit_streak
                        };
                        let until = match e.reset_at_ms {
                            Some(at) => {
                                let now_ms = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_millis() as i64)
                                    .unwrap_or(0);
                                let wait = Duration::from_millis(
                                    (at - now_ms).clamp(0, 86_400_000) as u64,
                                );
                                Instant::now() + wait.max(Duration::from_secs(30))
                            }
                            None => {
                                let mult = 1u32 << streak.saturating_sub(1).min(3);
                                let backoff = self
                                    .rate_limit_cooldown
                                    .saturating_mul(mult)
                                    .min(RATE_LIMIT_MAX_BACKOFF.max(self.rate_limit_cooldown));
                                Instant::now() + backoff
                            }
                        };
                        st.cooldowns.insert(
                            (key.clone(), model.to_string()),
                            Cooldown {
                                until,
                                kind: e.kind,
                            },
                        );
                    }
                    UpstreamKind::ModelUnsupported => {
                        st.cooldowns.insert(
                            (key.clone(), model.to_string()),
                            Cooldown {
                                until: Instant::now() + self.model_unsupported_cooldown,
                                kind: e.kind,
                            },
                        );
                    }
                    UpstreamKind::Upstream | UpstreamKind::Timeout | UpstreamKind::Provider => {
                        {
                            let h = st.health.entry(key.clone()).or_default();
                            h.err_count = h.err_count.saturating_add(1);
                            h.error_streak = h.error_streak.saturating_add(1);
                        }
                        st.cooldowns.insert(
                            (key.clone(), model.to_string()),
                            Cooldown {
                                until: Instant::now() + UPSTREAM_COOLDOWN,
                                kind: e.kind,
                            },
                        );
                    }
                    // 请求本身的问题 / 客户端取消：不怪号。
                    UpstreamKind::BadRequest | UpstreamKind::Canceled => {}
                },
            }
        }
        if !heal_tasks.is_empty() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let state = Arc::clone(&self.state);
                let notify = Arc::clone(&self.slot_notify);
                let heal_key = key;
                handle.spawn(async move {
                    let mut healed = false;
                    for fut in heal_tasks {
                        if fut.await {
                            healed = true;
                        }
                    }
                    if healed {
                        {
                            let mut st = state.lock().expect("lane state");
                            st.exhausted.remove(&heal_key);
                            if let Some(h) = st.health.get_mut(&heal_key) {
                                h.error_streak = 0;
                            }
                        }
                        notify.notify_waiters();
                    }
                });
            }
        }
        self.slot_notify.notify_waiters();
    }

    fn release_aborted(&self, credential: &Credential) {
        let key = credential.label.trim().to_lowercase();
        {
            let mut st = self.state.lock().expect("lane state");
            st.pop_inflight(&key);
        }
        self.slot_notify.notify_waiters();
    }

    fn switch_helps_on_upstream_error(&self) -> bool {
        true
    }
}

/// 给界面看的全貌。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneSnapshot {
    pub current: Option<String>,
    /// 名单里、此刻有来源给出凭证的号，按接力顺序。
    pub candidates: Vec<CandidateView>,
    /// 名单里、但此刻没有任何来源给出凭证的号（小写邮箱）。
    pub missing: Vec<String>,
    /// 有来源、但没进名单的号——「添加」弹窗列的就是它们。
    pub available: Vec<AvailableView>,
}

/// 名单外的一个号：够界面认出它是谁、从哪来。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableView {
    pub label: String,
    pub source: &'static str,
    pub pinned: bool,
    pub percent_used: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateView {
    pub label: String,
    pub source: &'static str,
    /// 用的是真机码（Cursor 正登着的号）。
    pub pinned: bool,
    /// 在「我的账号」里的 id；Cursor 登录号没有。
    pub stored_id: Option<String>,
    pub percent_used: Option<f64>,
    /// 实时健康分（0..=100）：综合额度裕度、连错熔断与并发负载。
    pub health_score: u8,
    /// 当前在途并发请求数。
    pub inflight: usize,
    /// 本次运行期累计成功次数。
    pub ok_count: u64,
    /// 本次运行期累计报错次数。
    pub err_count: u64,
    pub state: CandidateState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum CandidateState {
    Ready,
    Current,
    Exhausted { reason: String, retry_in_secs: u64 },
    QuotaLine,
    Cooled { models: Vec<String>, secs_left: u64 },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane::sources::ResolvedToken;
    use crate::normalized::Usage;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 假来源：固定候选；resolve 按标签给 token，或者按脚本失败。
    struct FakeSource {
        name: &'static str,
        candidates: Mutex<Vec<Candidate>>,
        fail: Mutex<HashMap<String, UpstreamError>>,
        resolves: AtomicUsize,
        invalidations: AtomicUsize,
    }

    impl FakeSource {
        fn new(name: &'static str, labels: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                name,
                candidates: Mutex::new(
                    labels
                        .iter()
                        .map(|l| Candidate {
                            label: l.to_string(),
                            kind: CandidateKind::CursorLogin,
                            pinned_machine_id: None,
                            quota: QuotaHint::default(),
                        })
                        .collect(),
                ),
                fail: Mutex::new(HashMap::new()),
                resolves: AtomicUsize::new(0),
                invalidations: AtomicUsize::new(0),
            })
        }
    }

    impl Source for FakeSource {
        fn name(&self) -> &'static str {
            self.name
        }
        fn candidates(&self) -> Vec<Candidate> {
            self.candidates.lock().unwrap().clone()
        }
        fn resolve<'a>(
            &'a self,
            c: &'a Candidate,
        ) -> BoxFuture<'a, Result<ResolvedToken, UpstreamError>> {
            Box::pin(async move {
                self.resolves.fetch_add(1, Ordering::SeqCst);
                if let Some(e) = self.fail.lock().unwrap().get(&c.label) {
                    return Err(e.clone());
                }
                Ok(ResolvedToken {
                    access_token: format!("tok-{}", c.label),
                    expires_at: None,
                })
            })
        }
        fn invalidate(&self, _label: &str) {
            self.invalidations.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn err(kind: UpstreamKind, status: u16) -> UpstreamError {
        UpstreamError::new(kind, status, format!("{} happened", kind.as_str()))
    }

    fn usage() -> Usage {
        Usage::default()
    }

    /// 把各来源此刻的号全部放进名单——这些测试考的是接力规则，不是名单。
    fn lane_of(sources: Vec<Arc<dyn Source>>) -> RelayLane {
        let labels: Vec<String> = sources
            .iter()
            .flat_map(|s| s.candidates())
            .map(|c| c.label)
            .collect();
        RelayLane::new(sources, Arc::new(Roster::in_memory(&labels)))
    }

    #[tokio::test]
    async fn only_enrolled_accounts_are_picked_or_listed_and_the_rest_are_available() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com", "c@x.com"]);
        let roster = Arc::new(Roster::in_memory(&["B@x.com", "gone@x.com"]));
        let lane = RelayLane::new(vec![src], roster.clone());

        let first = lane.acquire("m").await.unwrap();
        assert_eq!(first.label, "b@x.com", "只在名单里挑");
        lane.report(&first, "m", Outcome::Ok(&usage()));
        let snap = lane.snapshot();
        assert_eq!(snap.candidates.len(), 1);
        assert_eq!(snap.candidates[0].label, "b@x.com");
        assert_eq!(
            snap.missing,
            vec!["gone@x.com".to_string()],
            "名单里有、来源里没有的号要说出来"
        );
        let avail: Vec<&str> = snap.available.iter().map(|a| a.label.as_str()).collect();
        assert_eq!(avail, vec!["a@x.com", "c@x.com"], "名单外的号列成可添加");

        // 加进来立刻生效，不用重建 lane。
        roster.add("a@x.com").unwrap();
        assert_eq!(lane.snapshot().candidates.len(), 2);
        // 移出当前号：接力到还在名单里的那个，状态也忘掉。
        lane.report(
            &lane.acquire("m").await.unwrap(),
            "m",
            Outcome::Err(&err(UpstreamKind::RateLimit, 429)),
        );
        roster.remove("b@x.com").unwrap();
        lane.forget("b@x.com");
        assert_eq!(lane.snapshot().current, None, "移出的号不再是当前号");
        assert_eq!(lane.acquire("m").await.unwrap().label, "a@x.com");
        roster.add("b@x.com").unwrap();
        assert!(
            !matches!(
                lane.snapshot()
                    .candidates
                    .iter()
                    .find(|c| c.label == "b@x.com")
                    .unwrap()
                    .state,
                CandidateState::Cooled { .. }
            ),
            "加回来是干净状态"
        );
    }

    #[tokio::test]
    async fn a_channel_lane_only_relays_its_own_members() {
        use crate::lane::roster::{ChannelMembers, Member};
        let src = FakeSource::new("claude", &["a@x.com", "b@x.com", "c@x.com"]);
        for (i, c) in src.candidates.lock().unwrap().iter_mut().enumerate() {
            c.kind = CandidateKind::Subscription {
                channel: "claude",
                id: format!("acc-{i}"),
            };
        }
        let members = Arc::new(ChannelMembers::new(vec![
            Member {
                id: "acc-1".into(),
                label: "b@x.com".into(),
            },
            Member {
                id: "acc-9".into(),
                label: "Gone@x.com".into(),
            },
        ]));
        let lane = RelayLane::new(vec![src], Arc::new(Roster::bound(members.clone())));
        assert!(lane.has_candidates());
        assert_eq!(lane.acquire("m").await.unwrap().label, "b@x.com");
        let snap = lane.snapshot();
        assert_eq!(snap.candidates.len(), 1);
        assert_eq!(snap.missing, vec!["gone@x.com".to_string()]);
        let avail: Vec<&str> = snap.available.iter().map(|a| a.label.as_str()).collect();
        assert_eq!(avail, vec!["a@x.com", "c@x.com"], "平台里别的号列成可添加");

        members.replace(vec![]);
        assert!(!lane.has_candidates());
        let e = lane.acquire("m").await.unwrap_err();
        assert_eq!(e.status, 503);
        assert!(e.message.contains("还没有账号"), "{}", e.message);
        members.replace(vec![Member {
            id: "acc-9".into(),
            label: "gone@x.com".into(),
        }]);
        let e = lane.acquire("m").await.unwrap_err();
        assert!(e.message.contains("1 个号此刻都用不了"), "{}", e.message);
    }

    #[tokio::test]
    async fn an_empty_roster_says_so_instead_of_blaming_login_state() {
        let src = FakeSource::new("fake", &["a@x.com"]);
        let lane = RelayLane::new(vec![src], Arc::new(Roster::in_memory::<&str>(&[])));
        let e = lane.acquire("m").await.unwrap_err();
        assert_eq!(e.status, 503);
        assert!(e.message.contains("号池是空的"), "{}", e.message);
        assert_eq!(lane.snapshot().available.len(), 1);
    }

    #[tokio::test]
    async fn sticks_to_the_first_account_that_works() {
        let src = FakeSource::new("fake", &["A@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]);
        let c1 = lane.acquire("m").await.unwrap();
        assert_eq!(c1.label, "a@x.com", "标签统一成小写");
        assert_eq!(c1.access_token, "tok-a@x.com");
        lane.report(&c1, "m", Outcome::Ok(&usage()));
        let c2 = lane.acquire("m").await.unwrap();
        lane.report(&c2, "m", Outcome::Ok(&usage()));
        let c3 = lane.acquire("other-model").await.unwrap();
        lane.report(&c3, "other-model", Outcome::Ok(&usage()));
        assert_eq!(c2.label, "a@x.com");
        assert_eq!(c3.label, "a@x.com", "换模型也粘住同一个号");
        assert_eq!(lane.snapshot().current.as_deref(), Some("a@x.com"));
    }

    #[tokio::test]
    async fn quota_exhaustion_relays_to_the_next_account_and_makes_it_current() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com", "c@x.com"]);
        let lane = lane_of(vec![src]);
        let a = lane.acquire("m").await.unwrap();
        lane.report(&a, "m", Outcome::Err(&err(UpstreamKind::Quota, 402)));
        let b = lane.acquire("m").await.unwrap();
        assert_eq!(b.label, "b@x.com");
        lane.report(&b, "m", Outcome::Ok(&usage()));
        assert_eq!(
            lane.snapshot().current.as_deref(),
            Some("b@x.com"),
            "接力后当前号变了"
        );
        // a 耗尽了，任何模型都不会再回到它。
        let bz = lane.acquire("z").await.unwrap();
        assert_eq!(bz.label, "b@x.com");
        lane.report(&bz, "z", Outcome::Ok(&usage()));
        let snap = lane.snapshot();
        assert!(matches!(
            snap.candidates[0].state,
            CandidateState::Exhausted { .. }
        ));
        assert_eq!(snap.candidates[1].state, CandidateState::Current);
        assert_eq!(snap.candidates[2].state, CandidateState::Ready);
    }

    #[tokio::test]
    async fn auth_and_forbidden_also_count_as_exhausted() {
        for kind in [UpstreamKind::Auth, UpstreamKind::Forbidden] {
            let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
            let lane = lane_of(vec![src]);
            let a = lane.acquire("m").await.unwrap();
            lane.report(&a, "m", Outcome::Err(&err(kind, 401)));
            assert_eq!(lane.acquire("m").await.unwrap().label, "b@x.com");
        }
    }

    #[tokio::test]
    async fn rate_limit_detours_for_that_model_only_and_keeps_the_current_account() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]);
        let a = lane.acquire("claude").await.unwrap();
        lane.report(&a, "claude", Outcome::Ok(&usage()));
        lane.report(
            &a,
            "claude",
            Outcome::Err(&err(UpstreamKind::RateLimit, 429)),
        );
        assert_eq!(
            lane.acquire("claude").await.unwrap().label,
            "b@x.com",
            "这个模型绕行"
        );
        assert_eq!(
            lane.acquire("auto").await.unwrap().label,
            "a@x.com",
            "别的模型照旧用当前号"
        );
        assert_eq!(
            lane.snapshot().current.as_deref(),
            Some("a@x.com"),
            "当前号没变"
        );
        let snap = lane.snapshot();
        assert!(matches!(
            &snap.candidates[0].state,
            CandidateState::Cooled { models, .. } if models == &vec!["claude".to_string()]
        ));
    }

    #[tokio::test]
    async fn every_account_cooling_is_a_429_with_the_soonest_reset_not_a_503() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]);
        let a = lane.acquire("m").await.unwrap();
        lane.report(&a, "m", Outcome::Err(&err(UpstreamKind::RateLimit, 429)));
        let b = lane.acquire("m").await.unwrap();
        lane.report(&b, "m", Outcome::Err(&err(UpstreamKind::RateLimit, 429)));
        let e = lane.acquire("m").await.unwrap_err();
        assert_eq!(e.kind, UpstreamKind::RateLimit, "{}", e.message);
        assert_eq!(e.status, 429);
        let secs = e.retry_after_secs().unwrap();
        assert!((1..=60).contains(&secs), "{secs}");

        // 有一个号是真耗尽（鉴权 / 额度）：那就不是一次会自己好的限流，仍然是 503。
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]);
        let a = lane.acquire("m").await.unwrap();
        lane.report(&a, "m", Outcome::Err(&err(UpstreamKind::Auth, 401)));
        let b = lane.acquire("m").await.unwrap();
        lane.report(&b, "m", Outcome::Err(&err(UpstreamKind::RateLimit, 429)));
        let e = lane.acquire("m").await.unwrap_err();
        assert_eq!(e.status, 503);
    }

    #[tokio::test]
    async fn a_success_clears_that_models_cooldown() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]);
        let a = lane.acquire("m").await.unwrap();
        lane.report(&a, "m", Outcome::Err(&err(UpstreamKind::RateLimit, 429)));
        assert_eq!(lane.acquire("m").await.unwrap().label, "b@x.com");
        // 外部又用 a 对 m 成功了（比如手动 set_current 后）：冷却解除。
        lane.report(&a, "m", Outcome::Ok(&usage()));
        assert_eq!(lane.acquire("m").await.unwrap().label, "a@x.com");
    }

    #[tokio::test]
    async fn cooldowns_and_exhaustion_expire_on_their_own() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]).with_timings(
            Duration::from_millis(20),
            Duration::from_millis(20),
            Duration::from_millis(20),
        );
        let a = lane.acquire("m").await.unwrap();
        lane.report(&a, "m", Outcome::Err(&err(UpstreamKind::Quota, 402)));
        let b1 = lane.acquire("m").await.unwrap();
        assert_eq!(b1.label, "b@x.com");
        lane.report(&b1, "m", Outcome::Ok(&usage()));
        tokio::time::sleep(Duration::from_millis(30)).await;
        // a 的耗尽到点了，但当前号已经是 b 且 b 还好，继续 b——接力不回头。
        let b2 = lane.acquire("m").await.unwrap();
        assert_eq!(b2.label, "b@x.com");
        lane.report(&b2, "m", Outcome::Ok(&usage()));
        // 直到 b 也不行了，a 作为「又可用了」的候选被重新接上。
        let b = lane.acquire("m").await.unwrap();
        lane.report(&b, "m", Outcome::Err(&err(UpstreamKind::Quota, 402)));
        assert_eq!(lane.acquire("m").await.unwrap().label, "a@x.com");
    }

    #[tokio::test]
    async fn provider_and_bad_request_errors_do_not_blame_the_account() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]);
        let a = lane.acquire("m").await.unwrap();
        lane.report(&a, "m", Outcome::Ok(&usage()));
        for kind in [UpstreamKind::BadRequest, UpstreamKind::Canceled] {
            let cur = lane.acquire("m").await.unwrap();
            assert_eq!(cur.label, "a@x.com");
            lane.report(&cur, "m", Outcome::Err(&err(kind, 400)));
        }
        let after = lane.acquire("m").await.unwrap();
        assert_eq!(after.label, "a@x.com");
        lane.report(&after, "m", Outcome::Ok(&usage()));

        // 上游 5xx / 504 超时 / 529：不标 Exhausted、不改当前号，但对该模型短暂绕行以便同次请求重试下一个号。
        assert!(lane.switch_helps_on_upstream_error());
        let first = lane.acquire("m").await.unwrap();
        lane.report(&first, "m", Outcome::Err(&err(UpstreamKind::Upstream, 502)));
        let detour = lane.acquire("m").await.unwrap();
        assert_eq!(detour.label, "b@x.com", "502 绕行到池内下一个号");
        lane.report(&detour, "m", Outcome::Ok(&usage()));
        assert_eq!(
            lane.snapshot().current.as_deref(),
            Some("a@x.com"),
            "当前号不变"
        );
        let other_model = lane.acquire("other").await.unwrap();
        assert_eq!(other_model.label, "a@x.com", "其他模型仍用当前号");
        lane.report(&other_model, "other", Outcome::Ok(&usage()));
    }

    #[tokio::test]
    async fn resolve_failure_falls_through_to_the_next_candidate_and_marks_account_faults() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        src.fail
            .lock()
            .unwrap()
            .insert("a@x.com".into(), err(UpstreamKind::Auth, 401));
        let lane = lane_of(vec![src.clone()]);
        let c = lane.acquire("m").await.unwrap();
        assert_eq!(c.label, "b@x.com");
        assert_eq!(src.resolves.load(Ordering::SeqCst), 2);
        let snap = lane.snapshot();
        assert!(
            matches!(snap.candidates[0].state, CandidateState::Exhausted { .. }),
            "刷不出 token 的号记成耗尽"
        );
        // 下一次直接跳过 a，不再白试。
        lane.acquire("m").await.unwrap();
        assert_eq!(src.resolves.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn when_every_candidate_fails_the_last_error_comes_back() {
        let src = FakeSource::new("fake", &["a@x.com"]);
        src.fail
            .lock()
            .unwrap()
            .insert("a@x.com".into(), err(UpstreamKind::Upstream, 502));
        let lane = lane_of(vec![src]);
        let e = lane.acquire("m").await.unwrap_err();
        assert_eq!(e.kind, UpstreamKind::Upstream);
        assert_eq!(e.status, 502);
    }

    #[tokio::test]
    async fn enrolled_but_absent_accounts_are_a_clear_503() {
        // 名单里有号，但来源一个都给不出来（Cursor 登出了、refresh 丢了）。
        let lane = RelayLane::new(
            vec![FakeSource::new("fake", &[])],
            Arc::new(Roster::in_memory(&["a@x.com"])),
        );
        let e = lane.acquire("m").await.unwrap_err();
        assert_eq!(e.status, 503);
        assert!(
            e.message.contains("1 个号此刻都拿不到凭证"),
            "{}",
            e.message
        );
        assert_eq!(lane.snapshot().missing, vec!["a@x.com".to_string()]);
    }

    #[tokio::test]
    async fn all_blocked_explains_each_account() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]);
        let a = lane.acquire("m").await.unwrap();
        lane.report(&a, "m", Outcome::Err(&err(UpstreamKind::Quota, 402)));
        let b = lane.acquire("m").await.unwrap();
        lane.report(&b, "m", Outcome::Err(&err(UpstreamKind::RateLimit, 429)));
        let e = lane.acquire("m").await.unwrap_err();
        assert_eq!(e.status, 503);
        assert!(e.message.contains("a@x.com 已耗尽"), "{}", e.message);
        assert!(
            e.message.contains("b@x.com 对 m rate_limit"),
            "{}",
            e.message
        );
        // 换个模型 b 就能用。
        assert_eq!(lane.acquire("other").await.unwrap().label, "b@x.com");
    }

    #[tokio::test]
    async fn quota_hint_from_a_snapshot_skips_the_account_proactively() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        src.candidates.lock().unwrap()[0].quota = QuotaHint {
            percent_used: Some(100.0),
            exhausted: true,
            third_party_included: None,
        };
        let lane = lane_of(vec![src]);
        assert_eq!(lane.acquire("m").await.unwrap().label, "b@x.com");
        assert_eq!(
            lane.snapshot().candidates[0].state,
            CandidateState::QuotaLine
        );
    }

    #[tokio::test]
    async fn the_same_account_from_two_sources_is_deduped_with_the_first_source_winning() {
        let login = FakeSource::new("cursor_login", &["Me@x.com"]);
        login.candidates.lock().unwrap()[0].pinned_machine_id = Some("m".repeat(64));
        let stored = FakeSource::new("stored", &["me@x.com", "other@x.com"]);
        stored.candidates.lock().unwrap()[0].quota = QuotaHint {
            percent_used: Some(40.0),
            exhausted: false,
            third_party_included: Some(true),
        };
        let lane = lane_of(vec![login.clone(), stored.clone()]);
        let snap = lane.snapshot();
        assert_eq!(snap.candidates.len(), 2, "同一个号只出现一次");
        assert_eq!(snap.candidates[0].source, "cursor_login");
        assert!(
            snap.candidates[0].pinned,
            "以 Cursor 登录那份为准（真机码）"
        );
        assert_eq!(
            snap.candidates[0].percent_used,
            Some(40.0),
            "但用量线索从托管那份合并过来"
        );
        let c = lane.acquire("m").await.unwrap();
        assert_eq!(c.access_token, "tok-me@x.com");
        assert!(c.identity.machine_id == "m".repeat(64), "凭证用的是真机码");
        assert_eq!(login.resolves.load(Ordering::SeqCst), 1);
        assert_eq!(stored.resolves.load(Ordering::SeqCst), 0, "没去碰托管那份");
    }

    #[tokio::test]
    async fn reset_and_set_current_are_honoured() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]);
        let a = lane.acquire("m").await.unwrap();
        lane.report(&a, "m", Outcome::Err(&err(UpstreamKind::Quota, 402)));
        assert_eq!(lane.acquire("m").await.unwrap().label, "b@x.com");
        lane.reset();
        lane.set_current("A@x.com");
        assert_eq!(lane.acquire("m").await.unwrap().label, "a@x.com");
    }

    #[test]
    fn snapshot_serialises_for_the_ui() {
        let v = serde_json::to_value(CandidateState::Cooled {
            models: vec!["m".into()],
            secs_left: 3,
        })
        .unwrap();
        assert_eq!(v["kind"], "cooled");
        assert_eq!(v["secsLeft"], 3, "字段按前端习惯 camelCase");
        assert_eq!(
            serde_json::to_value(CandidateState::Current).unwrap()["kind"],
            "current"
        );
    }

    #[tokio::test]
    async fn quota_reset_at_ms_in_future_is_honoured_instead_of_fixed_exhausted_ttl() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]);
        let a = lane.acquire("m").await.unwrap();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        // 重置时刻设在 2 小时后，不应被硬编码成 30 分钟 EXHAUSTED_TTL。
        let quota_err = err(UpstreamKind::Quota, 402).with_reset_at_ms(now_ms + 2 * 3_600_000);
        lane.report(&a, "m", Outcome::Err(&quota_err));
        let snap = lane.snapshot();
        match &snap.candidates[0].state {
            CandidateState::Exhausted { retry_in_secs, .. } => {
                assert!(
                    *retry_in_secs > 3_600 && *retry_in_secs <= 2 * 3_600 + 5,
                    "应按 reset_at_ms 设 2 小时左右，而非固定 1800s：{retry_in_secs}"
                );
            }
            other => panic!("expected Exhausted, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn concurrent_in_flight_requests_spread_across_idle_accounts_without_changing_sticky_current(
    ) {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com", "c@x.com"]);
        let lane = lane_of(vec![src]);

        // 第一个请求建立粘性当前号 a@x.com 并保持在途（尚未 report）。
        let r1 = lane.acquire("m").await.unwrap();
        assert_eq!(r1.label, "a@x.com");
        assert_eq!(lane.snapshot().current.as_deref(), Some("a@x.com"));

        // 并发到达的第 2、3 个请求分流到空闲的 b@x.com、c@x.com，且不覆盖 current。
        let r2 = lane.acquire("m").await.unwrap();
        let r3 = lane.acquire("m").await.unwrap();
        assert_eq!(r2.label, "b@x.com");
        assert_eq!(r3.label, "c@x.com");
        assert_eq!(lane.snapshot().current.as_deref(), Some("a@x.com"));

        // r1 结束后，a@x.com 重新空闲，新请求回到粘性当前号 a@x.com。
        lane.report(&r1, "m", Outcome::Ok(&usage()));
        let r4 = lane.acquire("m").await.unwrap();
        assert_eq!(r4.label, "a@x.com");

        lane.report(&r2, "m", Outcome::Ok(&usage()));
        lane.report(&r3, "m", Outcome::Ok(&usage()));
        lane.report(&r4, "m", Outcome::Ok(&usage()));
    }

    #[tokio::test]
    async fn auth_failure_invalidates_source_token_cache() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src.clone()]);
        let a = lane.acquire("m").await.unwrap();
        assert_eq!(src.invalidations.load(Ordering::SeqCst), 0);
        lane.report(&a, "m", Outcome::Err(&err(UpstreamKind::Auth, 401)));
        assert_eq!(
            src.invalidations.load(Ordering::SeqCst),
            1,
            "401 鉴权失败应通知来源驱逐旧 token 缓存"
        );
    }

    #[tokio::test]
    async fn acquire_preferred_hits_sticky_and_excludes_failed_without_leaking_inflight() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com", "c@x.com"]);
        let lane = lane_of(vec![src]);

        let c1 = lane
            .acquire_preferred("auto", Some("c@x.com"), &[])
            .await
            .unwrap();
        assert_eq!(c1.label, "c@x.com");

        let c2 = lane
            .acquire_preferred(
                "auto",
                Some("c@x.com"),
                &["c@x.com".to_string(), "a@x.com".to_string()],
            )
            .await
            .unwrap();
        assert_eq!(c2.label, "b@x.com");

        // 只做两次真实 acquire_preferred，绝不能在 a@x.com 上留下幽灵 inflight 计数
        {
            let st = lane.state.lock().unwrap();
            assert_eq!(st.inflight_count("a@x.com"), 0);
            assert_eq!(st.inflight_count("b@x.com"), 1);
            assert_eq!(st.inflight_count("c@x.com"), 1);
        }

        lane.report(&c1, "auto", Outcome::Ok(&usage()));
        lane.report(&c2, "auto", Outcome::Ok(&usage()));

        let st = lane.state.lock().unwrap();
        assert_eq!(st.inflight_count("b@x.com"), 0);
        assert_eq!(st.inflight_count("c@x.com"), 0);
    }

    #[tokio::test]
    async fn max_inflight_waits_for_slot_release_then_immediately_succeeds() {
        let src = FakeSource::new("fake", &["a@x.com"]);
        let lane = Arc::new(
            lane_of(vec![src])
                .with_max_inflight(2)
                .with_concurrency_wait(Duration::from_secs(2)),
        );

        let c1 = lane.acquire("m").await.unwrap();
        let c2 = lane.acquire("m").await.unwrap();
        assert_eq!(c1.label, "a@x.com");
        assert_eq!(c2.label, "a@x.com");

        let lane_waiter = lane.clone();
        let waiter = tokio::spawn(async move { lane_waiter.acquire("m").await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            !waiter.is_finished(),
            "单号并发已达上限 2 时，第 3 个请求应排队等待而非穿透或立即报错"
        );

        lane.report(&c1, "m", Outcome::Ok(&usage()));
        let c3 = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("释放槽位后应立即唤醒等待者")
            .unwrap()
            .unwrap();
        assert_eq!(c3.label, "a@x.com");

        lane.report(&c2, "m", Outcome::Ok(&usage()));
        lane.report(&c3, "m", Outcome::Ok(&usage()));
    }

    #[tokio::test]
    async fn max_inflight_spills_over_to_second_account_automatically() {
        let src = FakeSource::new("fake", &["a@x.com", "b@x.com"]);
        let lane = lane_of(vec![src]).with_max_inflight(1);

        let c1 = lane.acquire("m").await.unwrap();
        assert_eq!(c1.label, "a@x.com");

        // 即使指定了 preferred_label = a@x.com 且当前粘性号是 a@x.com，因 a 已满 1 槽位，自动溢流到 b@x.com
        let c2 = lane
            .acquire_preferred("m", Some("a@x.com"), &[])
            .await
            .unwrap();
        assert_eq!(c2.label, "b@x.com");

        lane.report(&c1, "m", Outcome::Ok(&usage()));
        lane.report(&c2, "m", Outcome::Ok(&usage()));
        assert_eq!(
            lane.snapshot().current.as_deref(),
            Some("a@x.com"),
            "临时并发溢流不应改写粘性当前号"
        );
    }

    #[tokio::test]
    async fn max_inflight_returns_429_rate_limit_when_wait_times_out() {
        let src = FakeSource::new("fake", &["a@x.com"]);
        let lane = lane_of(vec![src])
            .with_max_inflight(1)
            .with_concurrency_wait(Duration::from_millis(80));

        let c1 = lane.acquire("m").await.unwrap();
        assert_eq!(c1.label, "a@x.com");

        let err = lane.acquire("m").await.unwrap_err();
        assert_eq!(err.status, 429);
        assert_eq!(err.kind, UpstreamKind::RateLimit);
        assert!(err.message.contains("并发已满"), "{}", err.message);
        assert!(err.retry_after_secs().is_some());

        lane.report(&c1, "m", Outcome::Ok(&usage()));
    }

    #[tokio::test]
    async fn mixed_pool_detours_third_party_models_to_legacy_included_quota_without_blocking_x_only(
    ) {
        // 混合池：x_sub@x.com 是当前粘性号（X 订阅，第三方模型扣预充值），legacy@x.com 是旧版 Pro（含免费 API 桶）
        let src = FakeSource::new("stored", &["x_sub@x.com", "legacy@x.com"]);
        {
            let mut cands = src.candidates.lock().unwrap();
            cands[0].quota = QuotaHint {
                percent_used: Some(15.0),
                exhausted: false,
                third_party_included: Some(false),
            };
            cands[1].quota = QuotaHint {
                percent_used: Some(30.0),
                exhausted: false,
                third_party_included: Some(true),
            };
        }
        let lane = lane_of(vec![src.clone()]);

        // 1) Grok / Composer 第一方模型走当前粘性号 x_sub@x.com
        let g = lane.acquire("grok-4.7").await.unwrap();
        assert_eq!(g.label, "x_sub@x.com");
        lane.report(&g, "grok-4.7", Outcome::Ok(&usage()));

        // 2) Claude / Gemini 第三方模型自动绕行到含免费 API 额度的 legacy@x.com，且不篡改粘性号
        let c = lane.acquire("claude-4.5-sonnet").await.unwrap();
        assert_eq!(c.label, "legacy@x.com");
        lane.report(&c, "claude-4.5-sonnet", Outcome::Ok(&usage()));
        assert_eq!(lane.snapshot().current.as_deref(), Some("x_sub@x.com"));

        // 3) 若池内所有旧版号 API 桶都已打满（全是 Some(false)），不阻断请求，回退由 X 订阅号正常承接
        src.candidates.lock().unwrap()[1].quota.third_party_included = Some(false);
        let fallback = lane.acquire("claude-4.5-sonnet").await.unwrap();
        assert_eq!(fallback.label, "x_sub@x.com");
        lane.report(&fallback, "claude-4.5-sonnet", Outcome::Ok(&usage()));
    }

    #[tokio::test]
    async fn health_scored_selection_prefers_higher_headroom_and_exponentially_backs_off_429() {
        let src = FakeSource::new("stored", &["heavy@x.com", "fresh@x.com"]);
        {
            let mut cands = src.candidates.lock().unwrap();
            cands[0].quota.percent_used = Some(92.0);
            cands[1].quota.percent_used = Some(12.0);
        }
        let lane = lane_of(vec![src]).with_timings(
            Duration::from_secs(10),
            Duration::from_secs(60),
            Duration::from_secs(60),
        );

        // 首次选号优先挑额度裕度更高、健康分更高的 fresh@x.com（100 分 vs heavy 的 ~80 分）
        let c1 = lane.acquire("m").await.unwrap();
        assert_eq!(c1.label, "fresh@x.com");
        lane.report(&c1, "m", Outcome::Ok(&usage()));

        let snap1 = lane.snapshot();
        let fresh_v = snap1
            .candidates
            .iter()
            .find(|c| c.label == "fresh@x.com")
            .unwrap();
        assert_eq!(fresh_v.health_score, 100);
        assert_eq!(fresh_v.ok_count, 1);
        assert_eq!(fresh_v.err_count, 0);

        // 连续两次 429 触发指数退避（第 1 次 ~10s，第 2 次 ~20s）且健康分下降
        let rl = UpstreamError::new(UpstreamKind::RateLimit, 429, "rate limited");
        lane.report(&c1, "m", Outcome::Err(&rl));
        let secs_1 = match &lane
            .snapshot()
            .candidates
            .iter()
            .find(|c| c.label == "fresh@x.com")
            .unwrap()
            .state
        {
            CandidateState::Cooled { secs_left, .. } => *secs_left,
            other => panic!("expected cooled, got {other:?}"),
        };
        assert!(secs_1 <= 10);

        lane.report(&c1, "m", Outcome::Err(&rl));
        let secs_2 = match &lane
            .snapshot()
            .candidates
            .iter()
            .find(|c| c.label == "fresh@x.com")
            .unwrap()
            .state
        {
            CandidateState::Cooled { secs_left, .. } => *secs_left,
            other => panic!("expected cooled, got {other:?}"),
        };
        assert!(
            secs_2 > secs_1,
            "second 429 should double backoff: {secs_1} -> {secs_2}"
        );
    }
}
