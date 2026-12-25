//! 账号级代理节点池与「账号 → 出口节点」分配持久化。
//!
//! 存放在 `settings` 表（`gateway.proxy_nodes` 与 `gateway.account_proxy_bindings`），
//! 随整库备份一起迁移，无需引入破坏性的表结构变更。
//!
//! - 每个节点代表一个 HTTP / HTTPS / SOCKS5 / SOCKS5H 出口代理（手动添加或从 Clash Verge 导入）；
//! - 每个节点可附带质量评分与分级（S/A/B/C/F）、IP 纯净度及目标 AI 服务可达性；
//! - 账号可以手动绑定到某个启用中的节点，也可以按平台/全平台一键均衡或智能 1:1 独享 + 低配额共享分配；
//! - 未绑定（或绑定节点被停用/删除）的账号自动回退到网关全局代理（或直连）。

use crate::{settings, Db};
use aetherhub_core::{now_iso, AppError, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const KEY_NODES: &str = "gateway.proxy_nodes";
const KEY_BINDINGS: &str = "gateway.account_proxy_bindings";
const KEY_ROUTING_POLICY: &str = "gateway.routing_policy";

fn default_true() -> bool {
    true
}

fn default_all_platform() -> String {
    "all".to_string()
}

fn default_smart_mode() -> AutoAssignMode {
    AutoAssignMode::SmartExclusive
}

fn default_max_overflow() -> usize {
    4
}

/// 代理节点来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProxyNodeSource {
    #[default]
    Manual,
    ClashVerge,
}

/// 节点综合质量分级（S 最高，F 不可用/严重风控）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeQualityGrade {
    S,
    A,
    B,
    C,
    F,
}

impl NodeQualityGrade {
    /// 数值等级：`S=5, A=4, B=3, C=2, F=1`。
    pub fn rank(&self) -> u8 {
        match self {
            NodeQualityGrade::S => 5,
            NodeQualityGrade::A => 4,
            NodeQualityGrade::B => 3,
            NodeQualityGrade::C => 2,
            NodeQualityGrade::F => 1,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            NodeQualityGrade::S => "S",
            NodeQualityGrade::A => "A",
            NodeQualityGrade::B => "B",
            NodeQualityGrade::C => "C",
            NodeQualityGrade::F => "F",
        }
    }
}

/// 出口 IP 纯净度分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum IpPurityClass {
    Residential,
    Isp,
    Datacenter,
    RiskFlagged,
    #[default]
    Unknown,
}

impl IpPurityClass {
    pub fn rank(&self) -> u8 {
        match self {
            IpPurityClass::Residential => 4,
            IpPurityClass::Isp => 3,
            IpPurityClass::Unknown => 2,
            IpPurityClass::Datacenter => 1,
            IpPurityClass::RiskFlagged => 0,
        }
    }
}

/// 各目标 AI / 国内服务的轻量可达性探测结果。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceReachability {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub google: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cn: Option<bool>,
}

/// 节点综合体检报告与分级快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyNodeQuality {
    pub grade: NodeQualityGrade,
    pub score: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(default)]
    pub purity: IpPurityClass,
    #[serde(default)]
    pub services: ServiceReachability,
    #[serde(default)]
    pub geo_risk: String,
    #[serde(default)]
    pub checked_at: String,
    #[serde(default)]
    pub summary: String,
}

/// 账号绑定到节点的分配模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BindingAllocationMode {
    #[default]
    Manual,
    Exclusive,
    SharedOverflow,
}

/// 智能分配选项（1:1 独享 + 低配额尾部共享溢出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SmartAssignOptions {
    #[serde(default = "default_all_platform")]
    pub platform: String,
    #[serde(default = "default_smart_mode")]
    pub mode: AutoAssignMode,
    #[serde(default = "default_true")]
    pub preserve_manual: bool,
    #[serde(default = "default_max_overflow")]
    pub max_accounts_per_overflow_node: usize,
    #[serde(default = "default_true")]
    pub allow_low_quota_overflow: bool,
    #[serde(default = "default_true")]
    pub skip_grade_f_nodes: bool,
}

impl Default for SmartAssignOptions {
    fn default() -> Self {
        Self {
            platform: default_all_platform(),
            mode: default_smart_mode(),
            preserve_manual: true,
            max_accounts_per_overflow_node: default_max_overflow(),
            allow_low_quota_overflow: true,
            skip_grade_f_nodes: true,
        }
    }
}

fn mask_proxy_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let after_scheme = &url[scheme_end + 3..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let Some(at_pos) = authority.rfind('@') else {
        return url.to_string();
    };
    let prefix = &url[..scheme_end + 3];
    let rest = &after_scheme[at_pos + 1..];
    format!("{prefix}***@{rest}")
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyNode {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ProxyNodeSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clash_proxy_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clash_listener_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<ProxyNodeQuality>,
}

impl std::fmt::Debug for ProxyNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyNode")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("url", &mask_proxy_url(&self.url))
            .field("region", &self.region)
            .field("enabled", &self.enabled)
            .field("note", &self.note)
            .field("created_at", &self.created_at)
            .field("source", &self.source)
            .field("clash_proxy_name", &self.clash_proxy_name)
            .field("clash_listener_port", &self.clash_listener_port)
            .field("quality", &self.quality)
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyNodeInput {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ProxyNodeSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clash_proxy_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clash_listener_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<ProxyNodeQuality>,
}

impl std::fmt::Debug for ProxyNodeInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyNodeInput")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("url", &mask_proxy_url(&self.url))
            .field("region", &self.region)
            .field("enabled", &self.enabled)
            .field("note", &self.note)
            .field("source", &self.source)
            .field("clash_proxy_name", &self.clash_proxy_name)
            .field("clash_listener_port", &self.clash_listener_port)
            .field("quality", &self.quality)
            .finish()
    }
}

impl Default for ProxyNodeInput {
    fn default() -> Self {
        Self {
            id: None,
            name: String::new(),
            url: String::new(),
            region: None,
            enabled: true,
            note: None,
            source: None,
            clash_proxy_name: None,
            clash_listener_port: None,
            quality: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountProxyBinding {
    pub platform: String,
    pub account_id: String,
    pub node_id: String,
    #[serde(default)]
    pub allocation_mode: BindingAllocationMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority_score: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AutoAssignMode {
    /// 只给尚未绑定（或原绑定节点已失效）的账号分配节点，保留已绑定的账号。
    #[default]
    UnboundOnly,
    /// 将该平台全部账号重新均衡分配到当前启用中的节点池。
    RebalanceAll,
    /// 按账号价值 + 节点质量（S/A/B/C）执行 1:1 独享优先 + 低配额尾部共享溢出分配。
    SmartExclusive,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoAssignOutcome {
    pub platform: String,
    pub assigned: usize,
    pub total_accounts: usize,
    pub enabled_nodes: usize,
    pub bindings: Vec<AccountProxyBinding>,
    #[serde(default)]
    pub exclusive_assigned: usize,
    #[serde(default)]
    pub shared_overflow_assigned: usize,
    #[serde(default)]
    pub unassigned_due_to_cap: usize,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn normalize_platform(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn normalize_url_key(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn clean_opt_string(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn list_nodes(db: &Db) -> Vec<ProxyNode> {
    settings::get_or::<Vec<ProxyNode>>(db, KEY_NODES, Vec::new())
}

pub fn list_bindings(db: &Db) -> Vec<AccountProxyBinding> {
    settings::get_or::<Vec<AccountProxyBinding>>(db, KEY_BINDINGS, Vec::new())
}

fn save_bindings(db: &Db, bindings: &[AccountProxyBinding]) -> Result<()> {
    settings::set(db, KEY_BINDINGS, &bindings)
}

fn load_nodes_tx(tx: &rusqlite::Transaction<'_>) -> Result<Vec<ProxyNode>> {
    Ok(settings::get_opt_tx::<Vec<ProxyNode>>(tx, KEY_NODES)?.unwrap_or_default())
}

fn save_nodes_tx(tx: &rusqlite::Transaction<'_>, nodes: &[ProxyNode]) -> Result<()> {
    settings::set_tx(tx, KEY_NODES, &nodes)
}

fn load_bindings_tx(tx: &rusqlite::Transaction<'_>) -> Result<Vec<AccountProxyBinding>> {
    Ok(settings::get_opt_tx::<Vec<AccountProxyBinding>>(tx, KEY_BINDINGS)?.unwrap_or_default())
}

fn save_bindings_tx(
    tx: &rusqlite::Transaction<'_>,
    bindings: &[AccountProxyBinding],
) -> Result<()> {
    settings::set_tx(tx, KEY_BINDINGS, &bindings)
}

/// 原子替换全部「账号 → 代理节点」绑定记录（供智能分配器落库使用）。
pub fn replace_bindings(db: &Db, bindings: &[AccountProxyBinding]) -> Result<()> {
    let cleaned: Vec<AccountProxyBinding> = bindings
        .iter()
        .filter_map(|b| {
            let platform = normalize_platform(&b.platform);
            let account_id = b.account_id.trim().to_string();
            let node_id = b.node_id.trim().to_string();
            if platform.is_empty() || account_id.is_empty() || node_id.is_empty() {
                return None;
            }
            Some(AccountProxyBinding {
                platform,
                account_id,
                node_id,
                allocation_mode: b.allocation_mode,
                priority_score: b.priority_score,
            })
        })
        .collect();
    save_bindings(db, &cleaned)
}

/// 新建或更新一个代理节点。`url` 应由调用方先完成格式校验与规整。
pub fn upsert_node(db: &Db, input: ProxyNodeInput) -> Result<ProxyNode> {
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return Err(AppError::invalid("节点名称不能为空。"));
    }
    let url = input.url.trim().to_string();
    if url.is_empty() {
        return Err(AppError::invalid("代理地址不能为空。"));
    }
    let region = clean_opt_string(input.region);
    let note = clean_opt_string(input.note);
    let clash_proxy_name = clean_opt_string(input.clash_proxy_name);
    let target_id = clean_opt_string(input.id);

    db.tx(|tx| {
        let mut nodes = load_nodes_tx(tx)?;
        if let Some(id) = target_id {
            if let Some(existing) = nodes.iter_mut().find(|n| n.id == id) {
                existing.name = name;
                existing.url = url;
                existing.region = region;
                existing.enabled = input.enabled;
                existing.note = note;
                if input.source.is_some() {
                    existing.source = input.source;
                }
                if clash_proxy_name.is_some() {
                    existing.clash_proxy_name = clash_proxy_name;
                }
                if input.clash_listener_port.is_some() {
                    existing.clash_listener_port = input.clash_listener_port;
                }
                if input.quality.is_some() {
                    existing.quality = input.quality;
                }
                let updated = existing.clone();
                save_nodes_tx(tx, &nodes)?;
                return Ok(updated);
            }
            let created = ProxyNode {
                id,
                name,
                url,
                region,
                enabled: input.enabled,
                note,
                created_at: now_iso(),
                source: input.source,
                clash_proxy_name,
                clash_listener_port: input.clash_listener_port,
                quality: input.quality,
            };
            nodes.push(created.clone());
            save_nodes_tx(tx, &nodes)?;
            return Ok(created);
        }

        let created = ProxyNode {
            id: format!("node_{}", uuid::Uuid::new_v4().simple()),
            name,
            url,
            region,
            enabled: input.enabled,
            note,
            created_at: now_iso(),
            source: input.source,
            clash_proxy_name,
            clash_listener_port: input.clash_listener_port,
            quality: input.quality,
        };
        nodes.push(created.clone());
        save_nodes_tx(tx, &nodes)?;
        Ok(created)
    })
}

/// 批量导入/更新代理节点：按 `id`、`(source == ClashVerge, clash_proxy_name)` 或规整后的 `url` 去重，
/// 命中已有节点时原地更新端口/名称/地区而不制造重复项。
///
/// 返回 `(created_count, updated_count, all_nodes)`。
pub fn upsert_nodes_batch(
    db: &Db,
    inputs: &[ProxyNodeInput],
) -> Result<(usize, usize, Vec<ProxyNode>)> {
    db.tx(|tx| {
        let mut nodes = load_nodes_tx(tx)?;
        let mut created = 0usize;
        let mut updated = 0usize;

        for raw in inputs {
            let name = raw.name.trim().to_string();
            let url = raw.url.trim().to_string();
            if name.is_empty() || url.is_empty() {
                continue;
            }
            let region = clean_opt_string(raw.region.clone());
            let note = clean_opt_string(raw.note.clone());
            let clash_proxy_name = clean_opt_string(raw.clash_proxy_name.clone());
            let target_id = clean_opt_string(raw.id.clone());
            let norm_url = normalize_url_key(&url);

            let existing_idx = target_id
                .as_deref()
                .and_then(|id| nodes.iter().position(|n| n.id == id))
                .or_else(|| {
                    if raw.source == Some(ProxyNodeSource::ClashVerge) {
                        if let Some(ref cname) = clash_proxy_name {
                            return nodes.iter().position(|n| {
                                n.source == Some(ProxyNodeSource::ClashVerge)
                                    && n.clash_proxy_name.as_deref() == Some(cname.as_str())
                            });
                        }
                    }
                    None
                })
                .or_else(|| {
                    nodes
                        .iter()
                        .position(|n| normalize_url_key(&n.url) == norm_url)
                });

            if let Some(idx) = existing_idx {
                let existing = &mut nodes[idx];
                existing.name = name;
                existing.url = url;
                if region.is_some() {
                    existing.region = region;
                }
                existing.enabled = raw.enabled;
                if note.is_some() {
                    existing.note = note;
                }
                if raw.source.is_some() {
                    existing.source = raw.source;
                }
                if clash_proxy_name.is_some() {
                    existing.clash_proxy_name = clash_proxy_name;
                }
                if raw.clash_listener_port.is_some() {
                    existing.clash_listener_port = raw.clash_listener_port;
                }
                if raw.quality.is_some() {
                    existing.quality = raw.quality.clone();
                }
                updated += 1;
            } else {
                let id =
                    target_id.unwrap_or_else(|| format!("node_{}", uuid::Uuid::new_v4().simple()));
                nodes.push(ProxyNode {
                    id,
                    name,
                    url,
                    region,
                    enabled: raw.enabled,
                    note,
                    created_at: now_iso(),
                    source: raw.source,
                    clash_proxy_name,
                    clash_listener_port: raw.clash_listener_port,
                    quality: raw.quality.clone(),
                });
                created += 1;
            }
        }

        if created > 0 || updated > 0 {
            save_nodes_tx(tx, &nodes)?;
        }
        Ok((created, updated, nodes))
    })
}

/// 批量写回节点体检质量评分；若节点未设置地区且体检返回了国家代码，顺手补齐 `region`。
pub fn update_node_qualities(db: &Db, updates: &[(String, ProxyNodeQuality)]) -> Result<usize> {
    if updates.is_empty() {
        return Ok(0);
    }
    db.tx(|tx| {
        let mut nodes = load_nodes_tx(tx)?;
        let mut count = 0usize;
        for (node_id, quality) in updates {
            let id = node_id.trim();
            if id.is_empty() {
                continue;
            }
            if let Some(node) = nodes.iter_mut().find(|n| n.id == id) {
                if node.region.is_none() {
                    if let Some(ref c) = quality.country {
                        let trimmed = c.trim();
                        if !trimmed.is_empty() {
                            node.region = Some(trimmed.to_ascii_uppercase());
                        }
                    }
                }
                node.quality = Some(quality.clone());
                count += 1;
            }
        }
        if count > 0 {
            save_nodes_tx(tx, &nodes)?;
        }
        Ok(count)
    })
}

/// 删除代理节点，同时清理指向它的账号绑定。
pub fn delete_node(db: &Db, node_id: &str) -> Result<bool> {
    let id = node_id.trim();
    if id.is_empty() {
        return Ok(false);
    }
    db.tx(|tx| {
        let mut nodes = load_nodes_tx(tx)?;
        let before = nodes.len();
        nodes.retain(|n| n.id != id);
        if nodes.len() == before {
            return Ok(false);
        }
        save_nodes_tx(tx, &nodes)?;

        let mut bindings = load_bindings_tx(tx)?;
        let b_before = bindings.len();
        bindings.retain(|b| b.node_id != id);
        if bindings.len() != b_before {
            save_bindings_tx(tx, &bindings)?;
        }
        Ok(true)
    })
}

/// 绑定或解绑单个账号的代理节点。`node_id` 为 `None` 或空串表示解绑（回退全局代理）。
pub fn bind_account(
    db: &Db,
    platform: &str,
    account_id: &str,
    node_id: Option<&str>,
) -> Result<Vec<AccountProxyBinding>> {
    let plat = normalize_platform(platform);
    let acct = account_id.trim().to_string();
    if plat.is_empty() || acct.is_empty() {
        return Err(AppError::invalid("平台与账号 ID 不能为空。"));
    }

    let target = node_id.map(str::trim).filter(|s| !s.is_empty());
    db.tx(|tx| {
        if let Some(nid) = target {
            let nodes = load_nodes_tx(tx)?;
            if !nodes.iter().any(|n| n.id == nid) {
                return Err(AppError::invalid(format!("代理节点不存在：{nid}")));
            }
        }

        let mut bindings = load_bindings_tx(tx)?;
        bindings.retain(|b| !(b.platform == plat && b.account_id == acct));
        if let Some(nid) = target {
            bindings.push(AccountProxyBinding {
                platform: plat,
                account_id: acct,
                node_id: nid.to_string(),
                allocation_mode: BindingAllocationMode::Manual,
                priority_score: None,
            });
        }
        save_bindings_tx(tx, &bindings)?;
        Ok(bindings)
    })
}

/// 按最小负载优先将一批账号均衡分配到当前启用中的代理节点。
pub fn auto_assign_accounts(
    db: &Db,
    platform: &str,
    account_ids: &[String],
    mode: AutoAssignMode,
) -> Result<AutoAssignOutcome> {
    let plat = normalize_platform(platform);
    if plat.is_empty() {
        return Err(AppError::invalid("平台标识不能为空。"));
    }
    db.tx(|tx| {
        let mut enabled_nodes: Vec<ProxyNode> = load_nodes_tx(tx)?
            .into_iter()
            .filter(|n| n.enabled)
            .collect();
        if mode == AutoAssignMode::SmartExclusive {
            enabled_nodes
                .retain(|n| n.quality.as_ref().map(|q| q.grade) != Some(NodeQualityGrade::F));
            enabled_nodes.sort_by(|a, b| {
                let ga = a.quality.as_ref().map(|q| q.grade.rank()).unwrap_or(3);
                let gb = b.quality.as_ref().map(|q| q.grade.rank()).unwrap_or(3);
                let sa = a.quality.as_ref().map(|q| q.score).unwrap_or(55);
                let sb = b.quality.as_ref().map(|q| q.score).unwrap_or(55);
                let la = a.quality.as_ref().and_then(|q| q.latency_ms).unwrap_or(500);
                let lb = b.quality.as_ref().and_then(|q| q.latency_ms).unwrap_or(500);
                gb.cmp(&ga)
                    .then_with(|| sb.cmp(&sa))
                    .then_with(|| la.cmp(&lb))
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        if enabled_nodes.is_empty() {
            return Err(AppError::invalid(
                "没有已启用的代理节点，请先在节点池中添加并启用至少一个节点。",
            ));
        }
        let enabled_ids: BTreeSet<&str> = enabled_nodes.iter().map(|n| n.id.as_str()).collect();

        // 去重并保序
        let mut unique_accounts: Vec<String> = Vec::new();
        let mut seen = BTreeSet::new();
        for id in account_ids {
            let trimmed = id.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                unique_accounts.push(trimmed.to_string());
            }
        }

        let mut bindings = load_bindings_tx(tx)?;
        if matches!(
            mode,
            AutoAssignMode::RebalanceAll | AutoAssignMode::SmartExclusive
        ) {
            let target_set: BTreeSet<&str> = unique_accounts.iter().map(String::as_str).collect();
            bindings
                .retain(|b| !(b.platform == plat && target_set.contains(b.account_id.as_str())));
        } else {
            // 清理指向已删除/已停用节点的旧绑定，让这些账号被重新分配。
            bindings.retain(|b| !(b.platform == plat && !enabled_ids.contains(b.node_id.as_str())));
        }

        // 统计各启用节点的当前负载（含其它平台已绑定的账号，保证全局均衡）
        let mut loads: BTreeMap<String, usize> = enabled_nodes
            .iter()
            .map(|n| (n.id.clone(), 0usize))
            .collect();
        for b in &bindings {
            if let Some(count) = loads.get_mut(&b.node_id) {
                *count += 1;
            }
        }

        let mut assigned = 0usize;
        let mut exclusive_assigned = 0usize;
        let mut shared_overflow_assigned = 0usize;
        for acct in &unique_accounts {
            let already_bound = bindings
                .iter()
                .any(|b| b.platform == plat && b.account_id == *acct);
            if already_bound {
                continue;
            }
            // 挑负载最小的启用节点（负载相同时按节点列表顺序稳定选择）
            let best_node_id = enabled_nodes
                .iter()
                .min_by_key(|n| loads.get(&n.id).copied().unwrap_or(0))
                .map(|n| n.id.clone())
                .expect("enabled_nodes is non-empty");
            let prev_load = loads.get(&best_node_id).copied().unwrap_or(0);
            *loads.entry(best_node_id.clone()).or_insert(0) += 1;
            let allocation_mode = if prev_load == 0 {
                exclusive_assigned += 1;
                BindingAllocationMode::Exclusive
            } else {
                shared_overflow_assigned += 1;
                BindingAllocationMode::SharedOverflow
            };
            bindings.push(AccountProxyBinding {
                platform: plat.clone(),
                account_id: acct.clone(),
                node_id: best_node_id,
                allocation_mode,
                priority_score: None,
            });
            assigned += 1;
        }

        save_bindings_tx(tx, &bindings)?;
        Ok(AutoAssignOutcome {
            platform: plat,
            assigned,
            total_accounts: unique_accounts.len(),
            enabled_nodes: enabled_nodes.len(),
            bindings,
            exclusive_assigned,
            shared_overflow_assigned,
            unassigned_due_to_cap: 0,
            warnings: Vec::new(),
        })
    })
}

/// 生成网关运行时查找表：同时索引 `"{platform}:{account_id}"` 与 `"{account_id}"` → `proxy_url`。
/// 只包含处于启用状态的节点。
pub fn resolved_proxy_map(db: &Db) -> BTreeMap<String, String> {
    let nodes: BTreeMap<String, String> = list_nodes(db)
        .into_iter()
        .filter(|n| n.enabled)
        .map(|n| (n.id, n.url))
        .collect();
    let mut out = BTreeMap::new();
    for b in list_bindings(db) {
        if let Some(url) = nodes.get(&b.node_id) {
            out.insert(format!("{}:{}", b.platform, b.account_id), url.clone());
            out.entry(b.account_id).or_insert_with(|| url.clone());
        }
    }
    out
}

/// 查单个账号是否绑定了启用的专属代理节点（按候选标识依次匹配，大小写不敏感）。
pub fn resolved_proxy_for_account(db: &Db, platform: &str, keys: &[&str]) -> Option<String> {
    let plat = platform.trim().to_ascii_lowercase();
    if plat.is_empty() {
        return None;
    }
    let bindings = list_bindings(db);
    let node_id = keys.iter().find_map(|raw| {
        let k = raw.trim();
        if k.is_empty() {
            return None;
        }
        bindings
            .iter()
            .find(|b| b.platform == plat && b.account_id.eq_ignore_ascii_case(k))
            .map(|b| b.node_id.clone())
    })?;
    list_nodes(db)
        .into_iter()
        .find(|n| n.enabled && n.id == node_id)
        .map(|n| n.url)
}

/// 根据节点 ID 查已启用代理节点的地址。
pub fn resolved_node_url(db: &Db, node_id: &str) -> Option<String> {
    let id = node_id.trim();
    if id.is_empty() {
        return None;
    }
    list_nodes(db)
        .into_iter()
        .find(|n| n.enabled && n.id == id)
        .map(|n| n.url)
}

/// 根据节点 ID 查已启用代理节点的地址（`Result` 形态便捷包装）。
pub fn resolve_node_url(db: &Db, node_id: &str) -> Result<Option<String>> {
    Ok(resolved_node_url(db, node_id))
}

/// 检查网关是否开启了「强代理隔离（Fail-Closed）」模式。
/// 读取失败或策略 JSON 损坏时按 Fail-Closed 返回 `true`，绝不静默降级直连。
pub fn strict_isolation_enabled(db: &Db) -> bool {
    match settings::get_opt::<serde_json::Value>(db, KEY_ROUTING_POLICY) {
        Ok(Some(v)) => v
            .get("strictProxyIsolation")
            .and_then(|b| b.as_bool())
            .unwrap_or(false),
        Ok(None) => false,
        Err(err) => {
            tracing::error!(%err, "读取路由策略失败，强代理隔离按 Fail-Closed 视为开启");
            true
        }
    }
}

/// 解析某个账号应走的出站代理：
/// 1. 优先命中 `platforms` 下任一已启用的账号专属绑定节点；
/// 2. 未命中且开启了 `strictProxyIsolation` 时，直接 Fail-Closed 返回 `Err` 阻断出站；
/// 3. 否则回退到 `global_fallback`（`None` 表示直连）。
pub fn resolve_account_proxy_checked(
    db: &Db,
    platforms: &[&str],
    candidates: &[&str],
    global_fallback: Option<&str>,
) -> Result<Option<String>> {
    for platform in platforms {
        if let Some(url) = resolved_proxy_for_account(db, platform, candidates) {
            return Ok(Some(url));
        }
    }
    if strict_isolation_enabled(db) {
        return Err(AppError::invalid(
            "强代理隔离已开启：当前账号未绑定专属代理节点，已拦截出站请求（请先在「线路与体检」或账号抽屉中绑定节点）",
        ));
    }
    Ok(global_fallback
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string))
}

/// 从 `gateway.routing_policy.accountMachinePins` 查找某个账号绑定的固定机器码
///（供不依赖 gateway crate 的订阅层如 ZCode 控制面探活复用）。
pub fn pinned_machine_id_for_account(
    db: &Db,
    platforms: &[&str],
    candidates: &[&str],
) -> Option<String> {
    let v = settings::get_or::<serde_json::Value>(db, KEY_ROUTING_POLICY, serde_json::Value::Null);
    let pins = v.get("accountMachinePins")?.as_object()?;
    let lookup = |key: &str| -> Option<String> {
        let lower = key.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return None;
        }
        pins.iter()
            .find(|(k, _)| k.trim().eq_ignore_ascii_case(&lower))
            .and_then(|(_, val)| val.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    for platform in platforms {
        let plat = normalize_platform(platform);
        if plat.is_empty() {
            continue;
        }
        for raw in candidates {
            let cand = raw.trim();
            if cand.is_empty() {
                continue;
            }
            if let Some(hit) = lookup(&format!("{plat}:{cand}")) {
                return Some(hit);
            }
        }
    }
    for raw in candidates {
        if let Some(hit) = lookup(raw) {
            return Some(hit);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upsert_bind_delete_and_resolve_round_trip() {
        let db = Db::open_in_memory().unwrap();
        let n1 = upsert_node(
            &db,
            ProxyNodeInput {
                name: "JP-01".into(),
                url: "http://127.0.0.1:7890".into(),
                region: Some("JP".into()),
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();
        let n2 = upsert_node(
            &db,
            ProxyNodeInput {
                name: "US-01".into(),
                url: "socks5://127.0.0.1:7891".into(),
                region: Some("US".into()),
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();

        let bindings = bind_account(&db, "chatgpt", "acc-1", Some(&n1.id)).unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].allocation_mode, BindingAllocationMode::Manual);
        let map = resolved_proxy_map(&db);
        assert_eq!(
            map.get("chatgpt:acc-1").map(String::as_str),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            map.get("acc-1").map(String::as_str),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            resolved_proxy_for_account(&db, "chatgpt", &["acc-1", "other@example.com"]).as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            resolved_proxy_for_account(&db, "claude", &["acc-1"]).as_deref(),
            None
        );
        assert_eq!(
            resolved_node_url(&db, &n1.id).as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            resolve_node_url(&db, &n1.id).unwrap().as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(resolved_node_url(&db, "nonexistent"), None);

        // 删除节点应级联清理绑定
        assert!(delete_node(&db, &n1.id).unwrap());
        assert!(list_bindings(&db).is_empty());
        assert!(resolved_proxy_map(&db).is_empty());
        assert_eq!(list_nodes(&db), vec![n2]);
    }

    #[test]
    fn auto_assign_balances_across_enabled_nodes_only() {
        let db = Db::open_in_memory().unwrap();
        let n1 = upsert_node(
            &db,
            ProxyNodeInput {
                name: "Node A".into(),
                url: "http://127.0.0.1:8001".into(),
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();
        let n2 = upsert_node(
            &db,
            ProxyNodeInput {
                name: "Node B".into(),
                url: "http://127.0.0.1:8002".into(),
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();
        let _disabled = upsert_node(
            &db,
            ProxyNodeInput {
                name: "Node Off".into(),
                url: "http://127.0.0.1:8003".into(),
                enabled: false,
                ..Default::default()
            },
        )
        .unwrap();

        let ids = vec!["a1".into(), "a2".into(), "a3".into(), "a4".into()];
        let out =
            auto_assign_accounts(&db, "antigravity", &ids, AutoAssignMode::UnboundOnly).unwrap();
        assert_eq!(out.assigned, 4);
        assert_eq!(out.enabled_nodes, 2);
        let c1 = out.bindings.iter().filter(|b| b.node_id == n1.id).count();
        let c2 = out.bindings.iter().filter(|b| b.node_id == n2.id).count();
        assert_eq!(c1, 2);
        assert_eq!(c2, 2);

        // UnboundOnly 再次调用不重复变动
        let out2 =
            auto_assign_accounts(&db, "antigravity", &ids, AutoAssignMode::UnboundOnly).unwrap();
        assert_eq!(out2.assigned, 0);

        // RebalanceAll 重新分配全部 4 个
        let out3 =
            auto_assign_accounts(&db, "antigravity", &ids, AutoAssignMode::RebalanceAll).unwrap();
        assert_eq!(out3.assigned, 4);
    }

    #[test]
    fn resolve_account_proxy_checked_enforces_strict_isolation() {
        let db = Db::open_in_memory().unwrap();
        let enabled = upsert_node(
            &db,
            ProxyNodeInput {
                name: "JP-Strict".into(),
                url: "http://127.0.0.1:7890".into(),
                region: Some("JP".into()),
                enabled: true,
                ..Default::default()
            },
        )
        .unwrap();
        let disabled = upsert_node(
            &db,
            ProxyNodeInput {
                name: "US-Disabled".into(),
                url: "http://127.0.0.1:7891".into(),
                region: Some("US".into()),
                enabled: false,
                ..Default::default()
            },
        )
        .unwrap();
        bind_account(&db, "chatgpt", "bound-acc", Some(&enabled.id)).unwrap();
        bind_account(&db, "chatgpt", "disabled-acc", Some(&disabled.id)).unwrap();

        assert!(!strict_isolation_enabled(&db));
        assert_eq!(
            resolve_account_proxy_checked(
                &db,
                &["chatgpt", "codex"],
                &["bound-acc"],
                Some("http://127.0.0.1:9999"),
            )
            .unwrap()
            .as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            resolve_account_proxy_checked(
                &db,
                &["chatgpt", "codex"],
                &["unbound-acc"],
                Some("http://127.0.0.1:9999"),
            )
            .unwrap()
            .as_deref(),
            Some("http://127.0.0.1:9999")
        );

        settings::set(
            &db,
            KEY_ROUTING_POLICY,
            &serde_json::json!({
                "strictProxyIsolation": true,
                "accountMachinePins": {
                    "zcode:acc-z": "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2"
                }
            }),
        )
        .unwrap();
        assert!(strict_isolation_enabled(&db));
        assert_eq!(
            resolve_account_proxy_checked(
                &db,
                &["chatgpt", "codex"],
                &["bound-acc"],
                Some("http://127.0.0.1:9999"),
            )
            .unwrap()
            .as_deref(),
            Some("http://127.0.0.1:7890")
        );
        let err_unbound = resolve_account_proxy_checked(
            &db,
            &["chatgpt", "codex"],
            &["unbound-acc"],
            Some("http://127.0.0.1:9999"),
        )
        .unwrap_err();
        assert!(err_unbound.message.contains("强代理隔离已开启"));
        let err_disabled =
            resolve_account_proxy_checked(&db, &["chatgpt", "codex"], &["disabled-acc"], None)
                .unwrap_err();
        assert!(err_disabled.message.contains("强代理隔离已开启"));
        assert_eq!(
            pinned_machine_id_for_account(&db, &["zcode"], &["acc-z"]).as_deref(),
            Some("a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2")
        );
    }

    #[test]
    fn batch_upsert_dedups_by_url_and_clash_proxy_name_and_updates_quality() {
        let db = Db::open_in_memory().unwrap();
        let (c1, u1, nodes1) = upsert_nodes_batch(
            &db,
            &[
                ProxyNodeInput {
                    name: "🇯🇵 日本 01".into(),
                    url: "socks5h://127.0.0.1:18101".into(),
                    region: Some("JP".into()),
                    enabled: true,
                    source: Some(ProxyNodeSource::ClashVerge),
                    clash_proxy_name: Some("🇯🇵 日本 01".into()),
                    clash_listener_port: Some(18101),
                    ..Default::default()
                },
                ProxyNodeInput {
                    name: "🇺🇸 美国 01".into(),
                    url: "socks5h://127.0.0.1:18102".into(),
                    region: Some("US".into()),
                    enabled: true,
                    source: Some(ProxyNodeSource::ClashVerge),
                    clash_proxy_name: Some("🇺🇸 美国 01".into()),
                    clash_listener_port: Some(18102),
                    ..Default::default()
                },
            ],
        )
        .unwrap();
        assert_eq!((c1, u1, nodes1.len()), (2, 0, 2));
        let jp_id = nodes1[0].id.clone();
        let us_id = nodes1[1].id.clone();

        // 1) 同 clash_proxy_name 换了端口 -> 原地更新，不新建重复节点
        // 2) 同 normalized URL (带尾斜杠、大写 scheme) -> 原地更新，不新建重复节点
        let (c2, u2, nodes2) = upsert_nodes_batch(
            &db,
            &[
                ProxyNodeInput {
                    name: "🇯🇵 日本 01 (新端口)".into(),
                    url: "socks5h://127.0.0.1:18199".into(),
                    region: Some("JP".into()),
                    enabled: true,
                    source: Some(ProxyNodeSource::ClashVerge),
                    clash_proxy_name: Some("🇯🇵 日本 01".into()),
                    clash_listener_port: Some(18199),
                    ..Default::default()
                },
                ProxyNodeInput {
                    name: "US-01 Renamed".into(),
                    url: "SOCKS5H://127.0.0.1:18102/".into(),
                    region: Some("US".into()),
                    enabled: true,
                    ..Default::default()
                },
            ],
        )
        .unwrap();
        assert_eq!((c2, u2, nodes2.len()), (0, 2, 2));
        assert_eq!(nodes2[0].id, jp_id);
        assert_eq!(nodes2[0].clash_listener_port, Some(18199));
        assert_eq!(nodes2[0].url, "socks5h://127.0.0.1:18199");
        assert_eq!(nodes2[1].id, us_id);
        assert_eq!(nodes2[1].name, "US-01 Renamed");

        // 写回质量评分
        let q = ProxyNodeQuality {
            grade: NodeQualityGrade::S,
            score: 94,
            latency_ms: Some(118),
            exit_ip: Some("198.51.100.10".into()),
            country: Some("US".into()),
            colo: Some("LAX".into()),
            asn: Some("AS7922".into()),
            org: Some("Comcast".into()),
            purity: IpPurityClass::Residential,
            services: ServiceReachability {
                openai: Some(true),
                claude: Some(true),
                google: Some(true),
                cursor: Some(true),
                cn: Some(false),
            },
            geo_risk: "low".into(),
            checked_at: "2026-12-23T00:00:00Z".into(),
            summary: "S 级 · US 住宅 IP".into(),
        };
        let q_updated = update_node_qualities(&db, &[(us_id.clone(), q.clone())]).unwrap();
        assert_eq!(q_updated, 1);
        let reloaded = list_nodes(&db);
        let us = reloaded.iter().find(|n| n.id == us_id).unwrap();
        assert_eq!(us.quality.as_ref(), Some(&q));
        assert_eq!(NodeQualityGrade::S.rank(), 5);
        assert_eq!(NodeQualityGrade::F.rank(), 1);
    }

    #[test]
    fn backwards_compatible_deserialization_of_legacy_json() {
        let legacy_node_json = r#"{
            "id": "node_legacy",
            "name": "Old Node",
            "url": "http://127.0.0.1:7890",
            "region": "JP",
            "enabled": true,
            "createdAt": "2025-01-01T00:00:00Z"
        }"#;
        let node: ProxyNode = serde_json::from_str(legacy_node_json).unwrap();
        assert_eq!(node.id, "node_legacy");
        assert_eq!(node.source, None);
        assert_eq!(node.clash_proxy_name, None);
        assert_eq!(node.clash_listener_port, None);
        assert_eq!(node.quality, None);

        let legacy_binding_json = r#"{
            "platform": "claude",
            "accountId": "acc_1",
            "nodeId": "node_legacy"
        }"#;
        let binding: AccountProxyBinding = serde_json::from_str(legacy_binding_json).unwrap();
        assert_eq!(binding.allocation_mode, BindingAllocationMode::Manual);
        assert_eq!(binding.priority_score, None);

        let legacy_outcome_json = r#"{
            "platform": "claude",
            "assigned": 1,
            "totalAccounts": 1,
            "enabledNodes": 1,
            "bindings": []
        }"#;
        let outcome: AutoAssignOutcome = serde_json::from_str(legacy_outcome_json).unwrap();
        assert_eq!(outcome.exclusive_assigned, 0);
        assert_eq!(outcome.shared_overflow_assigned, 0);
        assert_eq!(outcome.unassigned_due_to_cap, 0);
        assert!(outcome.warnings.is_empty());

        let db = Db::open_in_memory().unwrap();
        replace_bindings(
            &db,
            &[AccountProxyBinding {
                platform: "CLAUDE".into(),
                account_id: "acc_1".into(),
                node_id: "node_legacy".into(),
                allocation_mode: BindingAllocationMode::Exclusive,
                priority_score: Some(920),
            }],
        )
        .unwrap();
        let loaded = list_bindings(&db);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].platform, "claude");
        assert_eq!(loaded[0].allocation_mode, BindingAllocationMode::Exclusive);
        assert_eq!(loaded[0].priority_score, Some(920));
    }
}
