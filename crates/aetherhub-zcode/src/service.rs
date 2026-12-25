//! ZCode 账号用例：导入、启停、取凭证。
//!
//! 这里没有「刷新」：编码套餐的 API key 是永久的，体验套餐的 JWT 连 `exp` 都没有
//! （官方客户端不按时效拒绝，八天前签发的照样能用）。凭证失效只会以上游 401 的形式
//! 出现，那时候要做的是让用户在官方客户端重登一次再导入，而不是在这里续期。

use crate::import::{self, ImportedAccount};
use crate::model::{ZcodeAccount, ZcodePlan, ZcodeProvider, ZcodeStatus};
use crate::protocol;
use crate::repo::{Upserted, ZcodeAccounts};
use aetherhub_core::{now_iso, AppError, ErrorCode, Result, Secret, ZcodeAccountId};
use aetherhub_store::{Db, SecretStore, ZcodeSecret};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// ZCode 单个计费余额桶（来自 `GET /api/v1/zcode-plan/billing/balance` 的 `data.balances[*]`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ZcodeQuotaBucket {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_units: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_units: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_units: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_units: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

/// ZCode 账号余额摘要。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ZcodeQuotaSummary {
    pub account_id: String,
    pub enterprise: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_name: Option<String>,
    pub remaining: f64,
    pub total: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub buckets: Vec<ZcodeQuotaBucket>,
    pub summary_text: String,
    pub checked_at: String,
}

fn format_compact_quota_num(n: f64) -> String {
    if (n - n.round()).abs() < 1e-6 {
        format!("{}", n.round() as i64)
    } else {
        format!("{n:.2}")
    }
}

fn value_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn value_as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// 解析 `GET /api/v1/zcode-plan/billing/balance` 响应载荷。
pub fn parse_balance_payload(account_id: &str, payload: &Value) -> Result<ZcodeQuotaSummary> {
    let data = payload
        .get("data")
        .filter(|d| d.is_object())
        .ok_or_else(|| AppError::upstream("ZCode 余额响应缺少 data 字段"))?;

    let checked_at = now_iso();
    if data
        .get("displayMode")
        .and_then(Value::as_str)
        .is_some_and(|m| m.eq_ignore_ascii_case("enterprise"))
    {
        return Ok(ZcodeQuotaSummary {
            account_id: account_id.to_string(),
            enterprise: true,
            plan_name: Some("企业套餐".to_string()),
            remaining: 0.0,
            total: 0.0,
            expires_at: None,
            buckets: Vec::new(),
            summary_text: "企业套餐（无限额度）".to_string(),
            checked_at,
        });
    }

    let raw_buckets = data
        .get("balances")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut buckets = Vec::with_capacity(raw_buckets.len());
    let mut remaining = 0.0f64;
    let mut total = 0.0f64;
    let mut expires_at: Option<i64> = None;

    for item in raw_buckets {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let str_field = |k: &str| {
            obj.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let total_units = obj.get("total_units").and_then(value_as_f64);
        let used_units = obj.get("used_units").and_then(value_as_f64);
        let remaining_units = obj.get("remaining_units").and_then(value_as_f64);
        let available_units = obj.get("available_units").and_then(value_as_f64);
        let exp = obj.get("expires_at").and_then(value_as_i64);

        let bucket_rem = available_units
            .or(remaining_units)
            .or_else(|| match (total_units, used_units) {
                (Some(t), Some(u)) => Some((t - u).max(0.0)),
                _ => None,
            })
            .unwrap_or(0.0)
            .max(0.0);
        remaining += bucket_rem;
        total += total_units.unwrap_or(0.0).max(0.0);
        if let Some(e) = exp.filter(|&x| x > 0) {
            expires_at = Some(match expires_at {
                Some(prev) => prev.min(e),
                None => e,
            });
        }
        buckets.push(ZcodeQuotaBucket {
            plan_id: str_field("plan_id"),
            show_name: str_field("show_name"),
            unit_type: str_field("unit_type"),
            meter: str_field("meter"),
            total_units,
            used_units,
            remaining_units,
            available_units,
            expires_at: exp,
        });
    }

    let plan_name = buckets.first().and_then(|b| b.show_name.clone());
    let summary_text = if remaining <= 0.0 && total > 0.0 {
        match &plan_name {
            Some(p) => format!(
                "{p} · 0 / {} 积分（已耗尽）",
                format_compact_quota_num(total)
            ),
            None => format!("0 / {} 积分（已耗尽）", format_compact_quota_num(total)),
        }
    } else if remaining <= 0.0 && buckets.is_empty() {
        "0 积分（已耗尽）".to_string()
    } else if total > 0.0 {
        match &plan_name {
            Some(p) => format!(
                "{p} · 剩余 {} / {} 积分",
                format_compact_quota_num(remaining),
                format_compact_quota_num(total)
            ),
            None => format!(
                "剩余 {} / {} 积分",
                format_compact_quota_num(remaining),
                format_compact_quota_num(total)
            ),
        }
    } else {
        match &plan_name {
            Some(p) => format!("{p} · 剩余 {} 积分", format_compact_quota_num(remaining)),
            None => format!("剩余 {} 积分", format_compact_quota_num(remaining)),
        }
    };

    Ok(ZcodeQuotaSummary {
        account_id: account_id.to_string(),
        enterprise: false,
        plan_name,
        remaining,
        total,
        expires_at,
        buckets,
        summary_text,
        checked_at,
    })
}

pub struct ZcodeService {
    db: Arc<Db>,
    pub repo: ZcodeAccounts,
    proxy: Mutex<Option<String>>,
    /// 探活 `GET /api/paas/v4/models` 返回 200 时自动捕获的上游实时模型列表。
    live_models: RwLock<Vec<String>>,
    balance_base_override: RwLock<Option<String>>,
    #[cfg(test)]
    probe_base_override: Option<String>,
    #[cfg(test)]
    credentials_path_override: Option<PathBuf>,
}

fn normalize_proxy(proxy_url: Option<String>) -> Option<String> {
    proxy_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn build_http_client(proxy_url: Option<&str>) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(20));
    if let Some(url) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        match reqwest::Proxy::all(url) {
            Ok(proxy) => {
                let proxy =
                    proxy.no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
                builder = builder.no_proxy().proxy(proxy);
            }
            Err(err) => {
                tracing::error!(%err, proxy = %url, "ZCode 出站代理地址无效，按 Fail-Closed 阻断直连");
                let dead = reqwest::Proxy::all("http://127.0.0.1:1")
                    .expect("static fail-closed proxy URL is valid");
                builder = builder.no_proxy().proxy(dead);
            }
        }
    } else {
        // 显式禁用系统代理，防止 proxy=None 时静默走宿主 OS 代理泄露出口
        builder = builder.no_proxy();
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

fn derive_device_mid(seed: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("zcode-device-mid:{seed}").as_bytes());
    digest.iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// 一次导入的结果。逐条报，因为一份凭证文件里常常同时有个人版、团队版和体验套餐。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub accounts: Vec<ZcodeAccount>,
    pub created: usize,
    pub updated: usize,
    /// 跳过的条目（解不开、形状不对），给用户一个能看懂的交代。
    pub skipped: Vec<String>,
}

impl ZcodeService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        let svc = Self {
            repo: ZcodeAccounts::new(db.clone(), secrets),
            db,
            proxy: Mutex::new(None),
            live_models: RwLock::new(Vec::new()),
            balance_base_override: RwLock::new(None),
            #[cfg(test)]
            probe_base_override: None,
            #[cfg(test)]
            credentials_path_override: None,
        };
        let _ = svc.cleanup_duplicates();
        svc
    }

    #[cfg(test)]
    fn with_probe_base(mut self, base: impl Into<String>) -> Self {
        self.probe_base_override = Some(base.into());
        self
    }

    #[cfg(test)]
    fn with_credentials_path(mut self, path: PathBuf) -> Self {
        self.credentials_path_override = Some(path);
        self
    }

    /// 同步网关配置的出站代理（`http://`、`https://`、`socks5://`、`socks5h://`）。
    pub fn set_proxy(&self, proxy: Option<String>) {
        let clean = normalize_proxy(proxy);
        *self.proxy.lock().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    fn account_keys(account: &ZcodeAccount) -> Vec<&str> {
        let mut keys: Vec<&str> = vec![
            account.id.as_str(),
            account.label.as_str(),
            account.account_ref.as_str(),
        ];
        if let Some(ref em) = account.email {
            keys.push(em.as_str());
        }
        keys
    }

    fn http_client_for_account(&self, account: &ZcodeAccount) -> Result<reqwest::Client> {
        let keys = Self::account_keys(account);
        let global = self.proxy.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let proxy = aetherhub_store::proxy_nodes::resolve_account_proxy_checked(
            &self.db,
            &["zcode"],
            &keys,
            global.as_deref(),
        )?;
        Ok(build_http_client(proxy.as_deref()))
    }

    fn probe_base(&self, provider: ZcodeProvider) -> String {
        #[cfg(test)]
        if let Some(ref base) = self.probe_base_override {
            return base.clone();
        }
        protocol::biz_host(provider).to_string()
    }

    /// 覆盖 ZCode 余额查询根地址（用于本地模拟测试，默认 `https://zcode.z.ai`）。
    pub fn set_balance_base_override(&self, base: Option<String>) {
        let clean = base
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());
        *self
            .balance_base_override
            .write()
            .unwrap_or_else(|e| e.into_inner()) = clean;
    }

    fn balance_base(&self) -> String {
        if let Some(ref ov) = *self
            .balance_base_override
            .read()
            .unwrap_or_else(|e| e.into_inner())
        {
            return ov.clone();
        }
        #[cfg(test)]
        if let Some(ref base) = self.probe_base_override {
            return base.trim_end_matches('/').to_string();
        }
        if let Ok(env_base) = std::env::var("ZCODE_BALANCE_BASE_URL") {
            let trimmed = env_base.trim().trim_end_matches('/');
            if trimmed.starts_with("http://127.0.0.1") || trimmed.starts_with("http://localhost") {
                return trimmed.to_string();
            }
        }
        protocol::ZCODE_ORIGIN.to_string()
    }

    /// 只读查询 ZCode 账号余额（`GET {base}/api/v1/zcode-plan/billing/balance`），解析 `data.balances[*]`。
    pub async fn refresh_quota(&self, id: &str) -> Result<ZcodeQuotaSummary> {
        let account_id = ZcodeAccountId::from_raw(id);
        let account = self.repo.get(&account_id)?;
        let jwt = self
            .repo
            .secret(&account_id, ZcodeSecret::Jwt)?
            .filter(|s| !s.expose().trim().is_empty());
        let has_api_key = self
            .repo
            .secret(&account_id, ZcodeSecret::ApiKey)?
            .is_some_and(|s| !s.expose().trim().is_empty());

        if account.provider == ZcodeProvider::Bigmodel {
            return Err(AppError::new(
                ErrorCode::UnsupportedPlatform,
                "智谱/CodingPlan 永久 API Key 暂不支持 zcode.z.ai 体验套餐余额接口，账号状态正常",
            ));
        }

        let Some(token) = jwt else {
            if has_api_key || account.plan == ZcodePlan::CodingPlan {
                return Err(AppError::new(
                    ErrorCode::UnsupportedPlatform,
                    "智谱/CodingPlan 永久 API Key 暂不支持 zcode.z.ai 体验套餐余额接口，账号状态正常",
                ));
            }
            return Err(AppError::new(
                ErrorCode::SecretMissing,
                "该 ZCode 账号缺少可用凭证（JWT / API Key）。",
            ));
        };

        let base = self.balance_base();
        let url = format!(
            "{}/api/v1/zcode-plan/billing/balance",
            base.trim_end_matches('/')
        );
        let http = self.http_client_for_account(&account)?;
        let keys = Self::account_keys(&account);
        let device_mid = aetherhub_store::proxy_nodes::pinned_machine_id_for_account(
            &self.db,
            &["zcode"],
            &keys,
        )
        .unwrap_or_else(|| derive_device_mid(&account.account_ref));

        let mut req = http
            .get(&url)
            .timeout(Duration::from_secs(20))
            .header("Accept", "application/json")
            .header("Authorization", format!("Bearer {}", token.expose().trim()))
            .header("anthropic-version", protocol::ANTHROPIC_VERSION);
        for (k, v) in protocol::control_identity_headers(&device_mid) {
            req = req.header(&k, &v);
        }

        let resp = req.send().await.map_err(|err| {
            let msg = format!("ZCode 余额查询网络异常：{err}");
            let _ = self.repo.record_failure(&account_id, &msg, None);
            AppError::network(msg)
        })?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status == 401 || status == 403 {
            let msg = format!("ZCode 登录态失效（HTTP {status}）");
            // 仅纯 StartPlan JWT 账号才标 NeedsLogin；绝不因 zcode.z.ai 401/403 误杀持有 API Key 的 CodingPlan 好号。
            let next_status = if has_api_key || account.plan == ZcodePlan::CodingPlan {
                None
            } else {
                Some(ZcodeStatus::NeedsLogin)
            };
            let _ = self.repo.record_failure(&account_id, &msg, next_status);
            return Err(AppError::unauthorized(msg));
        }
        if !(200..=299).contains(&status) {
            let msg = format!("ZCode 余额接口返回 HTTP {status}");
            let _ = self.repo.record_failure(&account_id, &msg, None);
            return Err(AppError::upstream(msg));
        }
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|e| AppError::upstream(format!("ZCode 余额响应 JSON 解析失败：{e}")))?;
        if let Some(code) = parsed.get("code").and_then(Value::as_i64) {
            if code != 0 && code != 200 {
                let err_msg = parsed
                    .get("message")
                    .or_else(|| parsed.get("msg"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let msg = if err_msg.is_empty() {
                    format!("ZCode 余额接口返回业务码 {code}")
                } else {
                    format!("ZCode 余额接口返回业务码 {code}: {err_msg}")
                };
                return Err(AppError::upstream(msg));
            }
        }
        let summary = parse_balance_payload(account_id.as_str(), &parsed)?;
        let _ = self.repo.record_success(&account_id);
        Ok(summary)
    }

    fn effective_credentials_path(&self) -> PathBuf {
        #[cfg(test)]
        if let Some(ref path) = self.credentials_path_override {
            return path.clone();
        }
        self.client_credentials_path()
    }

    /// 后台轻量只读保活探活与本机热同步（仅适用 `CodingPlan`）：
    /// - 显式跳过 `StartPlan` 与停用账号（返回 `Ok(false)`，绝不触发阿里云 V3 验证码）；
    /// - 若 `CodingPlan` 处于 `NeedsLogin` 且 `auto_resync_local == true`：尝试读取
    ///   `~/.zcode/v2/credentials.json`，仅当同 `account_ref` 出现不同且非空的 API Key 时热更新并恢复 `Active`；
    /// - 若 `CodingPlan` 处于 `Active` 且启用：经账号专属代理发送只读 `GET {biz_host}/api/paas/v4/models`：
    ///   - `2xx` 更新 `last_checked_at` 并返回 `Ok(true)`；
    ///   - `401/403` 标记 `NeedsLogin` 并返回 `Err`；
    ///   - `404/405` 视作软通过 `Ok(true)`，绝不误杀有效 Key；
    ///   - 其他暂态网络/5xx/429 错误保留 `Active` 状态并返回 `Err`。
    pub async fn keepalive_probe_coding_plan(
        &self,
        id: &str,
        auto_resync_local: bool,
    ) -> Result<bool> {
        let account_id = ZcodeAccountId::from_raw(id);
        let account = self.repo.get(&account_id)?;
        if !account.enabled || account.plan != ZcodePlan::CodingPlan {
            return Ok(false);
        }

        if account.status == ZcodeStatus::NeedsLogin {
            if !auto_resync_local {
                return Ok(false);
            }
            let path = self.effective_credentials_path();
            let Ok(found) = import::read_local(&path) else {
                return Ok(false);
            };
            let current_key = self
                .repo
                .secret(&account_id, ZcodeSecret::ApiKey)?
                .map(|s| s.expose().trim().to_string())
                .unwrap_or_default();
            for item in found {
                if item.plan != ZcodePlan::CodingPlan
                    || !item
                        .account_ref()
                        .eq_ignore_ascii_case(&account.account_ref)
                {
                    continue;
                }
                let Some(new_key) = item
                    .api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|k| !k.is_empty() && *k != current_key)
                else {
                    continue;
                };
                self.repo
                    .store_credentials(&account_id, Some(new_key), None)?;
                tracing::info!(
                    account = %account_id,
                    "ZCode 保活本机热同步：已从 credentials.json 恢复同账号新 API Key 并切回 Active"
                );
                return Ok(true);
            }
            return Ok(false);
        }

        if account.status != ZcodeStatus::Active {
            return Ok(false);
        }

        let Some(key) = self
            .repo
            .secret(&account_id, ZcodeSecret::ApiKey)?
            .filter(|s| !s.expose().trim().is_empty())
        else {
            return Ok(false);
        };

        let base = self.probe_base(account.provider);
        let url = format!("{}/api/paas/v4/models", base.trim_end_matches('/'));
        let http = self.http_client_for_account(&account)?;
        let keys = Self::account_keys(&account);
        let device_mid = aetherhub_store::proxy_nodes::pinned_machine_id_for_account(
            &self.db,
            &["zcode"],
            &keys,
        )
        .unwrap_or_else(|| derive_device_mid(&account.account_ref));

        let mut req = http.get(&url).timeout(Duration::from_secs(15));
        for (k, v) in protocol::auth_headers(ZcodePlan::CodingPlan, key.expose()) {
            req = req.header(&k, &v);
        }
        for (k, v) in protocol::control_identity_headers(&device_mid) {
            req = req.header(&k, &v);
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(err) => {
                let app_err = AppError::network(format!("ZCode CodingPlan 探活连不上上游：{err}"));
                let _ = self
                    .repo
                    .record_failure(&account_id, &app_err.message, None);
                return Err(app_err);
            }
        };
        let status = resp.status().as_u16();
        match status {
            200..=299 => {
                if let Ok(text) = resp.text().await {
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) {
                        if let Some(items) = parsed.get("data").and_then(|v| v.as_array()) {
                            let mut discovered = Vec::new();
                            for item in items {
                                if let Some(id) = item
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    if !discovered
                                        .iter()
                                        .any(|existing: &String| existing.eq_ignore_ascii_case(id))
                                    {
                                        discovered.push(id.to_string());
                                    }
                                }
                            }
                            if !discovered.is_empty() {
                                let mut guard =
                                    self.live_models.write().unwrap_or_else(|e| e.into_inner());
                                for id in discovered {
                                    if !guard
                                        .iter()
                                        .any(|existing| existing.eq_ignore_ascii_case(&id))
                                    {
                                        guard.push(id);
                                    }
                                }
                            }
                        }
                    }
                }
                self.repo.record_success(&account_id)?;
                Ok(true)
            }
            401 | 403 => {
                let msg = format!("ZCode CodingPlan API Key 探活被拒（HTTP {status}）");
                self.repo
                    .record_failure(&account_id, &msg, Some(ZcodeStatus::NeedsLogin))?;
                Err(AppError::unauthorized(msg))
            }
            404 | 405 => {
                self.repo.record_success(&account_id)?;
                Ok(true)
            }
            _ => {
                let msg = format!("ZCode CodingPlan 探活异常（HTTP {status}）");
                self.repo.record_failure(&account_id, &msg, None)?;
                Err(AppError::upstream(msg))
            }
        }
    }

    pub fn models(&self) -> Vec<String> {
        let mut out = protocol::catalog();
        let live = self.live_models.read().unwrap_or_else(|e| e.into_inner());
        for id in live.iter() {
            if !out.iter().any(|existing| existing.eq_ignore_ascii_case(id)) {
                out.push(id.clone());
            }
        }
        out
    }

    pub fn cleanup_duplicates(&self) -> Result<usize> {
        let accounts = self.repo.list()?;
        let mut seen_keys = std::collections::HashSet::new();
        let mut to_remove = Vec::new();
        let mut has_coding_plan = false;

        for acct in &accounts {
            if acct.plan == ZcodePlan::CodingPlan {
                has_coding_plan = true;
                if let Ok(Some(secret)) = self.repo.secret(&acct.id, ZcodeSecret::ApiKey) {
                    let key = (acct.provider, secret.expose().to_string());
                    if !seen_keys.insert(key) {
                        // 相同服务商且相同 API Key 的重复账号，修剪掉
                        to_remove.push(acct.id.clone());
                    }
                }
            }
        }

        // 若已有同服务商同邮箱的 coding-plan 账号，修剪掉冗余的 start-plan 账号；
        // 绝不误删 email=None 或跨服务商的 start-plan 账号。
        if has_coding_plan {
            for acct in &accounts {
                if acct.plan == ZcodePlan::StartPlan {
                    let Some(acct_email) = acct
                        .email
                        .as_deref()
                        .map(str::trim)
                        .filter(|e| !e.is_empty())
                    else {
                        continue;
                    };
                    let same_email_coding = accounts.iter().any(|other| {
                        other.id != acct.id
                            && other.plan == ZcodePlan::CodingPlan
                            && other.provider == acct.provider
                            && other
                                .email
                                .as_deref()
                                .map(str::trim)
                                .is_some_and(|e| e.eq_ignore_ascii_case(acct_email))
                    });
                    if same_email_coding {
                        to_remove.push(acct.id.clone());
                    }
                }
            }
        }

        let count = to_remove.len();
        for id in to_remove {
            let _ = self.repo.remove(&id);
        }
        Ok(count)
    }

    pub fn list(&self) -> Result<Vec<ZcodeAccount>> {
        self.repo.list()
    }

    pub fn get(&self, id: &ZcodeAccountId) -> Result<ZcodeAccount> {
        self.repo.get(id)
    }

    pub fn remove(&self, id: &ZcodeAccountId) -> Result<()> {
        self.repo.remove(id)
    }

    pub fn set_enabled(&self, id: &ZcodeAccountId, enabled: bool) -> Result<ZcodeAccount> {
        self.repo.set_enabled(id, enabled)
    }

    pub fn set_note(&self, id: &ZcodeAccountId, note: Option<&str>) -> Result<ZcodeAccount> {
        self.repo.set_note(id, note)
    }

    /// 本机官方客户端的凭证文件在哪。界面上要显示这个路径，找不到时用户才知道去哪看。
    pub fn client_credentials_path(&self) -> PathBuf {
        import::credentials_path()
    }

    pub fn client_credentials_present(&self) -> bool {
        self.client_credentials_path().is_file()
    }

    /// 从本机官方 ZCode 客户端导入。
    pub fn import_from_client(&self, note: Option<&str>) -> Result<ImportReport> {
        let path = self.client_credentials_path();
        let found = import::read_local(&path)?;
        self.absorb(found, note.or(Some("来自本机 ZCode 客户端")))
    }

    /// 粘贴导入：一行 `{apiKeyId}.{apiKeySecret}`、一个 JWT，或一整份 credentials.json。
    pub fn import_text(
        &self,
        text: &str,
        provider: ZcodeProvider,
        note: Option<&str>,
    ) -> Result<ImportReport> {
        let found = import::parse_pasted(text, provider)?;
        self.absorb(found, note)
    }

    fn absorb(&self, found: Vec<ImportedAccount>, note: Option<&str>) -> Result<ImportReport> {
        let mut report = ImportReport {
            accounts: Vec::new(),
            created: 0,
            updated: 0,
            skipped: Vec::new(),
        };
        for item in found {
            match self.repo.upsert(&item, note) {
                Ok(Upserted { account, created }) => {
                    if created {
                        report.created += 1;
                    } else {
                        report.updated += 1;
                    }
                    report.accounts.push(account);
                }
                Err(err) => {
                    // 一条坏的不该挡住好的：多档套餐是常态，逐条记下来交给界面显示。
                    tracing::warn!(%err, "这条 ZCode 凭证存不进去");
                    report.skipped.push(err.message);
                }
            }
        }
        if report.accounts.is_empty() {
            let why = report.skipped.join("；");
            return Err(AppError::invalid(if why.is_empty() {
                "没有导入到任何 ZCode 账号。".to_string()
            } else {
                format!("没有导入到任何 ZCode 账号：{why}")
            }));
        }
        if let Ok(removed) = self.cleanup_duplicates() {
            if removed > 0 {
                if let Ok(live) = self.repo.list() {
                    let survivors: Vec<ZcodeAccount> = report
                        .accounts
                        .iter()
                        .filter(|acct| live.iter().any(|item| item.id == acct.id))
                        .cloned()
                        .collect();
                    if survivors.is_empty() {
                        return Err(AppError::invalid(
                            "导入的 ZCode 账号已被去重清理（与现有同服务商同邮箱编码套餐或 API Key 重复）。",
                        ));
                    }
                    report.accounts = survivors;
                }
            }
        }
        Ok(report)
    }

    /// 取这个号发请求要用的凭证。编码套餐给 API key，体验套餐给 JWT。
    ///
    /// 是 async 只为了和别的平台一条签名（它们要刷 token）；这里没有网络往返。
    pub async fn credential(&self, id: &ZcodeAccountId) -> Result<Secret> {
        let account = self.repo.get(id)?;
        let kind = match account.plan {
            ZcodePlan::CodingPlan => ZcodeSecret::ApiKey,
            ZcodePlan::StartPlan => ZcodeSecret::Jwt,
        };
        match self.repo.secret(id, kind)? {
            Some(s) if !s.is_empty() => Ok(s),
            _ => {
                let _ = self
                    .repo
                    .record_failure(id, "凭证缺失", Some(ZcodeStatus::NeedsLogin));
                Err(AppError::new(
                    ErrorCode::SecretMissing,
                    match account.plan {
                        ZcodePlan::CodingPlan => "这个 ZCode 账号没有 API key。",
                        ZcodePlan::StartPlan => "这个 ZCode 账号没有 JWT。",
                    },
                )
                .with_hint("在官方 ZCode 客户端里登录一次，然后重新导入。"))
            }
        }
    }

    /// 网关把这个号拿去发请求要知道的三件事：地址、套餐、服务商。
    pub fn dispatch_of(&self, id: &ZcodeAccountId) -> Result<(ZcodeProvider, ZcodePlan)> {
        let a = self.repo.get(id)?;
        Ok((a.provider, a.plan))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherhub_store::MemorySecrets;

    fn service() -> ZcodeService {
        ZcodeService::new(
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(MemorySecrets::new()),
        )
    }

    #[tokio::test]
    async fn a_pasted_api_key_becomes_a_usable_coding_plan_account() {
        let s = service();
        let report = s
            .import_text("abc12345.def67890", ZcodeProvider::Zai, None)
            .unwrap();
        assert_eq!(report.created, 1);
        let account = &report.accounts[0];
        assert_eq!(account.plan, ZcodePlan::CodingPlan);
        assert!(account.has_credential());
        assert_eq!(
            s.credential(&account.id).await.unwrap().expose(),
            "abc12345.def67890"
        );
        assert_eq!(s.dispatch_of(&account.id).unwrap().1, ZcodePlan::CodingPlan);
    }

    #[tokio::test]
    async fn a_start_plan_account_hands_back_the_jwt_not_a_key() {
        let s = service();
        let report = s
            .import_text("head.body.sig", ZcodeProvider::Zai, None)
            .unwrap();
        let account = &report.accounts[0];
        assert_eq!(account.plan, ZcodePlan::StartPlan);
        assert!(account.has_jwt && !account.has_api_key);
        assert_eq!(
            s.credential(&account.id).await.unwrap().expose(),
            "head.body.sig"
        );
    }

    #[tokio::test]
    async fn an_account_without_its_credential_says_why() {
        let s = service();
        let report = s
            .import_text("abc12345.def67890", ZcodeProvider::Zai, None)
            .unwrap();
        let id = report.accounts[0].id.clone();
        s.repo
            .store_credentials(&id, None, None)
            .expect("no-op update");
        // 直接把秘密删掉，模拟秘密库和表不同步。
        s.repo.remove(&id).unwrap();
        assert!(s.credential(&id).await.is_err());
    }

    #[test]
    fn garbage_input_is_refused_with_a_hint() {
        let s = service();
        let err = s
            .import_text("这不是凭证", ZcodeProvider::Zai, None)
            .unwrap_err();
        assert!(err.hint.is_some());
    }

    #[test]
    fn the_catalog_is_not_empty_and_is_all_glm() {
        let s = service();
        let m = s.models();
        assert!(!m.is_empty());
        assert!(m.iter().all(|id| id.starts_with("glm-")));
    }

    #[test]
    fn list_is_read_only_while_new_and_import_prune_duplicates() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecrets::new());
        let s = ZcodeService::new(Arc::clone(&db), Arc::clone(&secrets));

        // Seed both a CodingPlan and a redundant StartPlan directly in repo to verify
        // list() does NOT mutate SQLite on read, whereas ZcodeService::new() and import_text() do.
        s.repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Zai,
                    plan: ZcodePlan::CodingPlan,
                    family: Some("zai-individual-coding-plan".into()),
                    account_uuid: Some("u-1".into()),
                    email: Some("dev@example.com".into()),
                    api_key: Some("key12345.sec67890".into()),
                    jwt: None,
                },
                None,
            )
            .unwrap();
        s.repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Zai,
                    plan: ZcodePlan::StartPlan,
                    family: None,
                    account_uuid: Some("u-start".into()),
                    email: Some("dev@example.com".into()),
                    api_key: None,
                    jwt: Some("hdr.payload.sig".into()),
                },
                None,
            )
            .unwrap();

        // list() must not delete rows behind the caller's back
        assert_eq!(s.list().unwrap().len(), 2);

        // Constructing a new ZcodeService runs startup cleanup_duplicates() once
        let reopened = ZcodeService::new(Arc::clone(&db), Arc::clone(&secrets));
        let remaining = reopened.list().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].plan, ZcodePlan::CodingPlan);

        // Anonymous StartPlan (email=None) must NOT be deleted blindly, while same-email StartPlan IS pruned on import
        reopened
            .repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Zai,
                    plan: ZcodePlan::StartPlan,
                    family: None,
                    account_uuid: Some("u-anon".into()),
                    email: None,
                    api_key: None,
                    jwt: Some("anon.jwt.sig".into()),
                },
                None,
            )
            .unwrap();
        reopened
            .repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Zai,
                    plan: ZcodePlan::StartPlan,
                    family: None,
                    account_uuid: Some("u-dup".into()),
                    email: Some("dev@example.com".into()),
                    api_key: None,
                    jwt: Some("dup.jwt.sig".into()),
                },
                None,
            )
            .unwrap();
        assert_eq!(reopened.list().unwrap().len(), 3);

        reopened
            .import_text("other123.secret456", ZcodeProvider::Zai, None)
            .unwrap();
        let after_import = reopened.list().unwrap();
        // Same-email StartPlan ("dev@example.com") pruned; anonymous StartPlan ("u-anon") safely kept
        assert!(!after_import
            .iter()
            .any(|acct| acct.plan == ZcodePlan::StartPlan
                && acct.email.as_deref() == Some("dev@example.com")));
        assert!(after_import
            .iter()
            .any(|acct| acct.plan == ZcodePlan::StartPlan && acct.email.is_none()));
        assert_eq!(after_import.len(), 3);
    }

    fn read_http_headers_and_reply(stream: &mut std::net::TcpStream, resp: &[u8]) {
        use std::io::{Read, Write};
        // 切回阻塞模式并先读完请求头，优雅半关闭并排空对端 FIN，避免 Windows Winsock 在丢弃未读缓冲时发 TCP RST。
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let mut buf = [0u8; 4096];
        let mut total = 0;
        while total < buf.len() {
            match stream.read(&mut buf[total..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        let _ = stream.write_all(resp);
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut drain = [0u8; 256];
        while matches!(stream.read(&mut drain), Ok(n) if n > 0) {}
    }

    fn spawn_one_shot_http(status_line: &'static str, body: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                read_http_headers_and_reply(&mut stream, resp.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn keepalive_probe_coding_plan_skips_start_plan_handles_status_codes_and_resyncs_local() {
        let s = service();
        s.set_proxy(Some("  http://127.0.0.1:7890  ".into()));
        assert_eq!(
            s.proxy.lock().unwrap().as_deref(),
            Some("http://127.0.0.1:7890")
        );
        s.set_proxy(Some("   ".into()));
        assert!(s.proxy.lock().unwrap().is_none());

        // 1) StartPlan 永远跳过（返回 Ok(false)）
        let start = s
            .import_text("hdr.body.sig", ZcodeProvider::Zai, None)
            .unwrap()
            .accounts
            .remove(0);
        assert!(!s
            .keepalive_probe_coding_plan(start.id.as_str(), true)
            .await
            .unwrap());

        // 2) CodingPlan 200 -> Ok(true) 且更新 last_checked_at，并把新发布的模型并入 models()
        let base_200 = spawn_one_shot_http(
            "200 OK",
            r#"{"data":[{"id":"glm-5.3"},{"id":"glm-5.4-preview"}]}"#,
        );
        let s200 = service().with_probe_base(base_200);
        let up = s200
            .repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Zai,
                    plan: ZcodePlan::CodingPlan,
                    family: Some("zai-individual-coding-plan".into()),
                    account_uuid: Some("u-probe".into()),
                    email: Some("dev@example.com".into()),
                    api_key: Some("abc12345.sec67890".into()),
                    jwt: None,
                },
                None,
            )
            .unwrap();
        assert!(s200
            .keepalive_probe_coding_plan(up.account.id.as_str(), true)
            .await
            .unwrap());
        assert!(s200.get(&up.account.id).unwrap().last_checked_at.is_some());
        let catalog = s200.models();
        assert!(
            catalog.iter().any(|m| m == "glm-5.4-preview"),
            "探活 200 捕获的新模型应自动并入 ZcodeService::models(): {catalog:?}"
        );
        assert_eq!(
            catalog.iter().filter(|m| *m == "glm-5.3").count(),
            1,
            "已有静态模型不应重复出现"
        );

        // 3) 404/405 软通过 Ok(true)，不杀活号
        let base_404 = spawn_one_shot_http("404 Not Found", "not found");
        let s404 = ZcodeService::new(s200.db.clone(), Arc::new(MemorySecrets::new()))
            .with_probe_base(base_404);
        let up404 = s404
            .import_text("soft4041.secret99", ZcodeProvider::Zai, None)
            .unwrap()
            .accounts
            .remove(0);
        assert!(s404
            .keepalive_probe_coding_plan(up404.id.as_str(), false)
            .await
            .unwrap());
        assert_eq!(s404.get(&up404.id).unwrap().status, ZcodeStatus::Active);

        // 4) 401 -> 标 NeedsLogin 并返回 Err；随后从本地 credentials.json 同 account_ref 新 Key 热恢复！
        let dir = tempfile::tempdir().unwrap();
        let cred_path = dir.path().join("credentials.json");
        let base_401 = spawn_one_shot_http("401 Unauthorized", "unauthorized");
        let s401 = service()
            .with_probe_base(base_401)
            .with_credentials_path(cred_path.clone());
        let up401 = s401
            .repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Zai,
                    plan: ZcodePlan::CodingPlan,
                    family: Some("zai-individual-coding-plan".into()),
                    account_uuid: Some("u-resync".into()),
                    email: Some("r@example.com".into()),
                    api_key: Some("oldkey12.oldsec34".into()),
                    jwt: None,
                },
                None,
            )
            .unwrap();
        let err = s401
            .keepalive_probe_coding_plan(up401.account.id.as_str(), true)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert_eq!(
            s401.get(&up401.account.id).unwrap().status,
            ZcodeStatus::NeedsLogin
        );

        // auto_resync_local = false 时不热恢复
        std::fs::write(
            &cred_path,
            serde_json::json!({
                "oauth:active_provider": "zai",
                "account-provider:coding-plan:account:zai-individual-coding-plan:account:u-resync:api-key": "newkey56.newsec78"
            })
            .to_string(),
        )
        .unwrap();
        assert!(!s401
            .keepalive_probe_coding_plan(up401.account.id.as_str(), false)
            .await
            .unwrap());
        assert_eq!(
            s401.get(&up401.account.id).unwrap().status,
            ZcodeStatus::NeedsLogin
        );

        // auto_resync_local = true 且 account_ref 匹配 + 新 Key：热恢复为 Active 并返回 Ok(true)
        assert!(s401
            .keepalive_probe_coding_plan(up401.account.id.as_str(), true)
            .await
            .unwrap());
        assert_eq!(
            s401.get(&up401.account.id).unwrap().status,
            ZcodeStatus::Active
        );
        assert_eq!(
            s401.credential(&up401.account.id).await.unwrap().expose(),
            "newkey56.newsec78"
        );
    }

    #[tokio::test]
    async fn refresh_quota_parses_zcode_billing_balances_from_local_mock() {
        let mock_base = spawn_one_shot_http(
            "200 OK",
            r#"{"code":0,"data":{"balances":[{"plan_id":"start_free","show_name":"体验套餐","unit_type":"credit","meter":"tokens","total_units":1000,"used_units":250,"remaining_units":750,"available_units":750,"expires_at":1900000000},{"plan_id":"bonus","show_name":"活动赠送","unit_type":"credit","total_units":500,"used_units":0,"remaining_units":500,"available_units":500,"expires_at":1850000000}]}}"#,
        );
        let s = service();
        s.set_balance_base_override(Some(mock_base));
        let acct = s
            .import_text("hdr.payload.sig", ZcodeProvider::Zai, None)
            .unwrap()
            .accounts
            .remove(0);

        let quota = s.refresh_quota(acct.id.as_str()).await.unwrap();
        assert!(!quota.enterprise);
        assert_eq!(quota.buckets.len(), 2);
        assert_eq!(quota.remaining, 1250.0);
        assert_eq!(quota.total, 1500.0);
        assert_eq!(quota.expires_at, Some(1850000000));
        assert_eq!(quota.plan_name.as_deref(), Some("体验套餐"));
        assert!(quota.summary_text.contains("剩余 1250 / 1500"));
    }

    #[tokio::test]
    async fn refresh_quota_never_hits_zcode_or_bricks_coding_plan_api_key_accounts() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let _server = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                if let Ok((mut stream, _)) = listener.accept() {
                    hits_clone.fetch_add(1, Ordering::SeqCst);
                    read_http_headers_and_reply(
                        &mut stream,
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\nunauthorized",
                    );
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });

        let s = service();
        s.set_balance_base_override(Some(format!("http://{addr}")));

        // 1) Z.AI CodingPlan（仅 API Key，无 JWT）：绝不请求 zcode.z.ai，也绝不标 NeedsLogin！
        let zai_coding = s
            .import_text("codingkey1.secret1234", ZcodeProvider::Zai, None)
            .unwrap()
            .accounts
            .remove(0);
        let err = s.refresh_quota(zai_coding.id.as_str()).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::UnsupportedPlatform);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(s.get(&zai_coding.id).unwrap().status, ZcodeStatus::Active);

        // 2) BigModel 账号（即便带了 JWT）：也绝不请求 zcode.z.ai，也绝不标 NeedsLogin！
        let bm = s
            .repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Bigmodel,
                    plan: ZcodePlan::CodingPlan,
                    family: Some("bigmodel-coding-plan".into()),
                    account_uuid: Some("u-bm".into()),
                    email: Some("bm@example.com".into()),
                    api_key: Some("bmkey1234.bmsec5678".into()),
                    jwt: Some("hdr.payload.sig".into()),
                },
                None,
            )
            .unwrap();
        let err_bm = s.refresh_quota(bm.account.id.as_str()).await.unwrap_err();
        assert_eq!(err_bm.code, ErrorCode::UnsupportedPlatform);
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert_eq!(s.get(&bm.account.id).unwrap().status, ZcodeStatus::Active);

        // 3) Z.AI CodingPlan 若同时持有 API Key 与失效 JWT：401 时绝不把 CodingPlan 账号标成 NeedsLogin！
        let zai_dual = s
            .repo
            .upsert(
                &ImportedAccount {
                    provider: ZcodeProvider::Zai,
                    plan: ZcodePlan::CodingPlan,
                    family: Some("zai-individual-coding-plan".into()),
                    account_uuid: Some("u-dual".into()),
                    email: Some("dual@example.com".into()),
                    api_key: Some("dualkey12.dualsec34".into()),
                    jwt: Some("hdr.stale.sig".into()),
                },
                None,
            )
            .unwrap();
        let err_dual = s
            .refresh_quota(zai_dual.account.id.as_str())
            .await
            .unwrap_err();
        assert_eq!(err_dual.code, ErrorCode::Unauthorized);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            s.get(&zai_dual.account.id).unwrap().status,
            ZcodeStatus::Active,
            "持有永久 API Key 的 CodingPlan 账号绝不能因 zcode.z.ai 401 被标成 NeedsLogin"
        );
    }
}
