//! Clash Verge / Clash Verge Rev 跨平台自动发现、零依赖 YAML 解析、多端口监听器导入与安全配置注入。
//!
//! 设计原则：
//! - **零外部 YAML 依赖**：针对 Clash Verge Rev（Rust `serde_yaml`）实际产出的 0 缩进序列项
//!   （`listeners:\n- name: ...`）、常规缩进序列项（`  - name: ...`）以及流式内联映射
//!   （`- {name: ..., type: ...}`）提供精确解析。
//! - **零密钥泄漏**：`secret` 仅在内存中用于访问本机 Mihomo REST API，绝不写入返回值或日志；
//!   订阅链接 `url` 一律不读取、不返回、不打日志。
//! - **非破坏性配置注入与可回滚**：写入 Merge YAML / `Script.js` 前先生成带时间戳的
//!   `.aetherhub.bak.<ts>` 备份并将最新备份路径持久化至 SQLite 设置项
//!   `gateway.clash_verge.last_backup`，使用幂等围栏块避免重复叠加。

use aetherhub_core::{now_iso, AppError, Result};
use aetherhub_store::proxy_nodes::{
    upsert_nodes_batch, ProxyNode, ProxyNodeInput, ProxyNodeSource,
};
use aetherhub_store::{settings, Db};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const SETTING_CLASH_LAST_BACKUP: &str = "gateway.clash_verge.last_backup";
pub const YAML_FENCE_START: &str = "# >>> AETHERHUB_MULTI_PORT_LISTENERS_START >>>";
pub const YAML_FENCE_END: &str = "# <<< AETHERHUB_MULTI_PORT_LISTENERS_END <<<";
pub const JS_FENCE_START: &str = "// >>> AETHERHUB_MULTI_PORT_LISTENERS_START >>>";
pub const JS_FENCE_END: &str = "// <<< AETHERHUB_MULTI_PORT_LISTENERS_END <<<";
pub const DEFAULT_BASE_PORT: u16 = 18200;

fn default_base_port() -> u16 {
    DEFAULT_BASE_PORT
}

fn default_strategy() -> String {
    "merge".to_string()
}

fn default_listener_type() -> String {
    "socks".to_string()
}

/// Clash Verge / Mihomo 中已配置或待生成的本地多端口监听器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClashListenerInfo {
    pub name: String,
    pub listener_type: String,
    pub listen: String,
    pub port: u16,
    pub proxy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    pub proxy_url: String,
}

/// Clash Verge 中解析出的真实可用代理节点（已过滤策略组与流量/到期信息伪节点）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClashProxyInfo {
    pub name: String,
    pub proxy_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listener_port: Option<u16>,
}

/// Clash Verge 自动发现与 Mihomo 实时状态探测结果（绝不包含 `secret` 或订阅 URL）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClashVergeDetection {
    pub found: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_profile_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_profile_merge_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixed_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller_url: Option<String>,
    pub controller_reachable: bool,
    pub existing_listeners: Vec<ClashListenerInfo>,
    pub proxies: Vec<ClashProxyInfo>,
    #[serde(default)]
    pub notes: Vec<String>,
}

/// 将 Clash Verge 多端口监听器导入代理节点池的选项。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClashImportOptions {
    #[serde(default)]
    pub custom_dir: Option<String>,
    /// 若指定，仅导入 `proxy` 或监听器 `name` 命中该列表的节点。
    #[serde(default)]
    pub selected_names: Option<Vec<String>>,
    /// 预留开关：当前仅对已存在监听端口的节点做入池导入。
    #[serde(default)]
    pub only_with_listeners: bool,
}

/// 导入 Clash Verge 节点到节点池的结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClashImportOutcome {
    pub created: usize,
    pub updated: usize,
    pub skipped: usize,
    pub total_imported: usize,
    pub nodes: Vec<ProxyNode>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// 自动为 Clash Verge 节点生成并写入多端口监听器（Merge YAML / Script.js）的选项。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClashApplyListenersOptions {
    #[serde(default)]
    pub custom_dir: Option<String>,
    #[serde(default = "default_base_port")]
    pub base_port: u16,
    /// `"merge"`（默认，写入活跃配置的 Merge YAML）或 `"script"`（写入 `profiles/Script.js`）。
    #[serde(default = "default_strategy")]
    pub strategy: String,
    /// `"socks"`（默认） / `"mixed"` / `"http"`。
    #[serde(default = "default_listener_type")]
    pub listener_type: String,
    /// 可选节点名子集；为空时覆盖所有尚未分配端口的真实节点。
    #[serde(default)]
    pub proxy_names: Option<Vec<String>>,
    /// `true` 时只生成端口规划与 YAML/JS 预览，不写磁盘。
    #[serde(default)]
    pub dry_run: bool,
}

impl Default for ClashApplyListenersOptions {
    fn default() -> Self {
        Self {
            custom_dir: None,
            base_port: default_base_port(),
            strategy: default_strategy(),
            listener_type: default_listener_type(),
            proxy_names: None,
            dry_run: false,
        }
    }
}

/// 多端口监听器配置注入结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClashApplyListenersOutcome {
    pub applied: bool,
    pub strategy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    pub listeners_count: usize,
    pub listeners: Vec<ClashListenerInfo>,
    pub reloaded: bool,
    pub yaml_preview: String,
    pub message: String,
}

/// 回滚最近一次多端口监听器配置修改的结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClashRollbackOutcome {
    pub restored: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_path: Option<String>,
    pub reloaded: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LastBackupRecord {
    target_path: String,
    backup_path: Option<String>,
    existed: bool,
    created_at: String,
}

#[derive(Debug, Default)]
struct InternalDiscovery {
    detection: ClashVergeDetection,
    controller_secret: Option<String>,
    runtime_config_path: Option<PathBuf>,
    script_path: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// 跨平台目录发现
// ---------------------------------------------------------------------------

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    } else if trimmed == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    PathBuf::from(trimmed)
}

/// 列出当前操作系统下所有 Clash Verge / Clash Verge Rev 候选配置目录。
pub fn candidate_config_dirs(custom_dir: Option<&str>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(custom) = custom_dir.map(str::trim).filter(|s| !s.is_empty()) {
        dirs.push(expand_tilde(custom));
    }

    #[cfg(target_os = "macos")]
    if let Some(home) = home_dir() {
        let app_support = home.join("Library").join("Application Support");
        dirs.push(app_support.join("io.github.clash-verge-rev.clash-verge-rev"));
        dirs.push(app_support.join("io.github.zzzgydi.clash-verge"));
        dirs.push(home.join(".config").join("clash-verge"));
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
            dirs.push(appdata.join("io.github.clash-verge-rev.clash-verge-rev"));
            dirs.push(appdata.join("io.github.zzzgydi.clash-verge"));
        }
        if let Some(home) = home_dir() {
            dirs.push(home.join(".config").join("clash-verge"));
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let xdg_data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|h| h.join(".local").join("share")));
        if let Some(data) = xdg_data {
            dirs.push(data.join("io.github.clash-verge-rev.clash-verge-rev"));
            dirs.push(data.join("io.github.zzzgydi.clash-verge"));
        }
        if let Some(home) = home_dir() {
            dirs.push(home.join(".config").join("clash-verge"));
        }
    }

    // 去重并保持优先级顺序
    let mut seen = HashSet::new();
    dirs.retain(|p| seen.insert(p.clone()));
    dirs
}

fn has_clash_marker_files(dir: &Path) -> bool {
    [
        "config.yaml",
        "verge.yaml",
        "profiles.yaml",
        "clash-verge.yaml",
    ]
    .iter()
    .any(|f| dir.join(f).is_file())
}

fn find_clash_config_dir(custom_dir: Option<&str>) -> Option<PathBuf> {
    let candidates = candidate_config_dirs(custom_dir);
    if let Some(hit) = candidates
        .iter()
        .find(|d| d.is_dir() && has_clash_marker_files(d))
    {
        return Some(hit.clone());
    }
    candidates.into_iter().find(|d| d.is_dir())
}

// ---------------------------------------------------------------------------
// 地区识别与伪节点过滤
// ---------------------------------------------------------------------------

const META_PROXY_TYPES: &[&str] = &[
    "selector",
    "urltest",
    "url-test",
    "fallback",
    "loadbalance",
    "load-balance",
    "direct",
    "reject",
    "rejectdrop",
    "reject-drop",
    "pass",
    "compatible",
    "relay",
];

const INFO_BANNER_KEYWORDS: &[&str] = &[
    "剩余流量",
    "套餐到期",
    "官网",
    "到期时间",
    "距离下次重置",
    "下次重置",
    "重置剩余",
    "流量重置",
    "最新地址",
    "防失联",
    "公告",
    "traffic",
    "expire",
    "expired",
    "reset",
    "remaining",
    "subscription",
];

/// 判断节点类型或名称是否属于策略组 / 内置伪节点 / 机场信息横幅节点。
pub fn is_info_or_meta_proxy(name: &str, proxy_type: Option<&str>) -> bool {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return true;
    }
    if let Some(pt) = proxy_type.map(str::trim).filter(|s| !s.is_empty()) {
        let lower_type = pt.to_ascii_lowercase();
        if META_PROXY_TYPES.contains(&lower_type.as_str()) {
            return true;
        }
    }
    let upper = trimmed_name.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "DIRECT" | "REJECT" | "REJECT-DROP" | "GLOBAL" | "COMPATIBLE" | "PASS"
    ) {
        return true;
    }
    let lower = trimmed_name.to_lowercase();
    INFO_BANNER_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn has_ascii_code_token(text: &str, code: &str) -> bool {
    let bytes = text.as_bytes();
    let needle = code.as_bytes();
    if needle.is_empty() || bytes.len() < needle.len() {
        return false;
    }
    for i in 0..=bytes.len() - needle.len() {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let left_ok = i == 0 || !bytes[i - 1].is_ascii_alphabetic();
            let right_ok =
                i + needle.len() == bytes.len() || !bytes[i + needle.len()].is_ascii_alphabetic();
            if left_ok && right_ok {
                return true;
            }
        }
    }
    false
}

/// 从节点名称中的国旗 Emoji、中文地名、英文国家/城市名或 ISO 两位代码推断地区代码。
pub fn infer_region_from_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_lowercase();

    let rules: &[(&str, &[&str], &[&str])] = &[
        (
            "JP",
            &[
                "🇯🇵", "日本", "东京", "大阪", "福冈", "tokyo", "osaka", "japan",
            ],
            &["JP"],
        ),
        (
            "US",
            &[
                "🇺🇸",
                "美国",
                "洛杉矶",
                "硅谷",
                "圣何塞",
                "纽约",
                "西雅图",
                "芝加哥",
                "达拉斯",
                "美西",
                "美东",
                "united states",
                "america",
                "los angeles",
                "silicon valley",
                "san jose",
                "seattle",
                "new york",
                "dallas",
                "chicago",
            ],
            &["US", "USA"],
        ),
        ("SG", &["🇸🇬", "新加坡", "狮城", "singapore"], &["SG", "SGP"]),
        (
            "TW",
            &[
                "🇹🇼", "台湾", "台灣", "台北", "新北", "高雄", "taiwan", "taipei",
            ],
            &["TW", "TWN"],
        ),
        (
            "HK",
            &["🇭🇰", "香港", "hong kong", "hongkong"],
            &["HK", "HKG"],
        ),
        (
            "KR",
            &["🇰🇷", "韩国", "韓國", "首尔", "korea", "seoul"],
            &["KR", "KOR"],
        ),
        (
            "GB",
            &[
                "🇬🇧",
                "英国",
                "英國",
                "伦敦",
                "united kingdom",
                "britain",
                "london",
            ],
            &["GB", "UK"],
        ),
        (
            "DE",
            &["🇩🇪", "德国", "德國", "法兰克福", "germany", "frankfurt"],
            &["DE", "DEU"],
        ),
        (
            "CA",
            &[
                "🇨🇦",
                "加拿大",
                "多伦多",
                "温哥华",
                "canada",
                "toronto",
                "vancouver",
            ],
            &["CA", "CAN"],
        ),
        (
            "AU",
            &[
                "🇦🇺",
                "澳大利亚",
                "澳洲",
                "悉尼",
                "墨尔本",
                "australia",
                "sydney",
            ],
            &["AU", "AUS"],
        ),
        (
            "NL",
            &[
                "🇳🇱",
                "荷兰",
                "荷蘭",
                "阿姆斯特丹",
                "netherlands",
                "amsterdam",
            ],
            &["NL", "NLD"],
        ),
        (
            "FR",
            &["🇫🇷", "法国", "法國", "巴黎", "france", "paris"],
            &["FR", "FRA"],
        ),
        (
            "CH",
            &["🇨🇭", "瑞士", "苏黎世", "switzerland", "zurich"],
            &["CH"],
        ),
        (
            "SE",
            &["🇸🇪", "瑞典", "斯德哥尔摩", "sweden", "stockholm"],
            &["SE"],
        ),
        (
            "IE",
            &["🇮🇪", "爱尔兰", "都柏林", "ireland", "dublin"],
            &["IE"],
        ),
        ("IN", &["🇮🇳", "印度", "孟买", "india", "mumbai"], &["IN"]),
        ("MY", &["🇲🇾", "马来西亚", "吉隆坡", "malaysia"], &["MY"]),
        (
            "TH",
            &["🇹🇭", "泰国", "曼谷", "thailand", "bangkok"],
            &["TH"],
        ),
        ("VN", &["🇻🇳", "越南", "胡志明", "vietnam"], &["VN"]),
        ("PH", &["🇵🇭", "菲律宾", "马尼拉", "philippines"], &["PH"]),
        ("TR", &["🇹🇷", "土耳其", "伊斯坦布尔", "turkey"], &["TR"]),
        ("AR", &["🇦🇷", "阿根廷", "argentina"], &["AR"]),
        ("BR", &["🇧🇷", "巴西", "圣保罗", "brazil"], &["BR"]),
        ("MO", &["🇲🇴", "澳门", "澳門", "macau", "macao"], &["MO"]),
        (
            "RU",
            &["🇷🇺", "俄罗斯", "莫斯科", "russia", "moscow"],
            &["RU"],
        ),
        (
            "CN",
            &[
                "🇨🇳", "中国", "大陆", "回国", "上海", "北京", "广州", "深圳", "china",
            ],
            &["CN"],
        ),
    ];

    for (code, substrings, tokens) in rules {
        if substrings.iter().any(|kw| lower.contains(kw)) {
            return Some((*code).to_string());
        }
        if tokens.iter().any(|tok| has_ascii_code_token(trimmed, tok)) {
            return Some((*code).to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// 零依赖 YAML 解析器（兼容 serde_yaml 0 缩进、标准缩进、内联流式映射）
// ---------------------------------------------------------------------------

fn leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn strip_yaml_inline_comment(raw: &str) -> &str {
    let bytes = raw.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                    return raw[..i].trim_end();
                }
                _ => {}
            }
        }
        i += 1;
    }
    raw.trim_end()
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let cleaned = strip_yaml_inline_comment(raw.trim()).trim();
    if cleaned.len() >= 2 && cleaned.starts_with('\'') && cleaned.ends_with('\'') {
        return cleaned[1..cleaned.len() - 1].replace("''", "'");
    }
    if cleaned.len() >= 2 && cleaned.starts_with('"') && cleaned.ends_with('"') {
        let inner = &cleaned[1..cleaned.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('u') => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if let Ok(code) = u32::from_str_radix(&hex, 16) {
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                                continue;
                            }
                        }
                        out.push_str("\\u");
                        out.push_str(&hex);
                    }
                    Some(other) => {
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    cleaned.to_string()
}

/// 拆分单行 `key: value`（忽略引号内的冒号）。
fn split_yaml_kv(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b':' => {
                    let next_is_sep = i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace();
                    if next_is_sep {
                        let k = unquote_yaml_scalar(&trimmed[..i]);
                        let v = unquote_yaml_scalar(&trimmed[i + 1..]);
                        if !k.is_empty() {
                            return Some((k, v));
                        }
                        return None;
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// 解析内联流式映射 `{ name: foo, type: socks, port: 18101 }`。
fn parse_inline_flow_map(raw: &str) -> Option<BTreeMap<String, String>> {
    let trimmed = strip_yaml_inline_comment(raw.trim()).trim();
    let inner = trimmed.strip_prefix('{')?.strip_suffix('}')?.trim();
    let mut map = BTreeMap::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0usize;
    let mut start = 0usize;
    let bytes = inner.as_bytes();
    let mut i = 0;

    let mut push_segment = |seg: &str| {
        let s = seg.trim();
        if let Some((k, v)) = split_yaml_kv(s) {
            map.insert(k, v);
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else {
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    push_segment(&inner[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    if start <= inner.len() {
        push_segment(&inner[start..]);
    }
    Some(map)
}

fn is_yaml_null(v: &str) -> bool {
    let t = v.trim();
    t.is_empty() || t.eq_ignore_ascii_case("null") || t == "~"
}

/// 提取 YAML 顶层（缩进 0）标量键的值。
pub fn extract_top_level_scalar(yaml: &str, key: &str) -> Option<String> {
    for raw_line in yaml.lines() {
        let line = raw_line.trim_end_matches('\r');
        if leading_spaces(line) != 0 {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('-') {
            continue;
        }
        if let Some((k, v)) = split_yaml_kv(trimmed) {
            if k == key {
                let val = v.trim().to_string();
                if !is_yaml_null(&val) {
                    return Some(val);
                }
                return None;
            }
        }
    }
    None
}

/// 提取顶层序列段（如 `listeners:` / `proxies:` / `items:`）中的每一条映射项。
///
/// 同时支持：
/// - `serde_yaml` 0 缩进序列项（`listeners:\n- name: ...`）
/// - 缩进序列项（`listeners:\n  - name: ...`）
/// - 流式内联映射（`  - {name: ..., type: ...}`）
///
/// 并把二级嵌套 `option:`（供 `profiles.yaml` 读取 `option.merge` / `option.script`）展开成
/// `option.merge`、`option.script` 键。
pub fn extract_yaml_sequence_maps(yaml: &str, section_key: &str) -> Vec<BTreeMap<String, String>> {
    let mut items: Vec<BTreeMap<String, String>> = Vec::new();
    let mut in_section = false;
    let mut item_indent: Option<usize> = None;
    let mut field_indent: Option<usize> = None;
    let mut current: Option<BTreeMap<String, String>> = None;
    let mut nested_prefix: Option<(String, usize)> = None;

    for raw_line in yaml.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = leading_spaces(line);

        if !in_section {
            if indent == 0 && !trimmed.starts_with('-') {
                if let Some((k, v)) = split_yaml_kv(trimmed) {
                    if k == section_key && v.is_empty() {
                        in_section = true;
                    }
                }
            }
            continue;
        }

        // 遇到新的顶层非序列键：当前 section 结束
        if indent == 0
            && !trimmed.starts_with("- ")
            && trimmed != "-"
            && split_yaml_kv(trimmed).is_some()
        {
            break;
        }

        let is_dash = trimmed.starts_with("- ") || trimmed == "-";
        if is_dash {
            let expected_indent = *item_indent.get_or_insert(indent);
            if indent == expected_indent {
                if let Some(prev) = current.take() {
                    if !prev.is_empty() {
                        items.push(prev);
                    }
                }
                field_indent = None;
                nested_prefix = None;
                let rest = trimmed.strip_prefix('-').unwrap_or("").trim();
                let mut map = BTreeMap::new();
                if rest.starts_with('{') {
                    if let Some(flow) = parse_inline_flow_map(rest) {
                        map = flow;
                    }
                } else if let Some((k, v)) = split_yaml_kv(rest) {
                    if !is_yaml_null(&v) {
                        map.insert(k, v);
                    }
                }
                current = Some(map);
                continue;
            }
            // 更深层的嵌套列表（如 proxy 内的 alpn: \n  - h2），直接跳过
            continue;
        }

        let Some(ref mut cur) = current else {
            continue;
        };
        let base_item_indent = item_indent.unwrap_or(0);
        if indent <= base_item_indent {
            continue;
        }

        // 处理二级嵌套对象（例如 profiles.yaml 中的 `option:\n    merge: ...`）
        if let Some((ref prefix, parent_indent)) = nested_prefix {
            if indent > parent_indent {
                if let Some((k, v)) = split_yaml_kv(trimmed) {
                    if !is_yaml_null(&v) {
                        cur.insert(format!("{prefix}.{k}"), v);
                    }
                }
                continue;
            } else {
                nested_prefix = None;
            }
        }

        let expected_field_indent = *field_indent.get_or_insert(indent);
        if indent == expected_field_indent {
            if let Some((k, v)) = split_yaml_kv(trimmed) {
                // 严禁读取或保存敏感订阅 URL 字段
                if k == "url" {
                    continue;
                }
                if v.is_empty() {
                    if k == "option" {
                        nested_prefix = Some((k, indent));
                    }
                } else if !is_yaml_null(&v) {
                    cur.insert(k, v);
                }
            }
        }
    }

    if let Some(last) = current.take() {
        if !last.is_empty() {
            items.push(last);
        }
    }
    items
}

fn build_listener_proxy_url(listener_type: &str, listen: &str, port: u16) -> String {
    let host = match listen.trim() {
        "" | "0.0.0.0" | "::" | "[::]" => "127.0.0.1",
        other => other,
    };
    let scheme = match listener_type.trim().to_ascii_lowercase().as_str() {
        "socks" | "socks5" | "socks5h" => "socks5h",
        _ => "http",
    };
    format!("{scheme}://{host}:{port}")
}

/// 从 YAML 文本中解析 `listeners:` 列表。
pub fn parse_listeners_from_yaml(yaml: &str) -> Vec<ClashListenerInfo> {
    let mut out = Vec::new();
    let mut seen_ports = HashSet::new();
    for map in extract_yaml_sequence_maps(yaml, "listeners") {
        let Some(port) = map
            .get("port")
            .and_then(|s| s.trim().parse::<u16>().ok())
            .filter(|&p| p > 0)
        else {
            continue;
        };
        let Some(proxy) = map
            .get("proxy")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !seen_ports.insert(port) {
            continue;
        }
        let listener_type = map
            .get("type")
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "socks".to_string());
        let listen = map
            .get("listen")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_string());
        let name = map
            .get("name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("listener-{port}"));
        let region = infer_region_from_name(&proxy).or_else(|| infer_region_from_name(&name));
        let proxy_url = build_listener_proxy_url(&listener_type, &listen, port);
        out.push(ClashListenerInfo {
            name,
            listener_type,
            listen,
            port,
            proxy,
            region,
            proxy_url,
        });
    }
    out
}

/// 从 YAML 文本中解析 `proxies:` 真实代理节点列表（自动过滤策略组与信息横幅伪节点）。
pub fn parse_proxies_from_yaml(yaml: &str) -> Vec<ClashProxyInfo> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for map in extract_yaml_sequence_maps(yaml, "proxies") {
        let Some(name) = map
            .get("name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let proxy_type = map
            .get("type")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if is_info_or_meta_proxy(&name, Some(&proxy_type)) {
            continue;
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        let region = infer_region_from_name(&name);
        out.push(ClashProxyInfo {
            name,
            proxy_type,
            region,
            delay_ms: None,
            listener_port: None,
        });
    }
    out
}

fn normalize_controller_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Some(trimmed.to_string());
    }
    if let Some(port) = trimmed.strip_prefix(':') {
        return Some(format!("http://127.0.0.1:{port}"));
    }
    if let Some(rest) = trimmed.strip_prefix("0.0.0.0:") {
        return Some(format!("http://127.0.0.1:{rest}"));
    }
    if let Some(rest) = trimmed.strip_prefix("[::]:") {
        return Some(format!("http://127.0.0.1:{rest}"));
    }
    Some(format!("http://{trimmed}"))
}

// ---------------------------------------------------------------------------
// 自动发现 + Mihomo 实时 API 合并
// ---------------------------------------------------------------------------

fn build_local_controller_client() -> std::result::Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_millis(1500))
        .timeout(Duration::from_millis(2500))
        .build()
}

async fn query_mihomo_live(
    controller_url: &str,
    secret: Option<&str>,
    mixed_port: &mut Option<u16>,
    proxies: &mut Vec<ClashProxyInfo>,
) -> bool {
    let Ok(client) = build_local_controller_client() else {
        return false;
    };

    let apply_auth = |req: reqwest::RequestBuilder| -> reqwest::RequestBuilder {
        if let Some(sec) = secret.map(str::trim).filter(|s| !s.is_empty()) {
            req.header("Authorization", format!("Bearer {sec}"))
        } else {
            req
        }
    };

    let cfg_resp = apply_auth(client.get(format!("{controller_url}/configs")))
        .send()
        .await;
    let Ok(resp) = cfg_resp else {
        return false;
    };
    if !resp.status().is_success() {
        return false;
    }
    if let Ok(json) = resp.json::<serde_json::Value>().await {
        if let Some(mp) = json
            .get("mixed-port")
            .and_then(|v| v.as_u64())
            .filter(|&p| p > 0 && p <= u16::MAX as u64)
        {
            *mixed_port = Some(mp as u16);
        }
    }

    if let Ok(pr_resp) = apply_auth(client.get(format!("{controller_url}/proxies")))
        .send()
        .await
    {
        if pr_resp.status().is_success() {
            if let Ok(json) = pr_resp.json::<serde_json::Value>().await {
                if let Some(obj) = json.get("proxies").and_then(|v| v.as_object()) {
                    let mut idx_by_name: HashMap<String, usize> = proxies
                        .iter()
                        .enumerate()
                        .map(|(i, p)| (p.name.clone(), i))
                        .collect();

                    for (name, val) in obj {
                        let ptype = val
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        if is_info_or_meta_proxy(name, Some(&ptype)) {
                            continue;
                        }
                        let delay_ms =
                            val.get("history")
                                .and_then(|h| h.as_array())
                                .and_then(|arr| {
                                    arr.iter().rev().find_map(|item| {
                                        item.get("delay")
                                            .and_then(|d| d.as_u64())
                                            .filter(|&d| d > 0)
                                    })
                                });
                        if let Some(&idx) = idx_by_name.get(name) {
                            if delay_ms.is_some() {
                                proxies[idx].delay_ms = delay_ms;
                            }
                            if proxies[idx].proxy_type.is_empty() && !ptype.is_empty() {
                                proxies[idx].proxy_type = ptype;
                            }
                        } else {
                            let idx = proxies.len();
                            proxies.push(ClashProxyInfo {
                                name: name.clone(),
                                proxy_type: ptype,
                                region: infer_region_from_name(name),
                                delay_ms,
                                listener_port: None,
                            });
                            idx_by_name.insert(name.clone(), idx);
                        }
                    }
                }
            }
        }
    }

    true
}

fn percent_encode_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// 可选的 Mihomo 单节点实时延迟探测（`GET /proxies/{name}/delay`，2.5s 超时，不经过系统代理）。
pub async fn probe_mihomo_proxy_delay(
    controller_url: &str,
    secret: Option<&str>,
    proxy_name: &str,
) -> Option<u64> {
    let base = normalize_controller_url(controller_url)?;
    let client = build_local_controller_client().ok()?;
    let encoded = percent_encode_path_segment(proxy_name.trim());
    let url = format!(
        "{base}/proxies/{encoded}/delay?timeout=2500&url=http://www.gstatic.com/generate_204"
    );
    let mut req = client.get(url);
    if let Some(sec) = secret.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header("Authorization", format!("Bearer {sec}"));
    }
    let resp = req.send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let json = resp.json::<serde_json::Value>().await.ok()?;
    json.get("delay")
        .and_then(|v| v.as_u64())
        .filter(|&d| d > 0)
}

async fn reload_mihomo_config(
    controller_url: Option<&str>,
    secret: Option<&str>,
    runtime_config_path: Option<&Path>,
) -> bool {
    let Some(base) = controller_url else {
        return false;
    };
    let Ok(client) = build_local_controller_client() else {
        return false;
    };
    let mut req = client.put(format!("{base}/configs?force=true"));
    if let Some(sec) = secret.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header("Authorization", format!("Bearer {sec}"));
    }
    let body = match runtime_config_path.and_then(|p| p.to_str()) {
        Some(path) => serde_json::json!({ "path": path }),
        None => serde_json::json!({}),
    };
    matches!(req.json(&body).send().await, Ok(r) if r.status().is_success())
}

async fn discover_internal(custom_dir: Option<&str>) -> InternalDiscovery {
    let mut out = InternalDiscovery {
        detection: ClashVergeDetection {
            found: false,
            config_dir: None,
            active_profile_name: None,
            active_profile_merge_path: None,
            mixed_port: None,
            controller_url: None,
            controller_reachable: false,
            existing_listeners: Vec::new(),
            proxies: Vec::new(),
            notes: Vec::new(),
        },
        controller_secret: None,
        runtime_config_path: None,
        script_path: None,
    };

    let Some(dir) = find_clash_config_dir(custom_dir) else {
        out.detection
            .notes
            .push("未自动发现 Clash Verge / Clash Verge Rev 配置目录，可手动指定目录路径。".into());
        return out;
    };

    out.detection.found = true;
    out.detection.config_dir = Some(dir.to_string_lossy().into_owned());

    let clash_verge_yaml = dir.join("clash-verge.yaml");
    let config_yaml = dir.join("config.yaml");
    let verge_yaml = dir.join("verge.yaml");
    let profiles_yaml = dir.join("profiles.yaml");
    let profiles_dir = dir.join("profiles");

    let clash_verge_text = std::fs::read_to_string(&clash_verge_yaml).ok();
    let config_text = std::fs::read_to_string(&config_yaml).ok();
    let verge_text = std::fs::read_to_string(&verge_yaml).ok();
    let profiles_text = std::fs::read_to_string(&profiles_yaml).ok();

    if clash_verge_yaml.is_file() {
        out.runtime_config_path = Some(clash_verge_yaml.clone());
    } else if config_yaml.is_file() {
        out.runtime_config_path = Some(config_yaml.clone());
    }

    // 1. 解析 mixed-port / external-controller / secret（secret 严禁外泄）
    let mut mixed_port: Option<u16> = None;
    let mut controller_raw: Option<String> = None;
    let mut secret: Option<String> = None;

    for text in [
        clash_verge_text.as_deref(),
        config_text.as_deref(),
        verge_text.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if mixed_port.is_none() {
            mixed_port = extract_top_level_scalar(text, "mixed-port")
                .or_else(|| extract_top_level_scalar(text, "verge_mixed_port"))
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|&p| p > 0);
        }
        if controller_raw.is_none() {
            controller_raw = extract_top_level_scalar(text, "external-controller");
        }
        if secret.is_none() {
            secret = extract_top_level_scalar(text, "secret");
        }
    }

    out.detection.mixed_port = mixed_port;
    out.detection.controller_url = controller_raw.as_deref().and_then(normalize_controller_url);
    out.controller_secret = secret;

    // 2. 解析 profiles.yaml：找到当前激活订阅、对应 Merge 文件与 Script 文件
    let mut active_profile_file: Option<PathBuf> = None;
    let mut active_merge_path: Option<PathBuf> = None;
    let mut active_script_path: Option<PathBuf> = None;

    if let Some(ref ptext) = profiles_text {
        let current_uid = extract_top_level_scalar(ptext, "current");
        let items = extract_yaml_sequence_maps(ptext, "items");
        let by_uid: HashMap<String, &BTreeMap<String, String>> = items
            .iter()
            .filter_map(|m| m.get("uid").map(|u| (u.clone(), m)))
            .collect();

        if let Some(ref cuid) = current_uid {
            if let Some(active) = by_uid.get(cuid) {
                out.detection.active_profile_name = active.get("name").cloned();
                if let Some(file) = active.get("file").filter(|s| !is_yaml_null(s)) {
                    let candidate = profiles_dir.join(file);
                    if candidate.is_file() {
                        active_profile_file = Some(candidate);
                    }
                }
                if let Some(merge_uid) = active.get("option.merge").filter(|s| !is_yaml_null(s)) {
                    if let Some(merge_item) = by_uid.get(merge_uid) {
                        if let Some(mfile) = merge_item.get("file").filter(|s| !is_yaml_null(s)) {
                            active_merge_path = Some(profiles_dir.join(mfile));
                        }
                    } else {
                        active_merge_path = Some(profiles_dir.join(format!("{merge_uid}.yaml")));
                    }
                }
                if let Some(script_uid) = active.get("option.script").filter(|s| !is_yaml_null(s)) {
                    if let Some(script_item) = by_uid.get(script_uid) {
                        if let Some(sfile) = script_item.get("file").filter(|s| !is_yaml_null(s)) {
                            active_script_path = Some(profiles_dir.join(sfile));
                        }
                    } else {
                        active_script_path = Some(profiles_dir.join(format!("{script_uid}.js")));
                    }
                }
            }
        }
    }

    // 兜底全局 Merge.yaml / Script.js
    if active_merge_path.is_none() {
        let global_merge = profiles_dir.join("Merge.yaml");
        if global_merge.is_file() || profiles_dir.is_dir() {
            active_merge_path = Some(global_merge);
        }
    }
    if active_script_path.is_none() {
        let global_script = profiles_dir.join("Script.js");
        if global_script.is_file() || profiles_dir.is_dir() {
            active_script_path = Some(global_script);
        }
    }

    out.detection.active_profile_merge_path = active_merge_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    out.script_path = active_script_path;

    // 3. 解析现有 listeners（优先 clash-verge.yaml，再合入 active Merge.yaml 与 config.yaml）
    let mut listeners: Vec<ClashListenerInfo> = Vec::new();
    let mut seen_ports: HashSet<u16> = HashSet::new();
    let merge_text = active_merge_path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok());
    for text in [
        clash_verge_text.as_deref(),
        merge_text.as_deref(),
        config_text.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        for l in parse_listeners_from_yaml(text) {
            if seen_ports.insert(l.port) {
                listeners.push(l);
            }
        }
    }
    listeners.sort_by_key(|l| l.port);

    // 4. 解析 proxies（clash-verge.yaml + active profile 文件）
    let mut proxies: Vec<ClashProxyInfo> = Vec::new();
    let mut seen_proxies: HashSet<String> = HashSet::new();
    let active_profile_text = active_profile_file
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok());
    for text in [clash_verge_text.as_deref(), active_profile_text.as_deref()]
        .into_iter()
        .flatten()
    {
        for p in parse_proxies_from_yaml(text) {
            if seen_proxies.insert(p.name.clone()) {
                proxies.push(p);
            }
        }
    }

    // 5. 若 external-controller 存在，探测实时 Mihomo REST API 并合并延迟
    if let Some(ref ctrl) = out.detection.controller_url {
        let reachable = query_mihomo_live(
            ctrl,
            out.controller_secret.as_deref(),
            &mut out.detection.mixed_port,
            &mut proxies,
        )
        .await;
        out.detection.controller_reachable = reachable;
        if !reachable {
            out.detection.notes.push(
                "检测到 external-controller 配置，但当前无法连接（Clash Verge 可能未运行或未开启外部控制），已回退本地 YAML 解析。".into(),
            );
        }
    }

    // 把已存在的 listener 端口回标到对应 proxy 上
    let port_by_proxy: HashMap<&str, u16> = listeners
        .iter()
        .map(|l| (l.proxy.as_str(), l.port))
        .collect();
    for p in &mut proxies {
        if let Some(&port) = port_by_proxy.get(p.name.as_str()) {
            p.listener_port = Some(port);
        }
    }

    out.detection.existing_listeners = listeners;
    out.detection.proxies = proxies;
    out
}

/// 探测本机 Clash Verge / Clash Verge Rev 配置、活跃订阅、现有多端口监听器与节点清单。
pub async fn detect_clash_verge(custom_dir: Option<&str>) -> ClashVergeDetection {
    discover_internal(custom_dir).await.detection
}

// ---------------------------------------------------------------------------
// 一键导入多端口监听器到代理节点池
// ---------------------------------------------------------------------------

/// 将 Clash Verge 已有的多端口监听器批量导入 AetherHub 代理节点池（幂等去重，不产生重复节点）。
pub async fn import_clash_verge_nodes(
    db: &Db,
    options: ClashImportOptions,
) -> Result<ClashImportOutcome> {
    let detection = detect_clash_verge(options.custom_dir.as_deref()).await;
    if !detection.found {
        return Err(AppError::invalid(
            "未检测到 Clash Verge 配置目录，请先确认已安装 Clash Verge 或手动指定配置目录。",
        ));
    }

    let selected_set: Option<HashSet<String>> = options.selected_names.as_ref().map(|names| {
        names
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    });

    let mut warnings = Vec::new();
    let mut inputs = Vec::new();
    let mut skipped = 0usize;

    for listener in &detection.existing_listeners {
        if let Some(ref filter) = selected_set {
            if !filter.contains(&listener.proxy) && !filter.contains(&listener.name) {
                skipped += 1;
                continue;
            }
        }
        let region = listener
            .region
            .clone()
            .or_else(|| infer_region_from_name(&listener.proxy));
        let display_name = if listener.proxy.trim().is_empty() {
            listener.name.clone()
        } else {
            listener.proxy.clone()
        };
        inputs.push(ProxyNodeInput {
            id: None,
            name: display_name,
            url: listener.proxy_url.clone(),
            region,
            enabled: true,
            note: Some(format!(
                "Clash Verge · {} (:{} · {})",
                listener.name, listener.port, listener.listener_type
            )),
            source: Some(ProxyNodeSource::ClashVerge),
            clash_proxy_name: Some(listener.proxy.clone()),
            clash_listener_port: Some(listener.port),
            quality: None,
        });
    }

    if inputs.is_empty() {
        warnings.push(
            "当前 Clash Verge 尚未配置独立多端口 listeners，可先执行「一键生成多端口监听器」后再导入。".into(),
        );
        let nodes = aetherhub_store::proxy_nodes::list_nodes(db);
        return Ok(ClashImportOutcome {
            created: 0,
            updated: 0,
            skipped,
            total_imported: 0,
            nodes,
            warnings,
        });
    }

    let (created, updated, nodes) = upsert_nodes_batch(db, &inputs)?;
    Ok(ClashImportOutcome {
        created,
        updated,
        skipped,
        total_imported: created + updated,
        nodes,
        warnings,
    })
}

// ---------------------------------------------------------------------------
// 非破坏性多端口监听器配置生成、注入与回滚
// ---------------------------------------------------------------------------

fn yaml_quote_single(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn is_local_port_available(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

fn allocate_listeners_for_proxies(
    proxies: &[ClashProxyInfo],
    existing: &[ClashListenerInfo],
    base_port: u16,
    listener_type: &str,
    reserved_ports: &HashSet<u16>,
    check_os_bind: bool,
) -> Vec<ClashListenerInfo> {
    let mut used_ports: HashSet<u16> = reserved_ports.clone();
    let mut existing_by_proxy: HashMap<&str, &ClashListenerInfo> = HashMap::new();
    for l in existing {
        used_ports.insert(l.port);
        existing_by_proxy.insert(l.proxy.as_str(), l);
    }

    let mut next_port = base_port.max(1024);
    let mut allocated = Vec::new();
    let ltype = match listener_type.trim().to_ascii_lowercase().as_str() {
        "http" => "http",
        "mixed" => "mixed",
        _ => "socks",
    };

    for p in proxies {
        if existing_by_proxy.contains_key(p.name.as_str()) {
            continue;
        }
        while next_port < u16::MAX {
            if !used_ports.contains(&next_port)
                && (!check_os_bind || is_local_port_available(next_port))
            {
                break;
            }
            next_port = next_port.saturating_add(1);
        }
        if next_port == u16::MAX && used_ports.contains(&next_port) {
            break;
        }
        let port = next_port;
        used_ports.insert(port);
        next_port = next_port.saturating_add(1);
        let listen = "127.0.0.1".to_string();
        let proxy_url = build_listener_proxy_url(ltype, &listen, port);
        allocated.push(ClashListenerInfo {
            name: format!("ah-{port}"),
            listener_type: ltype.to_string(),
            listen,
            port,
            proxy: p.name.clone(),
            region: p.region.clone().or_else(|| infer_region_from_name(&p.name)),
            proxy_url,
        });
    }
    allocated
}

fn render_yaml_listener_items(listeners: &[ClashListenerInfo], indent: &str) -> String {
    let mut lines = Vec::new();
    for l in listeners {
        lines.push(format!("{indent}- name: {}", yaml_quote_single(&l.name)));
        lines.push(format!("{indent}  type: {}", l.listener_type));
        lines.push(format!("{indent}  listen: {}", l.listen));
        lines.push(format!("{indent}  port: {}", l.port));
        lines.push(format!("{indent}  proxy: {}", yaml_quote_single(&l.proxy)));
    }
    lines.join("\n")
}

/// 生成完整的 YAML 片段（供界面预览与手工复制）。
pub fn render_yaml_listeners_preview(listeners: &[ClashListenerInfo]) -> String {
    let mut out = String::new();
    out.push_str(YAML_FENCE_START);
    out.push('\n');
    out.push_str("listeners:\n");
    out.push_str(&render_yaml_listener_items(listeners, "  "));
    out.push('\n');
    out.push_str(YAML_FENCE_END);
    out.push('\n');
    out
}

/// 提取目标配置文件中原有 AetherHub 围栏内的监听器，供增量补齐时合并保留，避免二次写入丢失旧端口。
fn extract_fenced_listeners(existing: &str, strategy: &str) -> Vec<ClashListenerInfo> {
    let (start_marker, end_marker) = if strategy == "script" {
        (JS_FENCE_START, JS_FENCE_END)
    } else {
        (YAML_FENCE_START, YAML_FENCE_END)
    };
    let mut inside = false;
    let mut block_lines: Vec<&str> = Vec::new();
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed == start_marker {
            inside = true;
            continue;
        }
        if inside && trimmed == end_marker {
            break;
        }
        if inside {
            block_lines.push(line);
        }
    }
    if block_lines.is_empty() {
        return Vec::new();
    }
    let block = block_lines.join("\n");
    if strategy == "script" {
        // 解析 `const extra = [...];`
        let Some(eq_idx) = block.find("const extra =") else {
            return Vec::new();
        };
        let rest = &block[eq_idx + "const extra =".len()..];
        let Some(arr_start) = rest.find('[') else {
            return Vec::new();
        };
        let Some(semi) = rest[arr_start..].find("];") else {
            return Vec::new();
        };
        let json_slice = &rest[arr_start..=arr_start + semi];
        let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(json_slice) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in items {
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim();
            let listener_type = item
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("socks")
                .trim();
            let listen = item
                .get("listen")
                .and_then(|v| v.as_str())
                .unwrap_or("127.0.0.1")
                .trim();
            let port = item.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            let proxy = item
                .get("proxy")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .trim();
            if port == 0 || proxy.is_empty() {
                continue;
            }
            let scheme = if listener_type.eq_ignore_ascii_case("socks") {
                "socks5h"
            } else {
                "http"
            };
            out.push(ClashListenerInfo {
                name: if name.is_empty() {
                    format!("ah-{port}")
                } else {
                    name.to_string()
                },
                listener_type: listener_type.to_string(),
                listen: listen.to_string(),
                port,
                proxy: proxy.to_string(),
                region: infer_region_from_name(proxy),
                proxy_url: format!("{scheme}://{listen}:{port}"),
            });
        }
        return out;
    }

    // Merge YAML：围栏内可能是完整 `listeners:` 段，也可能是嵌套在用户 `listeners:` 下的裸列表项。
    let has_header = block
        .lines()
        .any(|l| l.trim() == "listeners:" || l.trim().starts_with("listeners:"));
    let normalized = if has_header {
        block
    } else {
        format!("listeners:\n{block}")
    };
    parse_listeners_from_yaml(&normalized)
}

/// 幂等写入或替换 Merge YAML 中的围栏监听器块，不破坏用户已有配置。
pub fn upsert_fenced_merge_yaml(existing: &str, listeners: &[ClashListenerInfo]) -> String {
    let cleaned = remove_fenced_block(existing, YAML_FENCE_START, YAML_FENCE_END);
    if listeners.is_empty() {
        return cleaned;
    }

    // 检查原文件是否已有顶层 `listeners:` 段（避免重复定义同一个 YAML 顶层键）
    let mut listeners_header_line: Option<usize> = None;
    let mut listeners_section_end: Option<usize> = None;
    let mut item_indent = "  ".to_string();
    let lines: Vec<&str> = cleaned.lines().collect();

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        let indent = leading_spaces(line);
        if listeners_header_line.is_none() {
            if indent == 0 && !trimmed.starts_with('#') && !trimmed.starts_with('-') {
                if let Some((k, v)) = split_yaml_kv(trimmed) {
                    if k == "listeners" && v.is_empty() {
                        listeners_header_line = Some(idx);
                        listeners_section_end = Some(idx + 1);
                    }
                }
            }
        } else {
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if indent == 0 && !trimmed.starts_with('-') && split_yaml_kv(trimmed).is_some() {
                break;
            }
            if trimmed.starts_with("- ") || trimmed == "-" {
                item_indent = " ".repeat(indent);
            }
            listeners_section_end = Some(idx + 1);
        }
    }

    if let Some(insert_at) = listeners_section_end {
        let mut block = Vec::new();
        block.push(format!("{item_indent}{YAML_FENCE_START}"));
        for l in render_yaml_listener_items(listeners, &item_indent).lines() {
            block.push(l.to_string());
        }
        block.push(format!("{item_indent}{YAML_FENCE_END}"));

        let mut merged: Vec<String> = lines[..insert_at]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        merged.extend(block);
        merged.extend(lines[insert_at..].iter().map(|s| (*s).to_string()));
        let mut res = merged.join("\n");
        if !res.ends_with('\n') {
            res.push('\n');
        }
        res
    } else {
        let mut res = cleaned.trim_end().to_string();
        if !res.is_empty() {
            res.push_str("\n\n");
        }
        res.push_str(&render_yaml_listeners_preview(listeners));
        res
    }
}

fn strip_fenced_script_js(text: &str) -> String {
    let stripped = remove_fenced_block(text, JS_FENCE_START, JS_FENCE_END);
    let trimmed = if text.trim_start().starts_with(JS_FENCE_START) {
        stripped.strip_prefix('\n').unwrap_or(&stripped)
    } else {
        &stripped
    };
    trimmed
        .replace(
            "return __aetherhubInjectListeners(config);",
            "return config;",
        )
        .replace("return __aetherhubInjectListeners(config)", "return config")
}

fn inject_call_into_main_js(code: &str) -> String {
    if code.contains("__aetherhubInjectListeners") {
        return code.to_string();
    }
    if code.contains("return config;") {
        return code.replacen(
            "return config;",
            "return __aetherhubInjectListeners(config);",
            1,
        );
    }
    let needle = "return config";
    let mut search_from = 0usize;
    while let Some(rel) = code[search_from..].find(needle) {
        let start = search_from + rel;
        let after = start + needle.len();
        let prev_ok = code[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'));
        let tail = &code[after..];
        let next_ok = tail
            .chars()
            .next()
            .is_none_or(|c| matches!(c, ';' | '\r' | '\n' | '}' | ' ' | '\t' | '/'));
        let rest_of_line = tail.lines().next().unwrap_or("").trim();
        let expr_ended = rest_of_line.is_empty()
            || rest_of_line.starts_with(';')
            || rest_of_line.starts_with('}')
            || rest_of_line.starts_with("//")
            || rest_of_line.starts_with("/*");
        if prev_ok && next_ok && expr_ended {
            let mut out = String::with_capacity(code.len() + 32);
            out.push_str(&code[..start]);
            out.push_str("return __aetherhubInjectListeners(config)");
            out.push_str(tail);
            return out;
        }
        search_from = after;
    }
    code.to_string()
}

/// 幂等写入或替换 `profiles/Script.js` 中的围栏监听器注入逻辑。
pub fn upsert_fenced_script_js(existing: &str, listeners: &[ClashListenerInfo]) -> String {
    let cleaned = strip_fenced_script_js(existing);
    if listeners.is_empty() {
        return cleaned;
    }
    let json_items: Vec<serde_json::Value> = listeners
        .iter()
        .map(|l| {
            serde_json::json!({
                "name": l.name,
                "type": l.listener_type,
                "listen": l.listen,
                "port": l.port,
                "proxy": l.proxy,
            })
        })
        .collect();
    let serialized = serde_json::to_string_pretty(&json_items).unwrap_or_else(|_| "[]".into());
    let helper = format!(
        "{JS_FENCE_START}\nfunction __aetherhubInjectListeners(config) {{\n  const extra = {serialized};\n  const cur = Array.isArray(config.listeners) ? config.listeners.slice() : [];\n  const usedPorts = new Set(cur.map((x) => Number(x && x.port)));\n  for (const item of extra) {{\n    if (!usedPorts.has(item.port)) {{\n      cur.push(item);\n      usedPorts.add(item.port);\n    }}\n  }}\n  config.listeners = cur;\n  return config;\n}}\n{JS_FENCE_END}\n"
    );

    if cleaned.trim().is_empty() {
        format!(
            "{helper}\nfunction main(config) {{\n  return __aetherhubInjectListeners(config);\n}}\n"
        )
    } else if cleaned.contains("function main(") {
        // 将注入助手前置，若 main 尚未调用则包裹 return config（兼容有无分号写法）
        let body = inject_call_into_main_js(&cleaned);
        format!("{helper}\n{body}")
    } else {
        format!(
            "{}\n\n{helper}\nfunction main(config) {{\n  return __aetherhubInjectListeners(config);\n}}\n",
            cleaned.trim_end()
        )
    }
}

/// 从文本中移除指定起止标记之间的围栏块（保持其余内容完整）。
pub fn remove_fenced_block(text: &str, start_marker: &str, end_marker: &str) -> String {
    let mut out = Vec::new();
    let mut skipping = false;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed == start_marker {
            skipping = true;
            continue;
        }
        if skipping {
            if trimmed == end_marker {
                skipping = false;
            }
            continue;
        }
        out.push(raw_line);
    }
    let mut res = out.join("\n");
    if !res.is_empty() && text.ends_with('\n') {
        res.push('\n');
    }
    res
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 为 Clash Verge 尚未分配独立端口的节点自动规划端口、创建带时间戳备份、写入幂等围栏配置并尝试重载 Mihomo。
pub async fn apply_clash_verge_listeners(
    db: &Db,
    options: ClashApplyListenersOptions,
) -> Result<ClashApplyListenersOutcome> {
    let discovered = discover_internal(options.custom_dir.as_deref()).await;
    let detection = &discovered.detection;
    if !detection.found {
        return Err(AppError::invalid(
            "未检测到 Clash Verge 配置目录，无法生成多端口监听器配置。",
        ));
    }

    let filter: Option<HashSet<String>> = options.proxy_names.as_ref().map(|v| {
        v.iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    });
    let target_proxies: Vec<ClashProxyInfo> = detection
        .proxies
        .iter()
        .filter(|p| filter.as_ref().is_none_or(|set| set.contains(&p.name)))
        .cloned()
        .collect();

    let mut reserved_ports = HashSet::new();
    if let Some(mp) = detection.mixed_port {
        reserved_ports.insert(mp);
    }
    if let Some(ref ctrl) = detection.controller_url {
        if let Some(port) = ctrl
            .rsplit(':')
            .next()
            .and_then(|p| p.trim_end_matches('/').parse::<u16>().ok())
        {
            reserved_ports.insert(port);
        }
    }

    let planned = allocate_listeners_for_proxies(
        &target_proxies,
        &detection.existing_listeners,
        options.base_port,
        &options.listener_type,
        &reserved_ports,
        !options.dry_run,
    );

    let strategy = if options.strategy.trim().eq_ignore_ascii_case("script") {
        "script".to_string()
    } else {
        "merge".to_string()
    };

    let target_path = if strategy == "script" {
        discovered.script_path.clone().or_else(|| {
            detection
                .config_dir
                .as_ref()
                .map(|d| PathBuf::from(d).join("profiles").join("Script.js"))
        })
    } else {
        detection
            .active_profile_merge_path
            .as_ref()
            .map(PathBuf::from)
            .or_else(|| {
                detection
                    .config_dir
                    .as_ref()
                    .map(|d| PathBuf::from(d).join("profiles").join("Merge.yaml"))
            })
    };

    let yaml_preview = if strategy == "script" {
        upsert_fenced_script_js("", &planned)
    } else {
        render_yaml_listeners_preview(&planned)
    };

    if planned.is_empty() {
        return Ok(ClashApplyListenersOutcome {
            applied: false,
            strategy,
            target_path: target_path.map(|p| p.to_string_lossy().into_owned()),
            backup_path: None,
            listeners_count: 0,
            listeners: Vec::new(),
            reloaded: false,
            yaml_preview,
            message: "所有目标节点均已有对应本地监听端口，无需新增监听器。".into(),
        });
    }

    if options.dry_run {
        return Ok(ClashApplyListenersOutcome {
            applied: false,
            strategy,
            target_path: target_path.map(|p| p.to_string_lossy().into_owned()),
            backup_path: None,
            listeners_count: planned.len(),
            listeners: planned,
            reloaded: false,
            yaml_preview,
            message: "已完成多端口监听器预演（dry_run），未修改磁盘配置。".into(),
        });
    }

    let target = target_path.ok_or_else(|| {
        AppError::invalid("未能定位 Clash Verge 的 Merge YAML 或 Script.js 目标路径。")
    })?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| AppError::internal(format!("创建 Clash profiles 目录失败：{e}")))?;
    }

    let existed = target.is_file();
    let existing_content = if existed {
        std::fs::read_to_string(&target)
            .map_err(|e| AppError::internal(format!("读取目标配置文件失败：{e}")))?
    } else {
        String::new()
    };

    // 增量合并：保留目标文件原围栏内已有的 AetherHub 监听器，避免二次补齐时覆盖清除旧端口！
    let previously_fenced = extract_fenced_listeners(&existing_content, &strategy);
    let mut merged_fenced = previously_fenced;
    for item in &planned {
        let already = merged_fenced
            .iter()
            .any(|old| old.port == item.port || old.proxy == item.proxy);
        if !already {
            merged_fenced.push(item.clone());
        }
    }

    let backup_path = if existed {
        let ts = unix_timestamp_secs();
        let bak = PathBuf::from(format!("{}.aetherhub.bak.{ts}", target.display()));
        std::fs::copy(&target, &bak)
            .map_err(|e| AppError::internal(format!("写入 Clash 配置备份失败：{e}")))?;
        Some(bak)
    } else {
        None
    };

    let next_content = if strategy == "script" {
        upsert_fenced_script_js(&existing_content, &merged_fenced)
    } else {
        upsert_fenced_merge_yaml(&existing_content, &merged_fenced)
    };

    std::fs::write(&target, &next_content)
        .map_err(|e| AppError::internal(format!("写入 Clash 多端口监听器配置失败：{e}")))?;

    let backup_record = LastBackupRecord {
        target_path: target.to_string_lossy().into_owned(),
        backup_path: backup_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        existed,
        created_at: now_iso(),
    };
    settings::set(db, SETTING_CLASH_LAST_BACKUP, &backup_record)?;

    let reloaded = if detection.controller_reachable {
        reload_mihomo_config(
            detection.controller_url.as_deref(),
            discovered.controller_secret.as_deref(),
            discovered.runtime_config_path.as_deref(),
        )
        .await
    } else {
        false
    };

    let message = if reloaded {
        format!(
            "已写入 {} 个多端口监听器并触发 Mihomo 重载。",
            planned.len()
        )
    } else {
        format!(
            "已写入 {} 个多端口监听器至 {}（已自动备份原文件）。请在 Clash Verge 中点击「重载配置」使新端口生效。",
            planned.len(),
            target.display()
        )
    };

    Ok(ClashApplyListenersOutcome {
        applied: true,
        strategy,
        target_path: Some(target.to_string_lossy().into_owned()),
        backup_path: backup_path.map(|p| p.to_string_lossy().into_owned()),
        listeners_count: planned.len(),
        listeners: planned,
        reloaded,
        yaml_preview,
        message,
    })
}

/// 回滚最近一次 AetherHub 对 Clash Verge 多端口监听器配置的修改。
pub async fn rollback_clash_verge_listeners(
    db: &Db,
    custom_dir: Option<&str>,
) -> Result<ClashRollbackOutcome> {
    let discovered = discover_internal(custom_dir).await;
    let last_backup: Option<LastBackupRecord> =
        settings::get_or(db, SETTING_CLASH_LAST_BACKUP, None);

    let (target_path, backup_path, restored_msg) = if let Some(rec) = last_backup {
        let target = PathBuf::from(&rec.target_path);
        if rec.existed {
            if let Some(ref bak_str) = rec.backup_path {
                let bak = PathBuf::from(bak_str);
                if bak.is_file() {
                    std::fs::copy(&bak, &target).map_err(|e| {
                        AppError::internal(format!("从备份还原 Clash 配置失败：{e}"))
                    })?;
                    (
                        Some(rec.target_path.clone()),
                        Some(bak_str.clone()),
                        format!("已从备份 {} 还原 {}", bak.display(), target.display()),
                    )
                } else if target.is_file() {
                    let cur = std::fs::read_to_string(&target).unwrap_or_default();
                    let stripped = if target.extension().and_then(|s| s.to_str()) == Some("js") {
                        strip_fenced_script_js(&cur)
                    } else {
                        remove_fenced_block(&cur, YAML_FENCE_START, YAML_FENCE_END)
                    };
                    std::fs::write(&target, stripped)
                        .map_err(|e| AppError::internal(format!("清理围栏块失败：{e}")))?;
                    (
                        Some(rec.target_path.clone()),
                        None,
                        format!(
                            "备份文件不存在，已安全剥离 {} 中的 AetherHub 围栏块",
                            target.display()
                        ),
                    )
                } else {
                    return Ok(ClashRollbackOutcome {
                        restored: false,
                        target_path: Some(rec.target_path),
                        backup_path: rec.backup_path,
                        reloaded: false,
                        message: "目标文件与备份文件均不存在，无需回滚。".into(),
                    });
                }
            } else {
                return Ok(ClashRollbackOutcome {
                    restored: false,
                    target_path: Some(rec.target_path),
                    backup_path: None,
                    reloaded: false,
                    message: "未记录备份文件路径。".into(),
                });
            }
        } else {
            // 原先文件不存在，直接移除新建文件
            if target.is_file() {
                std::fs::remove_file(&target)
                    .map_err(|e| AppError::internal(format!("移除新建的 Merge 文件失败：{e}")))?;
            }
            (
                Some(rec.target_path.clone()),
                None,
                format!("已删除 AetherHub 新建的 {}", target.display()),
            )
        }
    } else {
        let mut fallback: Option<(Option<String>, Option<String>, String)> = None;
        if let Some(ref merge_path) = discovered.detection.active_profile_merge_path {
            let target = PathBuf::from(merge_path);
            if target.is_file() {
                let cur = std::fs::read_to_string(&target).unwrap_or_default();
                if cur.contains(YAML_FENCE_START) {
                    let stripped = remove_fenced_block(&cur, YAML_FENCE_START, YAML_FENCE_END);
                    std::fs::write(&target, stripped)
                        .map_err(|e| AppError::internal(format!("剥离围栏块失败：{e}")))?;
                    fallback = Some((
                        Some(merge_path.clone()),
                        None,
                        format!(
                            "已剥离 {} 中的 AetherHub 多端口监听器围栏块",
                            target.display()
                        ),
                    ));
                }
            }
        }
        if fallback.is_none() {
            if let Some(ref target) = discovered.script_path {
                if target.is_file() {
                    let cur = std::fs::read_to_string(target).unwrap_or_default();
                    if cur.contains(JS_FENCE_START) || cur.contains("__aetherhubInjectListeners") {
                        let stripped = strip_fenced_script_js(&cur);
                        std::fs::write(target, stripped)
                            .map_err(|e| AppError::internal(format!("剥离脚本围栏块失败：{e}")))?;
                        fallback = Some((
                            Some(target.display().to_string()),
                            None,
                            format!(
                                "已剥离 {} 中的 AetherHub 多端口监听器脚本注入",
                                target.display()
                            ),
                        ));
                    }
                }
            }
        }
        if let Some(done) = fallback {
            done
        } else {
            return Ok(ClashRollbackOutcome {
                restored: false,
                target_path: discovered
                    .detection
                    .active_profile_merge_path
                    .clone()
                    .or_else(|| {
                        discovered
                            .script_path
                            .as_ref()
                            .map(|p| p.display().to_string())
                    }),
                backup_path: None,
                reloaded: false,
                message: "未找到可回滚的备份记录或围栏配置。".into(),
            });
        }
    };

    let reloaded = if discovered.detection.controller_reachable {
        reload_mihomo_config(
            discovered.detection.controller_url.as_deref(),
            discovered.controller_secret.as_deref(),
            discovered.runtime_config_path.as_deref(),
        )
        .await
    } else {
        false
    };

    Ok(ClashRollbackOutcome {
        restored: true,
        target_path,
        backup_path,
        reloaded,
        message: restored_msg,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_column_zero_and_indented_and_flow_listeners() {
        let serde_yaml_style = r#"
mixed-port: 7897
external-controller: 127.0.0.1:9097
secret: super-secret-do-not-leak
listeners:
- name: ag-18101
  type: socks
  listen: 127.0.0.1
  port: 18101
  proxy: 🇯🇵 日本 01
- name: ag-18102
  type: mixed
  listen: 0.0.0.0
  port: 18102
  proxy: '🇺🇸 美国 洛杉矶 02'
proxies:
- name: 🇯🇵 日本 01
  type: vless
  alpn:
  - h2
  - http/1.1
  server: jp.example.com
"#;
        let listeners = parse_listeners_from_yaml(serde_yaml_style);
        assert_eq!(listeners.len(), 2);
        assert_eq!(listeners[0].name, "ag-18101");
        assert_eq!(listeners[0].port, 18101);
        assert_eq!(listeners[0].proxy, "🇯🇵 日本 01");
        assert_eq!(listeners[0].region.as_deref(), Some("JP"));
        assert_eq!(listeners[0].proxy_url, "socks5h://127.0.0.1:18101");

        assert_eq!(listeners[1].name, "ag-18102");
        assert_eq!(listeners[1].port, 18102);
        assert_eq!(listeners[1].proxy, "🇺🇸 美国 洛杉矶 02");
        assert_eq!(listeners[1].region.as_deref(), Some("US"));
        assert_eq!(listeners[1].proxy_url, "http://127.0.0.1:18102");

        let indented_and_flow = r#"
listeners:
  - name: l1
    type: http
    listen: 127.0.0.1
    port: 18201
    proxy: "🇸🇬 新加坡 01"
  - { name: l2, type: socks, listen: 127.0.0.1, port: 18202, proxy: '🇹🇼 台湾 01' }
"#;
        let listeners2 = parse_listeners_from_yaml(indented_and_flow);
        assert_eq!(listeners2.len(), 2);
        assert_eq!(listeners2[0].proxy_url, "http://127.0.0.1:18201");
        assert_eq!(listeners2[0].region.as_deref(), Some("SG"));
        assert_eq!(listeners2[1].proxy_url, "socks5h://127.0.0.1:18202");
        assert_eq!(listeners2[1].region.as_deref(), Some("TW"));
    }

    #[test]
    fn parses_proxies_and_filters_meta_groups_and_info_banners() {
        let yaml = r#"
proxies:
- name: 剩余流量：99.5 GB
  type: ss
  server: 1.1.1.1
- name: 套餐到期：2027-01-01
  type: ss
  server: 1.1.1.1
- name: Expire 2027-01-01
  type: vmess
- name: ProxySelector
  type: Selector
- name: AutoBest
  type: URLTest
- name: 🇯🇵 Tokyo IEPL 01
  type: trojan
  server: jp.example.com
- { name: "🇭🇰 香港 BGP 02", type: hysteria2, server: hk.example.com }
- name: 🇬🇧 London Residential
  type: vless
  alpn:
  - h2
  server: uk.example.com
"#;
        let proxies = parse_proxies_from_yaml(yaml);
        assert_eq!(proxies.len(), 3);
        assert_eq!(proxies[0].name, "🇯🇵 Tokyo IEPL 01");
        assert_eq!(proxies[0].region.as_deref(), Some("JP"));
        assert_eq!(proxies[1].name, "🇭🇰 香港 BGP 02");
        assert_eq!(proxies[1].region.as_deref(), Some("HK"));
        assert_eq!(proxies[2].name, "🇬🇧 London Residential");
        assert_eq!(proxies[2].region.as_deref(), Some("GB"));
    }

    #[test]
    fn infers_region_from_emoji_cn_and_iso_tokens() {
        assert_eq!(infer_region_from_name("🇯🇵 东京 01").as_deref(), Some("JP"));
        assert_eq!(
            infer_region_from_name("US-LAX-Residential").as_deref(),
            Some("US")
        );
        assert_eq!(
            infer_region_from_name("新加坡狮城专线").as_deref(),
            Some("SG")
        );
        assert_eq!(
            infer_region_from_name("德国法兰克福").as_deref(),
            Some("DE")
        );
        assert_eq!(infer_region_from_name("韩国首尔 03").as_deref(), Some("KR"));
        assert_eq!(infer_region_from_name("香港 HKG 01").as_deref(), Some("HK"));
        assert_eq!(infer_region_from_name("Mystery Node 99"), None);
    }

    #[test]
    fn fenced_merge_yaml_is_idempotent_and_preserves_existing_listeners() {
        let original = "mixed-port: 7897\nlisteners:\n  - name: user-custom\n    type: socks\n    listen: 127.0.0.1\n    port: 18000\n    proxy: Custom\nrules:\n  - MATCH,DIRECT\n";
        let added = vec![ClashListenerInfo {
            name: "ah-18200".into(),
            listener_type: "socks".into(),
            listen: "127.0.0.1".into(),
            port: 18200,
            proxy: "🇯🇵 日本 01".into(),
            region: Some("JP".into()),
            proxy_url: "socks5h://127.0.0.1:18200".into(),
        }];

        let once = upsert_fenced_merge_yaml(original, &added);
        let twice = upsert_fenced_merge_yaml(&once, &added);
        assert_eq!(once, twice, "repeated apply must be strictly idempotent");
        assert_eq!(once.matches("listeners:").count(), 1);
        let parsed = parse_listeners_from_yaml(&once);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].port, 18000);
        assert_eq!(parsed[1].port, 18200);

        let rolled_back = remove_fenced_block(&once, YAML_FENCE_START, YAML_FENCE_END);
        let parsed_after = parse_listeners_from_yaml(&rolled_back);
        assert_eq!(parsed_after.len(), 1);
        assert_eq!(parsed_after[0].port, 18000);
        assert!(rolled_back.contains("MATCH,DIRECT"));
    }

    #[tokio::test]
    async fn detect_import_apply_and_rollback_round_trip_in_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let profiles_dir = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles_dir).unwrap();

        std::fs::write(
            dir.path().join("profiles.yaml"),
            "current: sub1\nitems:\n- uid: sub1\n  type: remote\n  name: DemoSub\n  url: https://secret-sub.example/token=abc\n  file: sub1.yaml\n  option:\n    merge: m1\n- uid: m1\n  type: merge\n  file: m1.yaml\n",
        )
        .unwrap();
        std::fs::write(
            profiles_dir.join("sub1.yaml"),
            "proxies:\n- name: 🇯🇵 日本 01\n  type: vless\n- name: 🇺🇸 美国 02\n  type: trojan\n- name: 剩余流量 100GB\n  type: ss\n",
        )
        .unwrap();
        std::fs::write(profiles_dir.join("m1.yaml"), "dns:\n  enable: true\n").unwrap();
        std::fs::write(
            dir.path().join("clash-verge.yaml"),
            "mixed-port: 7897\nsecret: top-secret-xyz\nlisteners:\n- name: ag-18101\n  type: socks\n  listen: 127.0.0.1\n  port: 18101\n  proxy: 🇯🇵 日本 01\n",
        )
        .unwrap();

        let custom = dir.path().to_string_lossy().into_owned();
        let detected = detect_clash_verge(Some(&custom)).await;
        assert!(detected.found);
        assert_eq!(detected.active_profile_name.as_deref(), Some("DemoSub"));
        assert_eq!(detected.mixed_port, Some(7897));
        assert_eq!(detected.existing_listeners.len(), 1);
        assert_eq!(detected.proxies.len(), 2);
        // 严禁泄漏 secret 或订阅 URL
        let json = serde_json::to_string(&detected).unwrap();
        assert!(!json.contains("top-secret-xyz"));
        assert!(!json.contains("secret-sub.example"));

        let db = Db::open_in_memory().unwrap();
        let imported = import_clash_verge_nodes(
            &db,
            ClashImportOptions {
                custom_dir: Some(custom.clone()),
                selected_names: None,
                only_with_listeners: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(imported.created, 1);
        assert_eq!(imported.updated, 0);

        // 为未分配端口的 🇺🇸 美国 02 写入 Merge YAML 并验证回滚
        let applied = apply_clash_verge_listeners(
            &db,
            ClashApplyListenersOptions {
                custom_dir: Some(custom.clone()),
                base_port: 19300,
                strategy: "merge".into(),
                listener_type: "socks".into(),
                proxy_names: None,
                dry_run: false,
            },
        )
        .await
        .unwrap();
        assert!(applied.applied);
        assert_eq!(applied.listeners_count, 1);
        assert_eq!(applied.listeners[0].proxy, "🇺🇸 美国 02");
        assert!(applied.backup_path.is_some());

        let m1_after = std::fs::read_to_string(profiles_dir.join("m1.yaml")).unwrap();
        assert!(m1_after.contains(YAML_FENCE_START));
        assert!(m1_after.contains("🇺🇸 美国 02"));

        let rolled = rollback_clash_verge_listeners(&db, Some(&custom))
            .await
            .unwrap();
        assert!(rolled.restored);
        let m1_restored = std::fs::read_to_string(profiles_dir.join("m1.yaml")).unwrap();
        assert_eq!(m1_restored, "dns:\n  enable: true\n");
    }

    #[test]
    fn yaml_null_and_tilde_are_ignored_in_sequence_maps() {
        let yaml = "items:\n- uid: s1\n  name: Demo\n  file: s1.yaml\n  option:\n    merge: null\n    script: ~\n    extra: Null\n";
        let items = extract_yaml_sequence_maps(yaml, "items");
        assert_eq!(items.len(), 1);
        assert!(!items[0].contains_key("option.merge"));
        assert!(!items[0].contains_key("option.script"));
        assert!(!items[0].contains_key("option.extra"));
    }

    #[tokio::test]
    async fn script_js_supports_no_semicolon_and_reverts_on_strip_and_rollback() {
        let listeners = vec![ClashListenerInfo {
            name: "ah-19300".into(),
            listener_type: "socks".into(),
            listen: "127.0.0.1".into(),
            port: 19300,
            proxy: "US 01".into(),
            region: Some("US".into()),
            proxy_url: "socks5h://127.0.0.1:19300".into(),
        }];
        let orig = "function main(config) {\n  return config\n}\n";
        let injected = upsert_fenced_script_js(orig, &listeners);
        assert!(injected.contains(JS_FENCE_START));
        assert!(injected.contains("return __aetherhubInjectListeners(config)"));
        // 再次写入保持幂等
        assert_eq!(upsert_fenced_script_js(&injected, &listeners), injected);
        // 清空监听器或剥离时必须把 return __aetherhubInjectListeners(config) 还原为 return config
        let stripped = upsert_fenced_script_js(&injected, &[]);
        assert!(!stripped.contains("__aetherhubInjectListeners"));
        assert!(stripped.contains("return config"));

        // 无备份记录时 rollback_clash_verge_listeners 也应能剥离 Script.js 围栏
        let dir = tempfile::tempdir().unwrap();
        let profiles_dir = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles_dir).unwrap();
        std::fs::write(
            dir.path().join("profiles.yaml"),
            "current: sub1\nitems:\n- uid: sub1\n  file: sub1.yaml\n  option:\n    merge: null\n    script: sc1\n- uid: sc1\n  file: sc1.js\n",
        )
        .unwrap();
        std::fs::write(profiles_dir.join("sub1.yaml"), "proxies: []\n").unwrap();
        std::fs::write(profiles_dir.join("sc1.js"), &injected).unwrap();

        let db = Db::open_in_memory().unwrap();
        let custom = dir.path().to_string_lossy().into_owned();
        let rolled = rollback_clash_verge_listeners(&db, Some(&custom))
            .await
            .unwrap();
        assert!(rolled.restored);
        let after = std::fs::read_to_string(profiles_dir.join("sc1.js")).unwrap();
        assert!(!after.contains(JS_FENCE_START));
        assert!(!after.contains("__aetherhubInjectListeners"));
        assert!(after.contains("return config"));
    }
}
