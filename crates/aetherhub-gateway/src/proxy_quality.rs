//! 代理节点并发综合体检与质量评级（S / A / B / C / F）。
//!
//! 评估流程（四步）：
//! 1. **Cloudflare Trace**：经目标代理访问 `https://www.cloudflare.com/cdn-cgi/trace`（6s 连接 / 8s 总超时），
//!    提取真实 `exit_ip`、`country`、`colo` 与 RTT `latency_ms`；不可达直接判 `F`（0 分）。
//! 2. **IP 纯净度查询**：直连（`.no_proxy()`，5s 超时，30 分钟进程内 IP 缓存）查询 `ipwho.is`（主）
//!    与 `ip-api.com`（备），分类为 `Residential` / `Isp` / `Datacenter` / `RiskFlagged` / `Unknown`。
//! 3. **目标 AI 服务并行轻量探活**：经节点并行（5s 超时）探测 OpenAI / Claude / Google / Cursor / CN，
//!    精准区分正常 API 可达（`200/204/400/401/404/405` 或合法 API Key 报错）与 WAF/地区封锁（CF 质询 / `unsupported_country` / 超时）。
//! 4. **确定性 0–100 综合打分与分级**：受限地区（`CN/HK/MO/RU/BY/IR/KP`）硬上限 `C` 级，但保留 `services.cn`
//!    供国内号池智能优先选用。

use aetherhub_core::{now_iso, Result};
use aetherhub_store::proxy_nodes::{
    list_nodes, update_node_qualities, IpPurityClass, NodeQualityGrade, ProxyNode,
    ProxyNodeQuality, ServiceReachability,
};
use aetherhub_store::Db;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const DEFAULT_CONCURRENCY: usize = 8;
const MAX_CONCURRENCY: usize = 8;
const IP_CACHE_TTL: Duration = Duration::from_secs(30 * 60);

/// 单个节点的体检结果条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeEvaluationResult {
    pub node_id: String,
    pub node_name: String,
    pub quality: ProxyNodeQuality,
}

#[derive(Debug, Clone)]
struct IpLookupInfo {
    country: Option<String>,
    asn: Option<String>,
    org: Option<String>,
    purity: IpPurityClass,
}

#[derive(Debug, Clone)]
struct CachedIpLookup {
    info: IpLookupInfo,
    fetched_at: Instant,
}

static IP_PURITY_CACHE: OnceLock<Mutex<HashMap<String, CachedIpLookup>>> = OnceLock::new();

pub const RESTRICTED_GEO_COUNTRIES: &[&str] = &["CN", "HK", "MO", "RU", "BY", "IR", "KP"];
pub const TIER1_CLEAN_COUNTRIES: &[&str] = &[
    "US", "JP", "SG", "TW", "KR", "GB", "UK", "DE", "NL", "CA", "AU", "FR", "CH", "SE", "IE",
];

/// 判断国家代码是否属于海外 AI 服务受限地区。
pub fn is_restricted_geo_country(country: Option<&str>) -> bool {
    let Some(code) = country.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let upper = code.to_ascii_uppercase();
    RESTRICTED_GEO_COUNTRIES.contains(&upper.as_str())
}

fn is_tier1_clean_country(country: Option<&str>) -> bool {
    let Some(code) = country.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let upper = code.to_ascii_uppercase();
    TIER1_CLEAN_COUNTRIES.contains(&upper.as_str())
}

const DATACENTER_KEYWORDS: &[&str] = &[
    "amazon",
    "aws",
    "google cloud",
    "google llc",
    "microsoft",
    "azure",
    "digitalocean",
    "linode",
    "akamai",
    "vultr",
    "choopa",
    "hetzner",
    "ovh",
    "oracle",
    "alibaba",
    "aliyun",
    "tencent",
    "huawei",
    "cloudflare",
    "zenlayer",
    "contabo",
    "racknerd",
    "buyvm",
    "bandwagon",
    "it7",
    "hostinger",
    "datacamp",
    "m247",
    "leaseweb",
    "scaleway",
    "upcloud",
    "kamatera",
    "colocrossing",
    "psychz",
    "multacom",
    "sharktech",
    "hostwinds",
    "softlayer",
    "ibm cloud",
    "dmit",
    "misaka",
    "xtom",
    "cogent",
    "quadranet",
    "hosting",
    "datacenter",
    "data center",
    "vps",
    "cloud",
    "server",
];

const RESIDENTIAL_ISP_KEYWORDS: &[&str] = &[
    "comcast",
    "xfinity",
    "verizon",
    "at&t",
    "charter",
    "spectrum",
    "t-mobile",
    "cox communications",
    "frontier",
    "centurylink",
    "ntt",
    "kddi",
    "softbank",
    "docomo",
    "sonet",
    "ocn",
    "biglobe",
    "singtel",
    "starhub",
    "m1 limited",
    "chunghwa",
    "hinet",
    "kbro",
    "sk broadband",
    "kt corp",
    "lg uplus",
    "british telecommunications",
    "virgin media",
    "sky uk",
    "deutsche telekom",
    "vodafone",
    "orange",
    "free sas",
    "rogers",
    "bell canada",
    "telus",
    "telstra",
    "optus",
    "china telecom",
    "china unicom",
    "china mobile",
    "hkbn",
    "pccw",
    "hkt",
    "broadband",
    "fiber",
    "cable",
    "telecom",
    "mobile",
    "residential",
];

/// 根据 ISP / ORG / ASN 与托管、代理、移动网络标记判定出口 IP 纯净度分类。
pub fn classify_ip_purity(
    isp: Option<&str>,
    org: Option<&str>,
    asn: Option<&str>,
    hosting: Option<bool>,
    proxy: Option<bool>,
    mobile: Option<bool>,
) -> IpPurityClass {
    if proxy == Some(true) {
        return IpPurityClass::RiskFlagged;
    }

    let combined = format!(
        "{} {} {}",
        isp.unwrap_or_default(),
        org.unwrap_or_default(),
        asn.unwrap_or_default()
    )
    .to_ascii_lowercase();

    if DATACENTER_KEYWORDS.iter().any(|kw| combined.contains(kw)) {
        return IpPurityClass::Datacenter;
    }

    if hosting == Some(true) {
        return IpPurityClass::Datacenter;
    }

    if mobile == Some(true) {
        return IpPurityClass::Residential;
    }

    if RESIDENTIAL_ISP_KEYWORDS
        .iter()
        .any(|kw| combined.contains(kw))
    {
        return if hosting == Some(false) {
            IpPurityClass::Residential
        } else {
            IpPurityClass::Isp
        };
    }

    if hosting == Some(false) && proxy == Some(false) && !combined.trim().is_empty() {
        return IpPurityClass::Residential;
    }

    if !combined.trim().is_empty() {
        return IpPurityClass::Isp;
    }

    IpPurityClass::Unknown
}

/// 判定单个目标 AI/国内服务探针响应是否属于真实 API 可达（而非 WAF 质询或地区封锁）。
pub fn classify_service_probe(status: u16, body_snippet: &str, cf_mitigated: bool) -> bool {
    if cf_mitigated {
        return false;
    }
    let lower = body_snippet.to_ascii_lowercase();
    let blocked_markers = [
        "unsupported_country",
        "country_not_supported",
        "region is not supported",
        "user location is not supported",
        "not available in your country",
        "just a moment",
        "cf-browser-verification",
        "challenge-platform",
        "attention required! | cloudflare",
        "enable javascript and cookies to continue",
    ];
    if blocked_markers.iter().any(|m| lower.contains(m)) {
        return false;
    }

    match status {
        200 | 204 | 301 | 302 | 307 | 308 | 400 | 401 | 404 | 405 | 422 => true,
        403 => {
            // 某些 API（如 Google Generative Language）无 Key 时回 403 + API_KEY_INVALID / unregistered callers
            let api_auth_markers = [
                "api_key",
                "api key",
                "unregistered callers",
                "authentication_error",
                "invalid_api_key",
                "missing_api_key",
                "permission_denied",
            ];
            api_auth_markers.iter().any(|m| lower.contains(m))
        }
        _ => false,
    }
}

/// 确定性 0–100 综合评分与 S/A/B/C/F 分级计算（纯函数，便于单测）。
pub fn compute_quality_score_and_grade(
    exit_ip: Option<&str>,
    country: Option<&str>,
    latency_ms: Option<u64>,
    purity: IpPurityClass,
    services: &ServiceReachability,
) -> (NodeQualityGrade, u8, String, String) {
    let reachable = exit_ip.is_some() && latency_ms.is_some();
    if !reachable {
        return (
            NodeQualityGrade::F,
            0,
            "unreachable".to_string(),
            "F 级 · 节点不可达或代理握手超时".to_string(),
        );
    }

    let lat = latency_ms.unwrap_or(9999);
    let restricted = is_restricted_geo_country(country);
    let clean_tier1 = is_tier1_clean_country(country);

    let purity_pts: u8 = match purity {
        IpPurityClass::Residential => 30,
        IpPurityClass::Isp => 24,
        IpPurityClass::Datacenter => 14,
        IpPurityClass::Unknown => 12,
        IpPurityClass::RiskFlagged => 0,
    };

    let mut svc_pts: u8 = 0;
    if services.claude == Some(true) {
        svc_pts += 13;
    }
    if services.openai == Some(true) {
        svc_pts += 12;
    }
    if services.google == Some(true) {
        svc_pts += 8;
    }
    if services.cursor == Some(true) {
        svc_pts += 7;
    }

    let latency_pts: u8 = if lat <= 150 {
        20
    } else if lat <= 300 {
        16
    } else if lat <= 500 {
        12
    } else if lat <= 800 {
        8
    } else if lat <= 1500 {
        4
    } else {
        1
    };

    let geo_pts: u8 = if restricted {
        0
    } else if clean_tier1 {
        10
    } else {
        6
    };

    let mut score = purity_pts
        .saturating_add(svc_pts)
        .saturating_add(latency_pts)
        .saturating_add(geo_pts)
        .min(100);

    let geo_risk = if restricted {
        "high".to_string()
    } else if clean_tier1 {
        "low".to_string()
    } else if country.is_some() {
        "medium".to_string()
    } else {
        "unknown".to_string()
    };

    let grade = if restricted {
        score = score.min(59);
        if score >= 20 || services.cn == Some(true) {
            NodeQualityGrade::C
        } else {
            NodeQualityGrade::F
        }
    } else if purity == IpPurityClass::RiskFlagged {
        score = score.min(55);
        if score >= 25 {
            NodeQualityGrade::C
        } else {
            NodeQualityGrade::F
        }
    } else if score >= 85
        && matches!(purity, IpPurityClass::Residential | IpPurityClass::Isp)
        && services.claude == Some(true)
        && services.openai == Some(true)
    {
        NodeQualityGrade::S
    } else if score >= 70 && (services.openai == Some(true) || services.claude == Some(true)) {
        NodeQualityGrade::A
    } else if score >= 50 {
        NodeQualityGrade::B
    } else if score >= 25 {
        NodeQualityGrade::C
    } else {
        NodeQualityGrade::F
    };

    let loc_label = country.unwrap_or("未知地区");
    let purity_label = match purity {
        IpPurityClass::Residential => "住宅 IP",
        IpPurityClass::Isp => "ISP 家宽",
        IpPurityClass::Datacenter => "机房 IP",
        IpPurityClass::RiskFlagged => "高风险代理",
        IpPurityClass::Unknown => "未知类型",
    };

    let mut ok_services = Vec::new();
    if services.claude == Some(true) {
        ok_services.push("Claude");
    }
    if services.openai == Some(true) {
        ok_services.push("OpenAI");
    }
    if services.google == Some(true) {
        ok_services.push("Google");
    }
    if services.cursor == Some(true) {
        ok_services.push("Cursor");
    }
    if services.cn == Some(true) && restricted {
        ok_services.push("CN");
    }

    let svc_desc = if restricted {
        if services.cn == Some(true) {
            "受限地区（仅建议国内号池）".to_string()
        } else {
            "受限地区（海外 AI 易拦截）".to_string()
        }
    } else if ok_services.is_empty() {
        "海外 AI 探活未通过".to_string()
    } else {
        format!("{} 可达", ok_services.join("/"))
    };

    let summary = format!(
        "{} 级（{}分）· {} {} · {}ms · {}",
        grade.as_str(),
        score,
        loc_label,
        purity_label,
        lat,
        svc_desc
    );

    (grade, score, geo_risk, summary)
}

fn build_proxied_client(
    proxy_url: &str,
    connect_timeout: Duration,
    total_timeout: Duration,
) -> std::result::Result<reqwest::Client, String> {
    let proxy = reqwest::Proxy::all(proxy_url).map_err(|e| format!("代理格式无效：{e}"))?;
    reqwest::Client::builder()
        .no_proxy()
        .proxy(proxy)
        .connect_timeout(connect_timeout)
        .timeout(total_timeout)
        .user_agent("Mozilla/5.0 (compatible; AetherHubProbe/1.0)")
        .build()
        .map_err(|e| format!("初始化探测客户端失败：{e}"))
}

fn build_direct_client() -> std::result::Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(5))
        .user_agent("Mozilla/5.0 (compatible; AetherHubProbe/1.0)")
        .build()
        .map_err(|e| format!("初始化直连查询客户端失败：{e}"))
}

async fn lookup_ip_purity(ip: &str) -> IpLookupInfo {
    let key = ip.trim().to_string();
    if let Some(cached) = IP_PURITY_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()
        .and_then(|map| {
            map.get(&key)
                .filter(|c| c.fetched_at.elapsed() < IP_CACHE_TTL)
                .map(|c| c.info.clone())
        })
    {
        return cached;
    }

    let info = fetch_ip_purity_uncached(&key).await;

    if let Ok(mut map) = IP_PURITY_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        if map.len() > 1024 {
            map.retain(|_, v| v.fetched_at.elapsed() < IP_CACHE_TTL);
        }
        map.insert(
            key,
            CachedIpLookup {
                info: info.clone(),
                fetched_at: Instant::now(),
            },
        );
    }
    info
}

async fn fetch_ip_purity_uncached(ip: &str) -> IpLookupInfo {
    let Ok(client) = build_direct_client() else {
        return IpLookupInfo {
            country: None,
            asn: None,
            org: None,
            purity: IpPurityClass::Unknown,
        };
    };

    // 主源：https://ipwho.is/{ip}
    if let Ok(resp) = client.get(format!("https://ipwho.is/{ip}")).send().await {
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<serde_json::Value>().await {
                if v.get("success").and_then(|b| b.as_bool()) == Some(true) {
                    let country = v
                        .get("country_code")
                        .and_then(|s| s.as_str())
                        .map(|s| s.trim().to_ascii_uppercase())
                        .filter(|s| !s.is_empty());
                    let conn = v.get("connection");
                    let asn = conn
                        .and_then(|c| c.get("asn"))
                        .and_then(|a| {
                            a.as_u64()
                                .map(|n| format!("AS{n}"))
                                .or_else(|| a.as_str().map(str::to_string))
                        })
                        .filter(|s| !s.trim().is_empty());
                    let org = conn
                        .and_then(|c| c.get("org"))
                        .and_then(|s| s.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let isp = conn
                        .and_then(|c| c.get("isp"))
                        .and_then(|s| s.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let sec = v.get("security");
                    let proxy = sec.and_then(|s| {
                        let flags = [
                            s.get("proxy").and_then(|b| b.as_bool()),
                            s.get("vpn").and_then(|b| b.as_bool()),
                            s.get("tor").and_then(|b| b.as_bool()),
                        ];
                        if flags.contains(&Some(true)) {
                            Some(true)
                        } else if flags.iter().any(|f| f.is_some()) {
                            Some(false)
                        } else {
                            None
                        }
                    });
                    let hosting = sec.and_then(|s| s.get("hosting").and_then(|b| b.as_bool()));
                    let purity = classify_ip_purity(
                        isp.as_deref(),
                        org.as_deref(),
                        asn.as_deref(),
                        hosting,
                        proxy,
                        None,
                    );
                    return IpLookupInfo {
                        country,
                        asn,
                        org: org.or(isp),
                        purity,
                    };
                }
            }
        }
    }

    // 备源：http://ip-api.com/json/{ip}?fields=status,countryCode,isp,org,as,hosting,proxy,mobile
    if let Ok(resp) = client
        .get(format!(
            "http://ip-api.com/json/{ip}?fields=status,countryCode,isp,org,as,hosting,proxy,mobile"
        ))
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<serde_json::Value>().await {
                if v.get("status").and_then(|s| s.as_str()) == Some("success") {
                    let country = v
                        .get("countryCode")
                        .and_then(|s| s.as_str())
                        .map(|s| s.trim().to_ascii_uppercase())
                        .filter(|s| !s.is_empty());
                    let isp = v
                        .get("isp")
                        .and_then(|s| s.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let org = v
                        .get("org")
                        .and_then(|s| s.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let as_str = v
                        .get("as")
                        .and_then(|s| s.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.split_whitespace().next().unwrap_or(s).to_string());
                    let hosting = v.get("hosting").and_then(|b| b.as_bool());
                    let proxy = v.get("proxy").and_then(|b| b.as_bool());
                    let mobile = v.get("mobile").and_then(|b| b.as_bool());
                    let purity = classify_ip_purity(
                        isp.as_deref(),
                        org.as_deref(),
                        as_str.as_deref(),
                        hosting,
                        proxy,
                        mobile,
                    );
                    return IpLookupInfo {
                        country,
                        asn: as_str,
                        org: org.or(isp),
                        purity,
                    };
                }
            }
        }
    }

    IpLookupInfo {
        country: None,
        asn: None,
        org: None,
        purity: IpPurityClass::Unknown,
    }
}

async fn probe_single_service(client: &reqwest::Client, url: &str) -> Option<bool> {
    let resp = match client.get(url).send().await {
        Ok(r) => r,
        Err(_) => return Some(false),
    };
    let status = resp.status().as_u16();
    let cf_mitigated = resp
        .headers()
        .get("cf-mitigated")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("challenge"));
    let body = resp.text().await.unwrap_or_default();
    let snippet: String = body.chars().take(1024).collect();
    Some(classify_service_probe(status, &snippet, cf_mitigated))
}

/// 对单个代理节点执行完整四步质量体检与评级。
pub async fn evaluate_proxy_node(node: &ProxyNode) -> ProxyNodeQuality {
    let checked_at = now_iso();
    let trace_client =
        match build_proxied_client(&node.url, Duration::from_secs(6), Duration::from_secs(8)) {
            Ok(c) => c,
            Err(msg) => {
                return ProxyNodeQuality {
                    grade: NodeQualityGrade::F,
                    score: 0,
                    latency_ms: None,
                    exit_ip: None,
                    country: node.region.clone(),
                    colo: None,
                    asn: None,
                    org: None,
                    purity: IpPurityClass::Unknown,
                    services: ServiceReachability::default(),
                    geo_risk: "unreachable".into(),
                    checked_at,
                    summary: format!("F 级 · {msg}"),
                };
            }
        };

    // Step 1: Cloudflare Trace
    let started = Instant::now();
    let trace_resp = trace_client
        .get("https://www.cloudflare.com/cdn-cgi/trace")
        .send()
        .await;
    let (exit_ip, mut country, colo, latency_ms) = match trace_resp {
        Ok(resp) if resp.status().is_success() => {
            let lat = started.elapsed().as_millis() as u64;
            let body = resp.text().await.unwrap_or_default();
            let mut ip = None;
            let mut loc = None;
            let mut c = None;
            for line in body.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    let v = v.trim();
                    if v.is_empty() {
                        continue;
                    }
                    match k.trim() {
                        "ip" => ip = Some(v.to_string()),
                        "loc" => loc = Some(v.to_ascii_uppercase()),
                        "colo" => c = Some(v.to_string()),
                        _ => {}
                    }
                }
            }
            (ip, loc, c, Some(lat))
        }
        Ok(resp) => {
            return ProxyNodeQuality {
                grade: NodeQualityGrade::F,
                score: 0,
                latency_ms: None,
                exit_ip: None,
                country: node.region.clone(),
                colo: None,
                asn: None,
                org: None,
                purity: IpPurityClass::Unknown,
                services: ServiceReachability::default(),
                geo_risk: "unreachable".into(),
                checked_at,
                summary: format!("F 级 · Trace 返回异常状态 HTTP {}", resp.status().as_u16()),
            };
        }
        Err(err) => {
            return ProxyNodeQuality {
                grade: NodeQualityGrade::F,
                score: 0,
                latency_ms: None,
                exit_ip: None,
                country: node.region.clone(),
                colo: None,
                asn: None,
                org: None,
                purity: IpPurityClass::Unknown,
                services: ServiceReachability::default(),
                geo_risk: "unreachable".into(),
                checked_at,
                summary: format!("F 级 · 出口不可达（{err}）"),
            };
        }
    };

    let Some(ref ip_str) = exit_ip else {
        return ProxyNodeQuality {
            grade: NodeQualityGrade::F,
            score: 0,
            latency_ms: None,
            exit_ip: None,
            country: country.or_else(|| node.region.clone()),
            colo,
            asn: None,
            org: None,
            purity: IpPurityClass::Unknown,
            services: ServiceReachability::default(),
            geo_risk: "unreachable".into(),
            checked_at,
            summary: "F 级 · Cloudflare Trace 未返回有效出口 IP".into(),
        };
    };

    // Step 2 + Step 3: IP 纯净度查询（直连）与 5 目标服务轻量探活（经代理）并行执行
    let svc_client =
        build_proxied_client(&node.url, Duration::from_secs(4), Duration::from_secs(5)).ok();

    let ip_fut = lookup_ip_purity(ip_str);
    let svc_fut = async {
        let Some(ref c) = svc_client else {
            return ServiceReachability::default();
        };
        let (openai, claude, google, cursor, cn) = tokio::join!(
            probe_single_service(c, "https://api.openai.com/v1/models"),
            probe_single_service(c, "https://api.anthropic.com/v1/messages"),
            probe_single_service(c, "https://generativelanguage.googleapis.com/v1beta/models"),
            probe_single_service(c, "https://api2.cursor.sh/"),
            probe_single_service(c, "https://connect.rom.miui.com/generate_204"),
        );
        ServiceReachability {
            openai,
            claude,
            google,
            cursor,
            cn,
        }
    };

    let (ip_info, services) = tokio::join!(ip_fut, svc_fut);
    if country.is_none() {
        country = ip_info.country.or_else(|| node.region.clone());
    }

    // Step 4: 确定性评分与分级
    let (grade, score, geo_risk, summary) = compute_quality_score_and_grade(
        exit_ip.as_deref(),
        country.as_deref(),
        latency_ms,
        ip_info.purity,
        &services,
    );

    ProxyNodeQuality {
        grade,
        score,
        latency_ms,
        exit_ip,
        country,
        colo,
        asn: ip_info.asn,
        org: ip_info.org,
        purity: ip_info.purity,
        services,
        geo_risk,
        checked_at,
        summary,
    }
}

/// 并发评估多个代理节点（使用 `Semaphore` 限制最大并发，默认 8）并将结果持久化写回 SQLite。
pub async fn evaluate_nodes_batch(
    db: &Db,
    node_ids: Option<&[String]>,
    concurrency: Option<usize>,
) -> Result<Vec<NodeEvaluationResult>> {
    let all_nodes = list_nodes(db);
    let targets: Vec<ProxyNode> = match node_ids {
        Some(ids) if !ids.is_empty() => {
            let set: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
            all_nodes
                .into_iter()
                .filter(|n| set.contains(n.id.as_str()))
                .collect()
        }
        _ => all_nodes.into_iter().filter(|n| n.enabled).collect(),
    };

    if targets.is_empty() {
        return Ok(Vec::new());
    }

    let limit = concurrency
        .unwrap_or(DEFAULT_CONCURRENCY)
        .clamp(1, MAX_CONCURRENCY);
    let sem = Arc::new(Semaphore::new(limit));
    let mut handles = Vec::with_capacity(targets.len());

    for (idx, node) in targets.into_iter().enumerate() {
        let sem_clone = sem.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem_clone
                .acquire_owned()
                .await
                .expect("semaphore not closed");
            let quality = evaluate_proxy_node(&node).await;
            (
                idx,
                NodeEvaluationResult {
                    node_id: node.id,
                    node_name: node.name,
                    quality,
                },
            )
        }));
    }

    let mut indexed = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(item) = h.await {
            indexed.push(item);
        }
    }
    indexed.sort_by_key(|(idx, _)| *idx);
    let results: Vec<NodeEvaluationResult> = indexed.into_iter().map(|(_, r)| r).collect();

    let updates: Vec<(String, ProxyNodeQuality)> = results
        .iter()
        .map(|r| (r.node_id.clone(), r.quality.clone()))
        .collect();
    let _ = update_node_qualities(db, &updates)?;

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_purity_classification_distinguishes_residential_dc_and_risk() {
        assert_eq!(
            classify_ip_purity(
                Some("Comcast Cable Communications"),
                Some("Comcast"),
                Some("AS7922"),
                Some(false),
                Some(false),
                Some(false),
            ),
            IpPurityClass::Residential
        );
        assert_eq!(
            classify_ip_purity(
                Some("Amazon.com, Inc."),
                Some("AWS EC2"),
                Some("AS16509"),
                Some(true),
                Some(false),
                Some(false),
            ),
            IpPurityClass::Datacenter
        );
        assert_eq!(
            classify_ip_purity(
                Some("NTT Communications"),
                Some("NTT"),
                Some("AS4713"),
                None,
                Some(false),
                None,
            ),
            IpPurityClass::Isp
        );
        assert_eq!(
            classify_ip_purity(
                Some("Any ISP"),
                None,
                None,
                Some(false),
                Some(true),
                Some(false),
            ),
            IpPurityClass::RiskFlagged
        );
    }

    #[test]
    fn service_probe_distinguishes_real_api_vs_cf_waf_and_geo_block() {
        assert!(classify_service_probe(
            401,
            r#"{"error":{"type":"authentication_error"}}"#,
            false
        ));
        assert!(classify_service_probe(204, "", false));
        assert!(classify_service_probe(
            403,
            r#"{"error":{"status":"PERMISSION_DENIED","message":"API_KEY_INVALID"}}"#,
            false
        ));
        assert!(!classify_service_probe(
            403,
            "<html>Just a moment...</html>",
            false
        ));
        assert!(!classify_service_probe(403, "ok", true));
        assert!(!classify_service_probe(
            403,
            r#"{"error":{"code":"unsupported_country_region_territory"}}"#,
            false
        ));
        assert!(!classify_service_probe(
            451,
            "unavailable for legal reasons",
            false
        ));
        assert!(!classify_service_probe(502, "bad gateway", false));
    }

    #[test]
    fn scoring_and_grading_enforces_s_tier_and_restricted_geo_cap() {
        let all_ok = ServiceReachability {
            openai: Some(true),
            claude: Some(true),
            google: Some(true),
            cursor: Some(true),
            cn: Some(true),
        };

        // 1) US 住宅低延迟全通 -> S 级
        let (grade_s, score_s, risk_s, _) = compute_quality_score_and_grade(
            Some("198.51.100.2"),
            Some("US"),
            Some(120),
            IpPurityClass::Residential,
            &all_ok,
        );
        assert_eq!(grade_s, NodeQualityGrade::S);
        assert!(score_s >= 90);
        assert_eq!(risk_s, "low");

        // 2) JP 机房低延迟全通 -> 机房不能进 S（14+40+20+10=84），评为 A 级
        let (grade_a, score_a, _, _) = compute_quality_score_and_grade(
            Some("203.0.113.5"),
            Some("JP"),
            Some(110),
            IpPurityClass::Datacenter,
            &all_ok,
        );
        assert_eq!(grade_a, NodeQualityGrade::A);
        assert_eq!(score_a, 84);

        // 3) HK 住宅超低延迟 -> 受限地区硬上限 C 级，score <= 59，geo_risk == "high"
        let hk_services = ServiceReachability {
            openai: Some(false),
            claude: Some(false),
            google: Some(true),
            cursor: Some(true),
            cn: Some(true),
        };
        let (grade_hk, score_hk, risk_hk, summary_hk) = compute_quality_score_and_grade(
            Some("192.0.2.8"),
            Some("HK"),
            Some(35),
            IpPurityClass::Residential,
            &hk_services,
        );
        assert_eq!(grade_hk, NodeQualityGrade::C);
        assert!(score_hk <= 59);
        assert_eq!(risk_hk, "high");
        assert!(summary_hk.contains("受限地区"));

        // 4) 不可达 -> F 级 0 分
        let (grade_f, score_f, risk_f, _) = compute_quality_score_and_grade(
            None,
            None,
            None,
            IpPurityClass::Unknown,
            &ServiceReachability::default(),
        );
        assert_eq!(grade_f, NodeQualityGrade::F);
        assert_eq!(score_f, 0);
        assert_eq!(risk_f, "unreachable");
    }
}
