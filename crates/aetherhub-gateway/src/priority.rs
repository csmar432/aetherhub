//! 统一单 Key 多厂商模型路由与优先级策略（Model Priority Router + Cross-Channel Failover）。
//!
//! 解决「一条本地网关 Key 同时聚合多个厂商通道，且同名模型可按优先级自动选路与跨通道故障转移」：
//! - 显式带通道前缀（例如 `claude/claude-sonnet-4-6`、`doubao/deepseek-r1`）始终 100% 尊重指定通道；
//! - 裸模型名（例如 `claude-sonnet-4-6`、`deepseek-r1`、`grok-4.7`）在 `unified_bare_routing = true` 时，
//!   自动在所有已就绪且声明/支持该模型的通道中，按：
//!   1. `model_priorities[lowercase(model)]`（该模型的专属优先级顺序）
//!   2. `channel_order`（全局通道优先级顺序）
//!   3. 用户设定的默认通道 `default_channel`
//!   4. 通道注册顺序
//!
//!   排出有序候选链；
//! - 若 `cross_channel_failover = true`，当前最高优先级通道全部可用号均失败（额度耗尽 / 限流 / 5xx / 超时）
//!   且尚未向客户端输出任何字节时，自动无缝切换至下一个候选通道继续尝试。

use crate::channel::{Capability, Channel, ChannelRegistry, MESH};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RoutingPolicy {
    /// 是否启用「单 Key 裸模型名自动跨多厂商路由」（默认开启）。
    #[serde(default = "default_true")]
    pub unified_bare_routing: bool,
    /// 当前优先级通道不可用且未向客户端出字时，是否自动故障转移到下一优先级通道（默认开启）。
    #[serde(default = "default_true")]
    pub cross_channel_failover: bool,
    /// 防风控会话粘性：同一会话优先复用同一上游号，保持 Prompt Cache 命中并避免多号乱跳（默认开启）。
    #[serde(default = "default_true")]
    pub session_affinity: bool,
    /// 强隔离守卫（Fail-Closed）：开启后，未绑定独立代理节点的账号禁止静默回退到全局代理或宿主机直连（默认关闭）。
    #[serde(default)]
    pub strict_proxy_isolation: bool,
    /// 全局通道默认优先级（通道 id 从高到低）。未列出的通道按注册顺序排在后面。
    #[serde(default)]
    pub channel_order: Vec<String>,
    /// 针对具体模型名（小写规范化）的通道优先级覆盖，例如：
    /// `"deepseek-r1" => ["doubao", "workbuddy", "provider"]`
    #[serde(default)]
    pub model_priorities: BTreeMap<String, Vec<String>>,
    /// 账号级固定机器码绑定（小写邮箱/账号标识 → 64 位十六进制机器码），防止跨环境漂移触发风控。
    #[serde(default)]
    pub account_machine_pins: BTreeMap<String, String>,
    /// 通用模型别名映射（小写旧名 → 目标可用模型名，例如 `hy3` → `hy4flash-free`），热生效。
    #[serde(default)]
    pub model_aliases: BTreeMap<String, String>,
}

impl Default for RoutingPolicy {
    fn default() -> Self {
        Self {
            unified_bare_routing: true,
            cross_channel_failover: true,
            session_affinity: true,
            strict_proxy_isolation: false,
            channel_order: Vec::new(),
            model_priorities: BTreeMap::new(),
            account_machine_pins: BTreeMap::new(),
            model_aliases: BTreeMap::from([
                ("hy3".to_string(), "hy4flash-free".to_string()),
                ("hy4-preview-f".to_string(), "hy4flash-free".to_string()),
            ]),
        }
    }
}

impl RoutingPolicy {
    /// 清理空白、去重（大小写不敏感）并规范化模型键为小写。
    pub fn cleaned(mut self) -> Self {
        self.channel_order = dedup_ids(self.channel_order);
        let mut normalized = BTreeMap::new();
        for (model, order) in self.model_priorities {
            let key = model.trim().to_ascii_lowercase();
            if key.is_empty() {
                continue;
            }
            let cleaned_order = dedup_ids(order);
            if !cleaned_order.is_empty() {
                normalized.insert(key, cleaned_order);
            }
        }
        self.model_priorities = normalized;
        let mut pins = BTreeMap::new();
        for (acct, mid) in self.account_machine_pins {
            let k = acct.trim().to_ascii_lowercase();
            let v = mid.trim().to_ascii_lowercase();
            if !k.is_empty() && v.len() >= 16 {
                pins.insert(k, v);
            }
        }
        self.account_machine_pins = pins;
        let mut aliases = BTreeMap::new();
        for (from, to) in self.model_aliases {
            let k = from.trim().to_ascii_lowercase();
            let v = to.trim().to_string();
            if !k.is_empty() && !v.is_empty() {
                aliases.insert(k, v);
            }
        }
        self.model_aliases = aliases;
        self
    }

    /// 按别名表重写裸模型名（若命中），未命中原样返回。
    pub fn apply_alias<'a>(&'a self, model: &'a str) -> &'a str {
        let key = model.trim().to_ascii_lowercase();
        self.model_aliases
            .get(&key)
            .map(String::as_str)
            .unwrap_or(model)
    }

    /// 查找某账号是否锁定了固定机器码。
    pub fn pinned_machine_id(&self, label: &str) -> Option<&str> {
        let key = label.trim().to_ascii_lowercase();
        self.account_machine_pins.get(&key).map(String::as_str)
    }

    /// 获取某模型（裸名）对应的专属优先级列表（若存在）。
    pub fn model_order(&self, bare_model: &str) -> Option<&[String]> {
        let key = bare_model.trim().to_ascii_lowercase();
        self.model_priorities.get(&key).map(Vec::as_slice)
    }

    /// 对候选通道按优先级排序：专属模型优先级 > 全局通道优先级 > 默认通道 > 原始顺序。
    pub fn sort_channel_ids(&self, bare_model: &str, default_id: &str, ids: &mut [String]) {
        let model_order = self.model_order(bare_model);
        let original_pos: BTreeMap<String, usize> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.to_ascii_lowercase(), i))
            .collect();
        ids.sort_by_key(|id| {
            let lower = id.to_ascii_lowercase();
            let model_rank = model_order
                .and_then(|list| list.iter().position(|x| x.eq_ignore_ascii_case(&lower)))
                .unwrap_or(usize::MAX);
            let global_rank = self
                .channel_order
                .iter()
                .position(|x| x.eq_ignore_ascii_case(&lower))
                .unwrap_or(usize::MAX);
            let is_default = if lower.eq_ignore_ascii_case(default_id) {
                0usize
            } else {
                1usize
            };
            let orig = original_pos.get(&lower).copied().unwrap_or(usize::MAX);
            (model_rank, global_rank, is_default, orig)
        });
    }

    /// 对 `&Channel` 切片按优先级排序（与 `sort_channel_ids` 规则完全一致）。
    pub fn sort_channels(&self, bare_model: &str, default_id: &str, channels: &mut Vec<&Channel>) {
        let model_order = self.model_order(bare_model);
        let original_pos: BTreeMap<&'static str, usize> = channels
            .iter()
            .enumerate()
            .map(|(i, ch)| (ch.id, i))
            .collect();
        channels.sort_by_key(|ch| {
            let model_rank = model_order
                .and_then(|list| list.iter().position(|x| x.eq_ignore_ascii_case(ch.id)))
                .unwrap_or(usize::MAX);
            let global_rank = self
                .channel_order
                .iter()
                .position(|x| x.eq_ignore_ascii_case(ch.id))
                .unwrap_or(usize::MAX);
            let claims_rank = if ch.gate.claims_bare(bare_model) {
                0usize
            } else {
                1usize
            };
            let is_default = if ch.id.eq_ignore_ascii_case(default_id) {
                0usize
            } else {
                1usize
            };
            let orig = original_pos.get(ch.id).copied().unwrap_or(usize::MAX);
            (model_rank, global_rank, claims_rank, is_default, orig)
        });
    }
}

fn dedup_ids(list: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in list {
        let trimmed = raw.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if seen.insert(lower) {
            out.push(trimmed);
        }
    }
    out
}

/// 前端「模型路由与优先级」面板中的单个渠道条目。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelChannelOption {
    pub channel_id: String,
    pub label: String,
    pub platform: String,
    pub vendor: String,
    pub ready: bool,
}

/// 前端「模型路由与优先级」面板中的一行模型汇总。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelRoutingRow {
    /// 规范化裸模型名（如 `claude-sonnet-4-6`、`deepseek-r1`）。
    pub model: String,
    /// 按当前生效优先级排列的所有来源通道。
    pub channels: Vec<ModelChannelOption>,
    /// 是否有该模型的专属优先级覆盖。
    pub has_override: bool,
    /// 是否被多个通道同时提供（同名多源模型）。
    pub multi_source: bool,
}

/// 从当前通道注册表与路由策略构建完整的「模型 → 优先级通道链」矩阵（给前端展示与调序）。
pub fn build_routing_matrix(reg: &ChannelRegistry, policy: &RoutingPolicy) -> Vec<ModelRoutingRow> {
    let default_id = reg.default_id();
    let mut grouped: BTreeMap<String, (String, Vec<ModelChannelOption>)> = BTreeMap::new();

    for ch in reg.iter() {
        if ch.id == MESH || ch.gate.unavailable_reason().is_some() {
            continue;
        }
        let ready = ch.gate.ready();
        for model_id in ch.gate.models(Capability::Chat) {
            let trimmed = model_id.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            let entry = grouped
                .entry(key)
                .or_insert_with(|| (trimmed.to_string(), Vec::new()));
            if entry
                .1
                .iter()
                .any(|c| c.channel_id.eq_ignore_ascii_case(ch.id))
            {
                continue;
            }
            entry.1.push(ModelChannelOption {
                channel_id: ch.id.to_string(),
                label: ch.label.to_string(),
                platform: ch.platform.to_string(),
                vendor: ch.vendor.to_string(),
                ready,
            });
        }
    }

    let mut rows: Vec<ModelRoutingRow> = grouped
        .into_values()
        .map(|(model, mut options)| {
            let mut order_ids: Vec<String> = options.iter().map(|o| o.channel_id.clone()).collect();
            policy.sort_channel_ids(&model, &default_id, &mut order_ids);
            let pos: BTreeMap<String, usize> = order_ids
                .iter()
                .enumerate()
                .map(|(i, id)| (id.to_ascii_lowercase(), i))
                .collect();
            options.sort_by_key(|o| {
                pos.get(&o.channel_id.to_ascii_lowercase())
                    .copied()
                    .unwrap_or(usize::MAX)
            });
            let multi_source = options.len() > 1;
            let has_override = policy.model_order(&model).is_some();
            ModelRoutingRow {
                model,
                channels: options,
                has_override,
                multi_source,
            }
        })
        .collect();

    // 多厂商同名冲突模型优先排在最上面，方便用户一眼看到并调整优先级。
    rows.sort_by(|a, b| {
        b.multi_source
            .cmp(&a.multi_source)
            .then_with(|| b.channels.len().cmp(&a.channels.len()))
            .then_with(|| {
                a.model
                    .to_ascii_lowercase()
                    .cmp(&b.model.to_ascii_lowercase())
            })
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_override_beats_global_and_default() {
        let policy = RoutingPolicy {
            unified_bare_routing: true,
            cross_channel_failover: true,
            channel_order: vec!["claude".into(), "kiro".into(), "grokbot".into()],
            model_priorities: BTreeMap::from([(
                "claude-opus-4-6".to_string(),
                vec!["grokbot".into(), "kiro".into()],
            )]),
            ..RoutingPolicy::default()
        }
        .cleaned();

        let mut ids = vec![
            "provider".to_string(),
            "claude".to_string(),
            "kiro".to_string(),
            "grokbot".to_string(),
        ];
        policy.sort_channel_ids("Claude-Opus-4-6", "provider", &mut ids);
        assert_eq!(ids, vec!["grokbot", "kiro", "claude", "provider"]);
    }

    #[test]
    fn global_order_beats_default_when_no_model_override() {
        let policy = RoutingPolicy {
            unified_bare_routing: true,
            cross_channel_failover: true,
            channel_order: vec!["doubao".into(), "workbuddy".into()],
            model_priorities: BTreeMap::new(),
            ..RoutingPolicy::default()
        }
        .cleaned();

        let mut ids = vec![
            "provider".to_string(),
            "workbuddy".to_string(),
            "doubao".to_string(),
        ];
        policy.sort_channel_ids("deepseek-r1", "provider", &mut ids);
        assert_eq!(ids, vec!["doubao", "workbuddy", "provider"]);
    }

    #[test]
    fn cleaned_deduplicates_and_lowercases_model_keys() {
        let policy = RoutingPolicy {
            unified_bare_routing: true,
            cross_channel_failover: true,
            channel_order: vec![" claude ".into(), "CLAUDE".into(), "".into(), "kiro".into()],
            model_priorities: BTreeMap::from([(
                " DeepSeek-R1 ".into(),
                vec!["doubao".into(), "DOUBAO".into(), "workbuddy".into()],
            )]),
            ..RoutingPolicy::default()
        }
        .cleaned();

        assert_eq!(policy.channel_order, vec!["claude", "kiro"]);
        assert_eq!(
            policy.model_priorities.get("deepseek-r1").unwrap(),
            &vec!["doubao".to_string(), "workbuddy".to_string()]
        );
    }
}
