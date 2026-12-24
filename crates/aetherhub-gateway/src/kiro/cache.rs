//! Kiro 提示词缓存的预测。
//!
//! Kiro 不报缓存：流里没有 `tokenUsage`，只有 `contextUsageEvent`（上下文占比）和
//! `meteringEvent`（这次花了多少 credits）。缓存是真的在发生，只是看不见。账本和客户端
//! （Claude Code 靠 `cache_read_input_tokens` 显示命中）需要一个数，这里按实测出来的规则预测。
//! 实测都是用 credits 当尺子：同一个请求发两遍，第二遍比冷的便宜多少。
//!
//! **两家的规则不一样。**
//!
//! Claude（2026-11-01 量过 haiku-4.5、sonnet-4.5、sonnet-5、opus-4.8、opus-5、opus-5.5，规则一样、数不一样）：
//! - 上游只在两种边界上存、读缓存：**整个请求的末尾**（下一轮请求把它整个当前缀）和**第一条消息之后**
//!   （系统提示词那条）。读的时候，边界之后到请求末尾的这段「尾部」得足够短，超过一个限度就一点也读不到，
//!   中间线性地少。限度是每个型号自己的（单位是上游报的 token，见 [`TailLimit`]）：
//!   haiku-4.5 / sonnet-4.5 约 250 读满、1600 读不到；sonnet-5 / opus-5 / opus-4.8 约 250 读满、3000 读不到；
//!   opus-5.5 长得多，600 读满、10000 读不到（它读到时折扣也深得多：价格只有冷请求的 0.34~0.38，别的是 0.55~0.6）。
//!   - 对话长一轮、尾部是一小条工具结果或追问：命中上一轮请求的整个前缀。
//!   - 新来的那条工具结果有几千 token（读了个大文件）：**一点缓存都读不到**，整个请求按冷的计费；
//!     下一轮结果又小了，再接上这一轮的末尾，整段前缀（连同那个大结果）照常命中。
//!   - 同样的历史换个当前消息、或者别的会话共用同一份系统提示词：只命中第一条消息那一段，
//!     而且要它后面的内容总共不超过上面那个长度（后面跟了 1.8k token 的小消息就一点也读不到）。
//! - 缓存键里有工具声明；工具变了，整条都不命中。按消息整条匹配，一条消息里改一个字，这条和后面的全部不命中。
//! - conversationId 不影响命中。
//! - 命中一次就续期，空闲约 5 分钟失效（4 分钟还命中，7 分钟没了；每 4 分钟碰一次可以一直活着）。
//!
//! gpt-5.6（luna 量过）：普通的前缀缓存。尾部再长也照样读到前缀，没有上面的限制；
//! 但缓存按 conversationId 路由，同样的内容换一个会话号一个 token 都命不中。空闲 25 分钟还命中（比 Claude 久得多）。
//!
//! 没量过的模型不预测。显式的 `cachePoint` / `clientCacheConfig` 试过，上游不理，所以不发。
//!
//! 这是**预测**，不是上游报的数：用一个进程里的小表记住最近发过什么，下一次请求和它比。
//! 前缀有多少 token，优先用那个请求发出去时上游报的总输入（对话长一轮时前缀就是它的整个），
//! 没有才按字符数摊——中文一个字符约一个 token，英文代码四五个字符才一个，字符数摊出来的尾部会差好几倍。
//! 表按（账号, 模型）分开，因为缓存是上游按账号 / 模型维护的；进程重启后表是空的，
//! 第一个请求会被当成冷请求（真实的上游缓存可能还热着，所以重启后短时间内是低估）。
use serde_json::Value;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Claude：一次命中续期这么久；超过就当缓存没了（实测 4 分钟还命中，7 分钟没了）。
pub(super) const CLAUDE_TTL: Duration = Duration::from_secs(5 * 60);
/// gpt-5.6：luna 上量过，空闲 10、15、25 分钟都还命中，真实寿命更长；这里取量到过的 25 分钟，
/// 宁可少报也不多报。
pub(super) const GPT_TTL: Duration = Duration::from_secs(25 * 60);
/// 每个（账号, 模型）最多记这么多条请求（并行会话、子 agent 各有各的，一个会话每一轮占一条）。
const ENTRIES_PER_SCOPE: usize = 48;
/// 最多同时记这么多个（账号, 模型）。
const MAX_SCOPES: usize = 64;

/// Claude 读缓存的尾部长度限制（单位是上游报的 token）：尾部不超过 `full` 读满，到 `none` 一点也读不到，中间线性地少。
/// 每个型号不一样，都是拿 credits 当尺子量的（" hello" 重复和中文日志两种填充得到同样的曲线）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TailLimit {
    full: u32,
    none: u32,
}

impl TailLimit {
    /// haiku-4.5（量全了曲线）；sonnet-4.5 量过 50 对 5000 token。没量过的 Claude 型号也按这个最保守的。
    pub(super) const OLD: TailLimit = TailLimit {
        full: 250,
        none: 1_600,
    };
    /// sonnet-5、opus-5、opus-4.8：250 token 以内读满，2k 多 token 只剩一小半，3k 以上读不到。
    pub(super) const NEWER: TailLimit = TailLimit {
        full: 250,
        none: 3_000,
    };
    /// opus-5.5：长得多，600 token 以内读满，6k token 还读到三成多，11k 以上读不到。
    pub(super) const OPUS_5_5: TailLimit = TailLimit {
        full: 600,
        none: 10_000,
    };

    /// 尾部有 `tail_tokens` 个 token 时，读得到的前缀占几成。
    fn factor(self, tail_tokens: u32) -> f32 {
        if tail_tokens <= self.full {
            1.0
        } else if tail_tokens >= self.none {
            0.0
        } else {
            (self.none - tail_tokens) as f32 / (self.none - self.full) as f32
        }
    }

    fn of(model: &str) -> TailLimit {
        match model {
            "claude-opus-5.5" => TailLimit::OPUS_5_5,
            "claude-sonnet-5" | "claude-opus-5" | "claude-opus-4.8" => TailLimit::NEWER,
            _ => TailLimit::OLD,
        }
    }
}

/// 一次请求发给 Kiro 的内容，按缓存键的顺序摊开。
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Chain {
    /// 工具声明的指纹。它在整条前缀的最前面。
    tools: u64,
    /// 每条消息的指纹（history 在前，当前这条在最后）。
    messages: Vec<u64>,
    /// 工具声明占的字符数，以及每条消息各占的字符数，用来把 token 按比例摊给前缀。
    tools_weight: usize,
    weights: Vec<usize>,
}

fn fingerprint(v: &Value) -> (u64, usize) {
    let text = v.to_string();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    (h.finish(), text.chars().count())
}

impl Chain {
    /// 从 [`build_body`](super::build_body) 的产物取。工具只挂在当前消息上、history 里没有，
    /// 上一次的当前消息（带工具）下一次进 history（不带）要算同一条，所以哈希前先把工具摘掉。
    pub(super) fn of(body: &Value) -> Chain {
        let state = &body["conversationState"];
        let mut messages = Vec::new();
        let mut weights = Vec::new();
        let mut tools = Value::Null;

        let mut take = |m: &Value, is_current: bool, tools: &mut Value| {
            let mut m = m.clone();
            if let Some(ctx) = m
                .pointer_mut("/userInputMessage/userInputMessageContext")
                .and_then(Value::as_object_mut)
            {
                if let Some(t) = ctx.remove("tools") {
                    if is_current {
                        *tools = t;
                    }
                }
            }
            let (fp, w) = fingerprint(&m);
            messages.push(fp);
            weights.push(w);
        };
        if let Some(history) = state["history"].as_array() {
            for m in history {
                take(m, false, &mut tools);
            }
        }
        take(&state["currentMessage"], true, &mut tools);
        let (tools_fp, tools_weight) = if tools.is_null() {
            (0, 0)
        } else {
            fingerprint(&tools)
        };
        Chain {
            tools: tools_fp,
            messages,
            tools_weight,
            weights,
        }
    }

    fn total_weight(&self) -> usize {
        self.tools_weight + self.weights.iter().sum::<usize>()
    }

    /// 前 `n` 条消息（连同工具）占整个请求的比例。
    fn share_of_first(&self, n: usize) -> f32 {
        let total = self.total_weight().max(1);
        let cached = self.tools_weight + self.weights.iter().take(n).sum::<usize>();
        (cached as f32 / total as f32).clamp(0.0, 1.0)
    }
}

/// 缓存归在谁名下，以及这个模型的缓存按哪套规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Scope {
    key: String,
    /// Claude：只认两种边界，且尾部有长度限制（见模块文档）。gpt：普通的前缀缓存，`None`。
    tail: Option<TailLimit>,
    /// 空闲多久之后当缓存没了。
    ttl: Duration,
}

/// 缓存归在谁名下。`None` 表示这个模型没有量过缓存，不预测（账本里写 0 比写一个猜的数诚实）。
///
/// - Claude：只认内容。同一个号、同一个模型，换一个 conversationId 照样命中（实测）。
/// - gpt：上游按 conversationId 路由缓存。同样的内容换一个会话号，一个 token 都命不中；
///   会话号不变才有约 90% 的折扣（2026-11-01 用 meteringEvent 的 credits 量过）。
///   网关给同一个会话每一轮算同一个会话号（见 `inbound::parse::conversation_key`），所以这里把它算进键里。
pub(super) fn scope_of(account: &str, model: &str, conversation: &str) -> Option<Scope> {
    let account = account.trim().to_ascii_lowercase();
    if model.starts_with("claude-") {
        Some(Scope {
            key: format!("{account}|{model}"),
            tail: Some(TailLimit::of(model)),
            ttl: CLAUDE_TTL,
        })
    } else if model.starts_with("gpt-") {
        Some(Scope {
            key: format!("{account}|{model}|{conversation}"),
            tail: None,
            ttl: GPT_TTL,
        })
    } else {
        None
    }
}

/// 一次请求的预测：边界之前的前缀有多大，以及这个模型读缓存有没有尾部长度限制。
/// 真正读到多少 token 要等知道总输入（`contextUsageEvent` 回来）才算得出，见 [`Prediction::read_tokens`]。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct Prediction {
    /// 前缀占整个输入的比例，按字符数摊的（中文和英文的字符密度差好几倍，只在没有实测值时用）。
    pub(super) share: f32,
    /// 前缀的 token 数。上一个请求上游报过总输入，前缀就是它的整个（或按它自己的字符比例切一段），
    /// 比按字符摊准得多：新来的尾部是英文代码还是中文，都不会把尾部估歪。
    pub(super) tokens: Option<u32>,
    pub(super) tail: Option<TailLimit>,
}

impl Prediction {
    /// 总输入 `total` 个 token 里预计有多少读自缓存。至少留 1 个没命中的：当前这条消息永远是新的。
    pub(super) fn read_tokens(self, total: u32) -> u32 {
        let prefix = match self.tokens {
            Some(t) => t.min(total),
            None => (total as f32 * self.share.clamp(0.0, 1.0)).round() as u32,
        };
        let read = match self.tail {
            Some(limit) => {
                let tail = total.saturating_sub(prefix);
                (prefix as f32 * limit.factor(tail)).round() as u32
            }
            None => prefix,
        };
        read.min(total.saturating_sub(1))
    }
}

#[derive(Debug)]
struct Entry {
    tools: u64,
    messages: Vec<u64>,
    /// 同 [`Chain`]：用来把这条请求自己的 token 数按字符比例切给它的前缀。
    tools_weight: usize,
    weights: Vec<usize>,
    /// 这条请求发出去时上游报的总输入 token 数（没报过就是 `None`）。
    tokens: Option<u32>,
    last_used: Instant,
}

impl Entry {
    /// 这条请求自己的前 `n` 条消息（连同工具）占它整个请求的比例。
    fn share_of_first(&self, n: usize) -> f32 {
        let total = (self.tools_weight + self.weights.iter().sum::<usize>()).max(1);
        let cached = self.tools_weight + self.weights.iter().take(n).sum::<usize>();
        (cached as f32 / total as f32).clamp(0.0, 1.0)
    }
}

/// 缓存的边界落在哪：占当前请求的比例，以及（上一个请求量过的话）它有多少 token。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct Boundary {
    pub(super) share: f32,
    pub(super) tokens: Option<u32>,
}

fn common_prefix(a: &[u64], b: &[u64]) -> usize {
    a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// `a` 整个是 `b` 的前缀。
fn is_prefix(a: &[u64], b: &[u64]) -> bool {
    a.len() <= b.len() && common_prefix(a, b) == a.len()
}

#[derive(Debug, Default)]
pub(super) struct Memory {
    scopes: HashMap<String, Vec<Entry>>,
}

impl Memory {
    /// 这次请求预计有多大比例的输入在缓存的边界之前（0.0~1.0，按字符数摊）。**不改表。**
    pub(super) fn predict(&self, now: Instant, scope: &Scope, chain: &Chain) -> f32 {
        self.boundary(now, scope, chain).share
    }

    /// 缓存的边界落在哪。**不改表。**
    pub(super) fn boundary(&self, now: Instant, scope: &Scope, chain: &Chain) -> Boundary {
        let Some(entries) = self.scopes.get(&scope.key) else {
            return Boundary::default();
        };
        let live = entries.iter().filter(|e| {
            e.tools == chain.tools && now.saturating_duration_since(e.last_used) <= scope.ttl
        });
        // （命中的那条记录，命中它的前几条消息）
        let best: Option<(&Entry, usize)> = if scope.tail.is_some() {
            // 先看上一轮请求的整个前缀（对话长一轮）；没有，再看第一条消息（共用系统提示词）。
            let end = live
                .clone()
                .filter(|e| is_prefix(&e.messages, &chain.messages))
                .max_by_key(|e| (e.messages.len(), e.tokens.is_some(), e.last_used))
                .map(|e| (e, e.messages.len()));
            end.or_else(|| {
                if chain.messages.is_empty() {
                    return None;
                }
                live.filter(|e| e.messages.first() == chain.messages.first())
                    .max_by_key(|e| (e.tokens.is_some(), e.last_used))
                    .map(|e| (e, 1))
            })
        } else {
            live.map(|e| (e, common_prefix(&e.messages, &chain.messages)))
                .max_by_key(|(e, k)| (*k, e.tokens.is_some(), e.last_used))
        };
        match best {
            // 至少第一条消息要对上才算命中：命中的单位是消息。
            Some((e, k)) if k > 0 => Boundary {
                share: chain.share_of_first(k),
                tokens: e
                    .tokens
                    .map(|t| (t as f32 * e.share_of_first(k)).round() as u32),
            },
            _ => Boundary::default(),
        }
    }

    /// 请求成功之后记下它发过什么，下一次请求拿来比。命中的那条前缀顺便续期。
    pub(super) fn remember(&mut self, now: Instant, scope: &Scope, chain: &Chain) {
        self.remember_measured(now, scope, chain, None);
    }

    /// 同 [`Memory::remember`]，`tokens` 是上游为这个请求报的总输入 token 数。
    pub(super) fn remember_measured(
        &mut self,
        now: Instant,
        scope: &Scope,
        chain: &Chain,
        tokens: Option<u32>,
    ) {
        if !self.scopes.contains_key(&scope.key) && self.scopes.len() >= MAX_SCOPES {
            // 挤掉最久没用的那个（账号 / 模型的组合有限，正常到不了这里）。
            if let Some(oldest) = self
                .scopes
                .iter()
                .min_by_key(|(_, es)| es.iter().map(|e| e.last_used).max())
                .map(|(k, _)| k.clone())
            {
                self.scopes.remove(&oldest);
            }
        }
        let entries = self.scopes.entry(scope.key.clone()).or_default();
        entries.retain(|e| now.saturating_duration_since(e.last_used) <= scope.ttl);

        // 这次请求读到的那条边界续期（上游里读一次就续一次）。
        if let Some(hit) = entries
            .iter_mut()
            .filter(|e| e.tools == chain.tools && is_prefix(&e.messages, &chain.messages))
            .max_by_key(|e| e.messages.len())
        {
            hit.last_used = now;
            if hit.messages.len() == chain.messages.len() {
                // 同一个请求又发了一遍：已经有这一条了。
                hit.tokens = hit.tokens.or(tokens);
                return;
            }
        }
        // 每个请求的末尾都是一个独立的边界，不合并进上一轮：下一轮之后又冒出一个从上一轮分叉的请求
        // （重试、子 agent）还要用上一轮的末尾。
        if entries.len() >= ENTRIES_PER_SCOPE {
            if let Some(i) = entries
                .iter()
                .enumerate()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(i, _)| i)
            {
                entries.swap_remove(i);
            }
        }
        entries.push(Entry {
            tools: chain.tools,
            messages: chain.messages.clone(),
            tools_weight: chain.tools_weight,
            weights: chain.weights.clone(),
            tokens,
            last_used: now,
        });
    }
}

/// 进程里唯一的一份。`KiroUpstream` 会被不同的通道表各装一份（网关、Mesh 钩子……），
/// 缓存却是上游按账号维护的，所以预测用的记忆也得按账号在进程里共用。
static MEMORY: LazyLock<Mutex<Memory>> = LazyLock::new(|| Mutex::new(Memory::default()));

pub(super) fn predict(scope: &Scope, chain: &Chain) -> Prediction {
    let b = MEMORY
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .boundary(Instant::now(), scope, chain);
    Prediction {
        share: b.share,
        tokens: b.tokens,
        tail: scope.tail,
    }
}

/// `tokens`：上游为这个请求报的总输入 token 数，没报就是 `None`。
pub(super) fn remember(scope: &Scope, chain: &Chain, tokens: Option<u32>) {
    MEMORY
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remember_measured(Instant::now(), scope, chain, tokens);
}

/// 给 `examples/kiro_prefix_diff` 用：按顺序喂请求体，看每个请求的预测。不碰进程里的那份记忆。
#[doc(hidden)]
pub struct Replay {
    memory: Memory,
    scope: Scope,
    now: Instant,
}

#[doc(hidden)]
impl Replay {
    /// `claude`：按 Claude 的规则（有尾部限制，示例里用最保守的那条）预测，否则按 gpt 的（普通前缀缓存）。
    pub fn new(claude: bool) -> Self {
        Self {
            memory: Memory::default(),
            scope: Scope {
                key: "replay".into(),
                tail: claude.then_some(TailLimit::OLD),
                ttl: if claude { CLAUDE_TTL } else { GPT_TTL },
            },
            now: Instant::now(),
        }
    }
    /// `gap_secs`：和上一个请求隔了多久。返回（边界之前的前缀占整个请求的比例，整个请求的字符数）。
    /// 真正读到多少还得看尾部有多少 token，示例里自己估。
    pub fn next(&mut self, body: &Value, gap_secs: u64) -> (f32, usize) {
        self.now += Duration::from_secs(gap_secs);
        let chain = Chain::of(body);
        let share = self.memory.predict(self.now, &self.scope, &chain);
        self.memory.remember(self.now, &self.scope, &chain);
        (share, chain.total_weight())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(text: &str) -> Value {
        json!({ "userInputMessage": { "content": text, "modelId": "m", "origin": "AI_EDITOR",
                 "userInputMessageContext": { "envState": { "operatingSystem": "macos" } } } })
    }
    fn assistant(text: &str) -> Value {
        json!({ "assistantResponseMessage": { "content": text } })
    }
    /// 工具只挂在当前消息上，和网关真实构造的一致。
    fn body(history: Vec<Value>, current: &str, tools: &[&str]) -> Value {
        let mut cur = user(current);
        if !tools.is_empty() {
            cur["userInputMessage"]["userInputMessageContext"]["tools"] = Value::Array(
                tools
                    .iter()
                    .map(|n| json!({ "toolSpecification": { "name": n, "description": "做一件事" } }))
                    .collect(),
            );
        }
        json!({ "conversationState": { "history": history, "currentMessage": cur } })
    }
    fn t(secs: u64) -> Instant {
        // 以同一个起点算：Instant 只能比较，不能凭空造，所以用一个固定基准加偏移。
        static BASE: LazyLock<Instant> = LazyLock::new(Instant::now);
        *BASE + Duration::from_secs(secs)
    }
    const ROUND: &str = "第一个问题";

    /// Claude 的规则 / gpt 的规则。
    fn claude(key: &str) -> Scope {
        Scope {
            key: key.into(),
            tail: Some(TailLimit::OLD),
            ttl: CLAUDE_TTL,
        }
    }
    fn gpt(key: &str) -> Scope {
        Scope {
            key: key.into(),
            tail: None,
            ttl: GPT_TTL,
        }
    }

    fn session(turns: usize) -> (Vec<Value>, &'static str) {
        let mut h = vec![user(&"系统提示 ".repeat(200)), assistant("好的")];
        for i in 0..turns {
            h.push(user(&format!("问题 {i}")));
            h.push(assistant(&format!("回答 {i}")));
        }
        (h, ROUND)
    }

    #[test]
    fn the_first_request_of_a_session_is_cold() {
        let m = Memory::default();
        let (h, c) = session(0);
        let chain = Chain::of(&body(h, c, &["Read"]));
        assert_eq!(m.predict(t(0), &claude("a|m"), &chain), 0.0);
        assert_eq!(m.predict(t(0), &gpt("a|m"), &chain), 0.0);
    }

    #[test]
    fn a_growing_conversation_hits_everything_it_sent_before() {
        for scope in [claude("a|m"), gpt("a|m")] {
            let mut m = Memory::default();
            let (h0, c0) = session(0);
            let first = Chain::of(&body(h0, c0, &["Read", "Edit"]));
            m.remember(t(0), &scope, &first);

            // 下一轮：上一轮的当前消息和它的回答进了 history，再加新的一问。
            let (mut h1, _) = session(0);
            h1.push(user(c0));
            h1.push(assistant("回答"));
            let second = Chain::of(&body(h1, "第二个问题", &["Read", "Edit"]));
            let hit = m.predict(t(30), &scope, &second);
            // 命中 = 工具 + 系统提示 + 确认 + 上一轮的当前消息（前 3 条）；
            // 没命中的是上一轮的回答和新的一问（后 2 条）。按字符摊，精确算出来。
            let expected = second.share_of_first(3);
            assert!((hit - expected).abs() < 1e-6, "{hit} vs {expected}");
            assert!(
                hit > 0.8 && hit < 1.0,
                "绝大部分命中，但新的一问不可能命中：{hit}"
            );
        }
    }

    #[test]
    fn the_previous_current_message_is_reusable_once_it_is_history() {
        // 大的工具结果只有当「当前消息」那一次是全价，进了 history 之后就命中。
        let mut m = Memory::default();
        let big = "工具输出 ".repeat(5000);
        let h = vec![user("系统"), assistant("好")];
        m.remember(
            t(0),
            &claude("a|m"),
            &Chain::of(&body(h.clone(), &big, &["Read"])),
        );
        let mut h2 = h;
        h2.push(user(&big));
        h2.push(assistant("看完了"));
        let hit = m.predict(
            t(10),
            &claude("a|m"),
            &Chain::of(&body(h2, "下一步", &["Read"])),
        );
        assert!(hit > 0.95, "大块内容应该算命中：{hit}");
    }

    #[test]
    fn changing_the_tools_loses_the_whole_cache() {
        for scope in [claude("a|m"), gpt("a|m")] {
            let mut m = Memory::default();
            let (h, c) = session(1);
            m.remember(t(0), &scope, &Chain::of(&body(h.clone(), c, &["Read"])));
            assert_eq!(
                m.predict(
                    t(5),
                    &scope,
                    &Chain::of(&body(h.clone(), c, &["Read", "Bash"]))
                ),
                0.0
            );
            assert!(m.predict(t(5), &scope, &Chain::of(&body(h, c, &["Read"]))) > 0.9);
        }
    }

    #[test]
    fn a_changed_head_message_loses_everything_behind_it() {
        for scope in [claude("a|m"), gpt("a|m")] {
            let mut m = Memory::default();
            let (h, c) = session(3);
            m.remember(t(0), &scope, &Chain::of(&body(h.clone(), c, &[])));
            let mut changed = h;
            changed[0] = user(&format!("{}（时间 12:00:01）", "系统提示 ".repeat(200)));
            assert_eq!(
                m.predict(t(5), &scope, &Chain::of(&body(changed, c, &[]))),
                0.0
            );
        }
    }

    /// 分叉：同一份历史走到一半，后面换了内容。gpt 的前缀缓存读到分叉点；
    /// Claude 只认上一个请求的末尾和第一条消息，分叉点不是边界，所以只读到第一条消息。
    #[test]
    fn a_fork_in_the_middle_reads_up_to_the_fork_on_gpt_but_only_the_head_on_claude() {
        let (h, c) = session(4);
        let mut changed = h.clone();
        changed[4] = user("问题 1（被改过）"); // history[4] 是第 2 轮的提问
        let forked = Chain::of(&body(changed, c, &[]));
        let original = Chain::of(&body(h, c, &[]));

        let mut on_gpt = Memory::default();
        on_gpt.remember(t(0), &gpt("a|m"), &original);
        let deep = on_gpt.predict(t(5), &gpt("a|m"), &forked);
        assert_eq!(deep, forked.share_of_first(4), "前 4 条（到分叉点）");

        let mut on_claude = Memory::default();
        on_claude.remember(t(0), &claude("a|m"), &original);
        let head_only = on_claude.predict(t(5), &claude("a|m"), &forked);
        assert_eq!(head_only, forked.share_of_first(1), "只有第一条消息");
        assert!(head_only > 0.0 && head_only < deep);
    }

    /// 同一份系统提示词、不同的会话：Claude 读第一条消息那一段（实测：新会话价格是冷请求的 0.62~0.68）。
    #[test]
    fn a_new_session_with_the_same_system_prompt_reads_only_the_head_on_claude() {
        let mut m = Memory::default();
        let head = || vec![user(&"共用的系统提示 ".repeat(300)), assistant("好的")];
        m.remember(
            t(0),
            &claude("a|m"),
            &Chain::of(&body(head(), "会话甲的问题", &["Read"])),
        );
        let other = Chain::of(&body(head(), "会话乙的问题", &["Read"]));
        let hit = m.predict(t(20), &claude("a|m"), &other);
        assert_eq!(hit, other.share_of_first(1));
        assert!(hit > 0.8, "系统提示词占了绝大部分：{hit}");
    }

    #[test]
    fn the_cache_expires_after_five_idle_minutes_and_every_hit_renews_it() {
        let (h, c) = session(2);
        let chain = Chain::of(&body(h, c, &[]));

        let mut idle = Memory::default();
        idle.remember(t(0), &claude("a|m"), &chain);
        assert!(
            idle.predict(t(240), &claude("a|m"), &chain) > 0.9,
            "4 分钟还命中"
        );
        assert_eq!(
            idle.predict(t(420), &claude("a|m"), &chain),
            0.0,
            "7 分钟没了"
        );

        // 每 4 分钟用一次，一直活着（实测：+4、+8、+12、+16 分钟全部命中）。
        let mut busy = Memory::default();
        busy.remember(t(0), &claude("a|m"), &chain);
        for k in 1..=5 {
            let now = t(240 * k);
            assert!(busy.predict(now, &claude("a|m"), &chain) > 0.9, "第 {k} 次");
            busy.remember(now, &claude("a|m"), &chain);
        }
    }

    /// gpt 的缓存比 Claude 的活得久：7 分钟时 Claude 已经没了（上面那条），gpt 还在
    /// （luna 上量过，空闲 10、15、25 分钟都命中）。
    #[test]
    fn gpt_keeps_its_cache_much_longer_than_claude() {
        let (h, c) = session(2);
        let chain = Chain::of(&body(h, c, &[]));
        let mut m = Memory::default();
        m.remember(t(0), &gpt("a|m|c"), &chain);
        assert!(m.predict(t(7 * 60), &gpt("a|m|c"), &chain) > 0.9);
        assert!(m.predict(t(24 * 60), &gpt("a|m|c"), &chain) > 0.9);
        assert_eq!(
            m.predict(t(26 * 60), &gpt("a|m|c"), &chain),
            0.0,
            "超过量到过的寿命就不再报"
        );
    }

    #[test]
    fn accounts_and_models_do_not_share_a_cache() {
        let mut m = Memory::default();
        let (h, c) = session(2);
        let chain = Chain::of(&body(h, c, &[]));
        m.remember(t(0), &claude("a|haiku"), &chain);
        assert_eq!(m.predict(t(5), &claude("b|haiku"), &chain), 0.0);
        assert_eq!(m.predict(t(5), &claude("a|opus"), &chain), 0.0);
    }

    #[test]
    fn parallel_sessions_each_keep_their_own_prefix() {
        let mut m = Memory::default();
        let a = Chain::of(&body(
            vec![user("会话 A 的系统提示"), assistant("好")],
            "A 的问题",
            &[],
        ));
        let b = Chain::of(&body(
            vec![user("会话 B 的系统提示"), assistant("好")],
            "B 的问题",
            &[],
        ));
        m.remember(t(0), &claude("x|m"), &a);
        m.remember(t(1), &claude("x|m"), &b);
        let a2 = Chain::of(&body(
            vec![
                user("会话 A 的系统提示"),
                assistant("好"),
                user("A 的问题"),
                assistant("答"),
            ],
            "A 的下一问",
            &[],
        ));
        let b2 = Chain::of(&body(
            vec![
                user("会话 B 的系统提示"),
                assistant("好"),
                user("B 的问题"),
                assistant("答"),
            ],
            "B 的下一问",
            &[],
        ));
        assert!(m.predict(t(2), &claude("x|m"), &a2) > 0.5);
        assert!(m.predict(t(2), &claude("x|m"), &b2) > 0.5);
    }

    /// 一个会话连着长了好几轮之后，又冒出一个从较早一轮分叉的请求（重试、子 agent）：
    /// 较早那一轮的末尾仍然是上游里的一个边界，不能被后面的轮次吞掉。
    #[test]
    fn an_older_turns_end_is_still_a_boundary_after_the_session_moved_on() {
        let mut m = Memory::default();
        let mut history = vec![user(&"系统提示 ".repeat(200)), assistant("好的")];
        let first = Chain::of(&body(history.clone(), "问题 1", &[]));
        m.remember(t(0), &claude("a|m"), &first);
        history.push(user("问题 1"));
        history.push(assistant("答 1"));
        m.remember(
            t(10),
            &claude("a|m"),
            &Chain::of(&body(history.clone(), "问题 2", &[])),
        );
        // 从第一轮的末尾分叉：同样的 [系统, 确认, 问题 1]，后面是另一个回答和另一个追问。
        let fork = Chain::of(&body(
            vec![
                history[0].clone(),
                history[1].clone(),
                user("问题 1"),
                assistant("另一个答案"),
            ],
            "另一个追问",
            &[],
        ));
        let hit = m.predict(t(20), &claude("a|m"), &fork);
        assert_eq!(hit, fork.share_of_first(3));
    }

    /// 前缀有多少 token，不靠把字符数摊过去估：上一个请求上游报过总输入，对话长一轮时前缀就是它的整个。
    /// 新来的尾部是英文代码（4 个字符才 1 个 token）还是中文（1 个字符 1 个 token），都不会把尾部估歪。
    #[test]
    fn the_previous_requests_measured_tokens_are_the_prefix_whatever_the_new_tail_looks_like() {
        let scope = claude("a|m");
        let (h, c) = session(2);
        let first = Chain::of(&body(h.clone(), c, &["Read"]));
        let mut m = Memory::default();
        m.remember_measured(t(0), &scope, &first, Some(10_000));

        // 下一轮：新来的是 40 万个英文字符，字符数远远超过前缀；可上游报的总输入只多了 600 token
        // （总输入 10600）。这里故意让两种口径对不上，看预测认哪个。
        let mut h2 = h;
        h2.push(user(c));
        h2.push(assistant("好"));
        let second = Chain::of(&body(h2, &"a".repeat(400_000), &["Read"]));
        let b = m.boundary(t(30), &scope, &second);
        assert!(b.share < 0.1, "按字符数看，新来的占了绝大部分：{}", b.share);
        assert_eq!(
            b.tokens,
            Some(10_000),
            "但上一个请求整个就是前缀，上游量过是 10000"
        );

        let p = Prediction {
            share: b.share,
            tokens: b.tokens,
            tail: Some(TailLimit::OLD),
        };
        let read = p.read_tokens(10_600);
        // 尾部 600 token：线性地读到 (1600-600)/1350 ≈ 74%。只按字符摊的话这里是 0。
        assert!((7_300..=7_500).contains(&read), "{read}");
        let without = Prediction { tokens: None, ..p };
        assert_eq!(
            without.read_tokens(10_600),
            0,
            "没有实测值时按字符摊，读不到"
        );
    }

    /// 只命中第一条消息（共用系统提示词）时，前缀有多少 token 也用那条请求自己的字符比例切：
    /// 它的 token 数是上游量的，第一条消息占它多大一份是从它自己的内容算的。
    #[test]
    fn a_head_only_boundary_takes_its_share_of_the_measured_total_of_that_request() {
        let scope = claude("a|m");
        let head = || vec![user(&"共用的系统提示 ".repeat(300)), assistant("好的")];
        let mut m = Memory::default();
        let other = Chain::of(&body(head(), "会话甲的问题", &["Read"]));
        m.remember_measured(t(0), &scope, &other, Some(20_000));
        let fresh = Chain::of(&body(head(), "会话乙的问题", &["Read"]));
        let b = m.boundary(t(20), &scope, &fresh);
        let expected = (20_000.0 * other_share_of_first(&m, &scope, 1)).round() as u32;
        assert_eq!(b.tokens, Some(expected));
        assert!(expected > 15_000, "系统提示词占了绝大部分：{expected}");
    }

    fn other_share_of_first(m: &Memory, scope: &Scope, n: usize) -> f32 {
        m.scopes[&scope.key][0].share_of_first(n)
    }

    #[test]
    fn a_retry_of_the_same_request_only_renews_it() {
        let mut m = Memory::default();
        let (h, c) = session(2);
        let chain = Chain::of(&body(h, c, &[]));
        m.remember(t(0), &claude("a|m"), &chain);
        m.remember(t(200), &claude("a|m"), &chain);
        assert_eq!(m.scopes["a|m"].len(), 1);
        assert!(
            m.predict(t(450), &claude("a|m"), &chain) > 0.9,
            "第二次发送续了期"
        );
    }

    #[test]
    fn the_table_stays_bounded() {
        let mut m = Memory::default();
        for i in 0..(MAX_SCOPES * 2) {
            m.remember(
                t(i as u64),
                &claude(&format!("acct{i}|m")),
                &Chain::of(&body(vec![user("x")], "y", &[])),
            );
        }
        assert!(m.scopes.len() <= MAX_SCOPES);
        for i in 0..(ENTRIES_PER_SCOPE * 3) {
            m.remember(
                t(1000 + i as u64),
                &claude("one|m"),
                &Chain::of(&body(vec![user(&format!("会话 {i}"))], "y", &[])),
            );
        }
        assert!(m.scopes["one|m"].len() <= ENTRIES_PER_SCOPE);
    }

    #[test]
    fn claude_ignores_the_conversation_id_gpt_does_not_and_unmeasured_models_get_no_scope() {
        let claude = |account: &str, conv: &str| scope_of(account, "claude-sonnet-4.5", conv);
        assert!(claude("a@x.com", "c1").is_some());
        assert_eq!(claude("A@x.com", "c1"), claude(" a@x.com ", "c2"));
        assert_ne!(claude("a@x.com", "c1"), claude("b@x.com", "c1"));

        let gpt = |conv: &str| scope_of("a@x.com", "gpt-5.6-luna", conv);
        assert!(gpt("c1").is_some());
        assert_eq!(gpt("c1"), gpt("c1"));
        assert_ne!(gpt("c1"), gpt("c2"));

        // 上游明说不支持提示词缓存的，和没量过的（kimi-k3、auto），都不预测。
        for model in [
            "deepseek-3.2",
            "glm-5",
            "minimax-m2.5",
            "qwen3-coder-next",
            "kimi-k3",
            "auto",
        ] {
            assert_eq!(scope_of("a@x.com", model, "c1"), None, "{model}");
        }
    }

    /// 实测（haiku-4.5，同一份历史、同一组工具、只换最后一条消息，最后一条是 N 个 token）：
    /// 20~300 个 token 价格是冷的 0.63~0.65；700 个 0.71；1200 个 0.91；2000 个以上 1.0（一点没读到）。
    /// 对话长一轮、新来的工具结果有 5000 个 token 时同样读不到，下一轮结果又小了，整段前缀（连同那个大结果）接上。
    #[test]
    fn a_long_tail_reads_nothing_on_claude_and_a_short_one_reads_everything() {
        let predicted = |share: f32, total: u32| {
            Prediction {
                share,
                tokens: None,
                tail: Some(TailLimit::OLD),
            }
            .read_tokens(total)
        };
        // 20 万 token 的请求，尾部分别是 100 / 250 / 700 / 1200 / 1600 / 5000 token。
        assert_eq!(predicted(0.9995, 200_000), 199_900, "尾部 100 token：读满");
        assert_eq!(predicted(0.99875, 200_000), 199_750, "尾部 250 token：读满");
        let mid = predicted(1.0 - 700.0 / 200_000.0, 200_000);
        assert!(
            (130_000..=145_000).contains(&mid),
            "尾部 700 token：读一部分（约 2/3）：{mid}"
        );
        let low = predicted(1.0 - 1200.0 / 200_000.0, 200_000);
        assert!(
            low > 0 && low < 70_000,
            "尾部 1200 token：只读到一小部分：{low}"
        );
        assert_eq!(predicted(1.0 - 1600.0 / 200_000.0, 200_000), 0);
        assert_eq!(
            predicted(1.0 - 5000.0 / 200_000.0, 200_000),
            0,
            "5000 token 的新结果：一点也读不到"
        );
    }

    /// 每个型号的限度不一样（拿 credits 量的，" hello" 重复和中文日志两种填充得到同一条曲线）：
    /// 同一份历史后面跟一条 N 个 token 的新消息，价格是冷请求的多少——
    /// haiku-4.5：0.58 (170 tok) / 0.66 (500) / 0.78 (1000) / 0.93 (1700) / 1.00 (3000)；
    /// sonnet-5：0.58 (300 字) / 0.69 (1000 字) / 0.89 (2500 字) / 1.00 (5000 字)；
    /// opus-5.5：0.34 (300 字) / 0.48 (1500 字) / 0.55 (4000 字) / 0.77 (8000 字) / 1.00 (14000 字)。
    #[test]
    fn tail_limits_differ_by_model() {
        let limit = |m: &str| scope_of("a", m, "c").unwrap().tail.unwrap();
        assert_eq!(limit("claude-haiku-4.5"), TailLimit::OLD);
        assert_eq!(limit("claude-sonnet-4.5"), TailLimit::OLD);
        assert_eq!(limit("claude-sonnet-5"), TailLimit::NEWER);
        assert_eq!(limit("claude-opus-5"), TailLimit::NEWER);
        assert_eq!(limit("claude-opus-4.8"), TailLimit::NEWER);
        assert_eq!(limit("claude-opus-5.5"), TailLimit::OPUS_5_5);
        assert_eq!(
            limit("claude-opus-4.7"),
            TailLimit::OLD,
            "没量过的型号按最保守的"
        );
        assert!(scope_of("a", "gpt-5.6-luna", "c").unwrap().tail.is_none());
    }

    #[test]
    fn the_same_tail_reads_differently_on_each_model() {
        // 30000 token 的历史后面跟 3000 token 的新消息。
        let read = |limit| {
            Prediction {
                share: 0.0,
                tokens: Some(30_000),
                tail: Some(limit),
            }
            .read_tokens(33_000)
        };
        assert_eq!(read(TailLimit::OLD), 0, "haiku：1600 就读不到了");
        assert_eq!(read(TailLimit::NEWER), 0, "sonnet-5：3000 刚好读不到");
        let opus = read(TailLimit::OPUS_5_5);
        assert!(
            (22_000..=22_700).contains(&opus),
            "opus-5.5：(10000-3000)/(10000-600) ≈ 74%：{opus}"
        );
        // 6000 token 的尾部：opus-5.5 还读到四成多（实测约四成），别的早就是 0。
        let six = Prediction {
            share: 0.0,
            tokens: Some(30_000),
            tail: Some(TailLimit::OPUS_5_5),
        }
        .read_tokens(36_000);
        assert!((12_500..=13_200).contains(&six), "{six}");
    }

    #[test]
    fn gpt_reads_the_prefix_however_long_the_tail_is() {
        let p = Prediction {
            share: 0.6,
            tokens: None,
            tail: None,
        };
        assert_eq!(p.read_tokens(100_000), 60_000);
        // 都冷着就是冷着，没有边界就没有命中。
        assert_eq!(Prediction::default().read_tokens(100_000), 0);
    }

    #[test]
    fn the_current_message_is_never_a_hit() {
        let p = Prediction {
            share: 1.0,
            tokens: None,
            tail: None,
        };
        assert_eq!(p.read_tokens(9_000), 8_999, "至少留 1 个没命中的 token");
        assert_eq!(p.read_tokens(0), 0);
        assert_eq!(p.read_tokens(1), 0);
    }
}
