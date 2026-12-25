//! Qoder 账号用例：贴 PAT、启停、取能签名的 job token。
//!
//! 导入时就把 PAT 换成 job token 并问一次 userinfo。换不成的 PAT 不入库——
//! 否则列表里会出现一个永远发不出请求的号。短票过期后再拿 PAT 换，不走刷新接口。

use crate::auth;
use crate::model::{QoderAccount, QoderBackend, QoderIdentity, QoderStatus};
use crate::protocol;
use crate::repo::{QoderAccounts, StoredPat, Upserted};
use crate::usage;
use aetherhub_core::{AppError, ErrorCode, QoderAccountId, Result, Secret};
use aetherhub_store::{Db, QoderSecret, SecretStore};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

pub struct QoderService {
    db: Arc<Db>,
    pub repo: QoderAccounts,
    http: RwLock<reqwest::Client>,
    proxy_url: RwLock<Option<String>>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub accounts: Vec<QoderAccount>,
    pub created: usize,
    pub updated: usize,
    pub skipped: Vec<String>,
}

fn normalize_proxy(proxy_url: Option<String>) -> Option<String> {
    proxy_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn build_http_client(proxy_url: Option<&str>) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30));
    if let Some(url) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        match reqwest::Proxy::all(url) {
            Ok(proxy) => {
                let proxy =
                    proxy.no_proxy(reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
                builder = builder.no_proxy().proxy(proxy);
            }
            Err(err) => {
                tracing::error!(%err, proxy = %url, "Qoder 出站代理地址无效，按 Fail-Closed 阻断直连");
                let dead = reqwest::Proxy::all("http://127.0.0.1:1")
                    .expect("static fail-closed proxy URL is valid");
                builder = builder.no_proxy().proxy(dead);
            }
        }
    } else {
        builder = builder.no_proxy();
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

impl QoderService {
    pub fn new(db: Arc<Db>, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            repo: QoderAccounts::new(db.clone(), secrets),
            db,
            http: RwLock::new(build_http_client(None)),
            proxy_url: RwLock::new(None),
            refresh_locks: Mutex::new(HashMap::new()),
        }
    }

    /// 同步网关配置的出站代理（`http://`、`https://`、`socks5://`、`socks5h://`）。
    pub fn set_proxy(&self, proxy_url: Option<String>) {
        let clean = normalize_proxy(proxy_url);
        {
            let current = self.proxy_url.read().unwrap_or_else(|e| e.into_inner());
            if *current == clean {
                return;
            }
        }
        let http = build_http_client(clean.as_deref());
        *self.http.write().unwrap_or_else(|e| e.into_inner()) = http;
        *self.proxy_url.write().unwrap_or_else(|e| e.into_inner()) = clean;
    }

    fn http_client(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 优先解析该 Qoder 账号专属绑定的代理节点（PAT 换票与额度查询与推理保持同 IP），开启强代理隔离时拦截未绑定账号。
    fn http_client_for_account(
        &self,
        id: &QoderAccountId,
        account: Option<&QoderAccount>,
    ) -> Result<reqwest::Client> {
        let mut keys: Vec<&str> = vec![id.as_str()];
        if let Some(a) = account {
            keys.push(&a.label);
            keys.push(&a.account_ref);
            if let Some(ref em) = a.email {
                keys.push(em);
            }
        }
        let global = self
            .proxy_url
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let resolved = aetherhub_store::proxy_nodes::resolve_account_proxy_checked(
            &self.db,
            &["qoder"],
            &keys,
            global.as_deref(),
        )?;
        if resolved == global {
            return Ok(self.http_client());
        }
        Ok(build_http_client(resolved.as_deref()))
    }

    fn refresh_lock(&self, id: &QoderAccountId) -> Arc<tokio::sync::Mutex<()>> {
        self.refresh_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id.as_str().to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn models(&self) -> Vec<String> {
        protocol::catalog()
    }

    pub fn list(&self) -> Result<Vec<QoderAccount>> {
        self.repo.list()
    }

    pub fn get(&self, id: &QoderAccountId) -> Result<QoderAccount> {
        self.repo.get(id)
    }

    pub fn remove(&self, id: &QoderAccountId) -> Result<()> {
        self.repo.remove(id)
    }

    pub fn set_enabled(&self, id: &QoderAccountId, enabled: bool) -> Result<QoderAccount> {
        self.repo.set_enabled(id, enabled)
    }

    pub fn set_note(&self, id: &QoderAccountId, note: Option<&str>) -> Result<QoderAccount> {
        self.repo.set_note(id, note)
    }

    pub fn identity_of_label(&self, label: &str) -> Option<QoderIdentity> {
        let account = self.repo.by_label(label).ok()??;
        Some(self.repo.identity_of(&account))
    }

    /// 聊天被拒（短票过期）之后调用。只让当前 `job_token` 失效并保持 `Active`，
    /// 账号仍持有长效 PAT，下一轮取票或自愈刷新会自动用 PAT 重换。
    pub fn invalidate_label(&self, label: &str) {
        let Ok(Some(account)) = self.repo.by_label(label) else {
            return;
        };
        let _ = self.repo.expire_token(&account.id);
    }

    /// 按账号 id 驱逐短期 `job_token`，保持账号 `Active` 状态。
    pub fn invalidate_id(&self, id: &QoderAccountId) {
        let _ = self.repo.expire_token(id);
    }

    /// 后台保活续期：仅当账号启用、活跃、持有 PAT 且 `job_token` 在 `margin_secs` 内过期时才用 PAT 重换。
    pub async fn keepalive_refresh_if_due(&self, id: &str, margin_secs: i64) -> Result<bool> {
        let account_id = QoderAccountId::from_raw(id);
        let account = self.repo.get(&account_id)?;
        if !account.enabled || account.status != QoderStatus::Active || !account.has_token {
            return Ok(false);
        }
        if !self.is_due_for_refresh(&account_id, &account, margin_secs)? {
            return Ok(false);
        }
        let lock = self.refresh_lock(&account_id);
        let _guard = lock.lock().await;
        let account = self.repo.get(&account_id)?;
        if !account.enabled || account.status != QoderStatus::Active || !account.has_token {
            return Ok(false);
        }
        if !self.is_due_for_refresh(&account_id, &account, margin_secs)? {
            return Ok(false);
        }
        self.refresh(&account).await?;
        Ok(true)
    }

    /// 强制单飞重换 `job_token`（若等锁期间已有任务换出新鲜短票则直接复用）。
    pub async fn force_refresh(&self, id: &str) -> Result<String> {
        self.force_refresh_with_proxy(id, None).await
    }

    pub async fn force_refresh_with_proxy(
        &self,
        id: &str,
        proxy_override: Option<&str>,
    ) -> Result<String> {
        let account_id = QoderAccountId::from_raw(id);
        let before = self
            .repo
            .secret(&account_id, QoderSecret::JobToken)?
            .map(|s| s.expose().to_string());
        let lock = self.refresh_lock(&account_id);
        let _guard = lock.lock().await;
        let account = self.repo.get(&account_id)?;
        if !auth::expired(account.access_expires_at.as_deref()) {
            if let Some(cur) = self
                .repo
                .secret(&account_id, QoderSecret::JobToken)?
                .filter(|t| !t.expose().is_empty())
            {
                if before.as_deref() != Some(cur.expose()) {
                    return Ok(cur.expose().to_string());
                }
            }
        }
        self.refresh_with_proxy(&account, proxy_override).await?;
        let fresh = self
            .repo
            .secret(&account_id, QoderSecret::JobToken)?
            .filter(|t| !t.expose().is_empty())
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::SecretMissing,
                    "这个 Qoder 账号没有可用的登录态。",
                )
                .with_hint("重新贴一次 Personal Access Token。")
            })?;
        Ok(fresh.expose().to_string())
    }

    fn is_due_for_refresh(
        &self,
        id: &QoderAccountId,
        account: &QoderAccount,
        margin_secs: i64,
    ) -> Result<bool> {
        let has_job = self
            .repo
            .secret(id, QoderSecret::JobToken)?
            .is_some_and(|t| !t.expose().trim().is_empty());
        if !has_job {
            return Ok(true);
        }
        Ok(expires_within(
            account.access_expires_at.as_deref(),
            margin_secs,
        ))
    }

    /// 一行一个 PAT。`backend` 是默认边；某一行写成 `cn …` 或 `global …` 就改这一行。
    pub async fn import_text(
        &self,
        text: &str,
        backend: QoderBackend,
        note: Option<&str>,
    ) -> Result<ImportReport> {
        self.import_text_with_proxy(text, backend, note, None).await
    }

    pub async fn import_text_with_proxy(
        &self,
        text: &str,
        backend: QoderBackend,
        note: Option<&str>,
        proxy_url: Option<&str>,
    ) -> Result<ImportReport> {
        let lines = parse_lines(text, backend)?;
        let mut report = ImportReport {
            accounts: Vec::new(),
            created: 0,
            updated: 0,
            skipped: Vec::new(),
        };
        let clean_proxy = proxy_url.map(str::trim).filter(|s| !s.is_empty());
        for (line_backend, pat) in lines {
            match self
                .exchange_and_store(line_backend, &pat, note, clean_proxy)
                .await
            {
                Ok(Upserted { account, created }) => {
                    if created {
                        report.created += 1;
                    } else {
                        report.updated += 1;
                    }
                    let account = match self
                        .refresh_usage_with_proxy(&account.id, clean_proxy)
                        .await
                    {
                        Ok(fresh) => fresh,
                        Err(err) => {
                            tracing::warn!(%err, "导入后没问到 Qoder 用量");
                            account
                        }
                    };
                    report.accounts.push(account);
                }
                Err(err) => report.skipped.push(err.message),
            }
        }
        if report.accounts.is_empty() {
            let why = report.skipped.join("；");
            return Err(AppError::invalid(if why.is_empty() {
                "没有导入到任何 Qoder 账号。".to_string()
            } else {
                format!("没有导入到任何 Qoder 账号：{why}")
            })
            .with_hint(
                "到 qoder.com/account/integrations（国内版是 qoder.com.cn）创建一把 Personal Access Token，整行贴进来。",
            ));
        }
        Ok(report)
    }

    async fn exchange_and_store(
        &self,
        backend: QoderBackend,
        pat: &str,
        note: Option<&str>,
        proxy_url: Option<&str>,
    ) -> Result<Upserted> {
        let http = match proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
            Some(url) => build_http_client(Some(url)),
            None => {
                if aetherhub_store::proxy_nodes::strict_isolation_enabled(&self.db) {
                    return Err(AppError::invalid(
                        "已开启强代理隔离：导入 Qoder 账号必须显式指定启用中的代理节点，已阻断直连/全局出口。",
                    ));
                }
                self.http_client()
            }
        };
        let exchanged = auth::exchange_pat(&http, backend, pat)
            .await
            .map_err(|message| {
                AppError::invalid(message)
                    .with_hint("确认这把 PAT 还有效，并且选对了国际版 / 国内版。")
            })?;
        if exchanged.user_id.trim().is_empty() {
            return Err(AppError::invalid(
                "PAT 换到了 job token，但没有拿到 user id。没有 user id 签不出聊天请求。",
            ));
        }
        let machine_id = uuid::Uuid::new_v4().to_string();
        self.repo.upsert(
            &StoredPat {
                backend,
                pat: pat.to_string(),
                user_id: exchanged.user_id,
                email: exchanged.email,
                name: exchanged.name,
                machine_id,
                job_token: exchanged.job_token,
                job_refresh: exchanged.job_refresh,
                expires_at: exchanged.expires_at,
            },
            note,
        )
    }

    /// 问一次套餐和额度，写进账号快照。登录态坏了由 `credential` 标成需要重贴；
    /// 额度接口自己拒绝时只记错误，号还能继续出流量。
    pub async fn refresh_usage(&self, id: &QoderAccountId) -> Result<QoderAccount> {
        self.refresh_usage_with_proxy(id, None).await
    }

    pub async fn refresh_usage_with_proxy(
        &self,
        id: &QoderAccountId,
        proxy_override: Option<&str>,
    ) -> Result<QoderAccount> {
        let token = self.credential_with_proxy(id, proxy_override).await?;
        let account = self.repo.get(id)?;
        let http = match proxy_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(url) => build_http_client(Some(url)),
            None => self.http_client_for_account(id, Some(&account))?,
        };
        match usage::fetch(&http, account.backend, token.expose()).await {
            Ok(snapshot) => {
                self.repo.save_usage(id, &snapshot)?;
                self.repo.get(id)
            }
            Err(err) if err.auth => {
                // 短期 job_token 可能被提前撤销：驱逐短票并用持久 PAT 单飞重换后重试 1 次。
                self.invalidate_id(id);
                match self
                    .force_refresh_with_proxy(id.as_str(), proxy_override)
                    .await
                {
                    Ok(fresh_token) => {
                        match usage::fetch(&http, account.backend, &fresh_token).await {
                            Ok(snapshot) => {
                                self.repo.save_usage(id, &snapshot)?;
                                self.repo.get(id)
                            }
                            Err(retry_err) if retry_err.auth => {
                                let _ = self.repo.record_failure(id, &retry_err.message, None);
                                Err(AppError::unauthorized(retry_err.message)
                                    .with_hint("重新贴一次 Personal Access Token。"))
                            }
                            Err(retry_err) => {
                                let _ = self.repo.record_failure(id, &retry_err.message, None);
                                Err(AppError::upstream(retry_err.message)
                                    .with_hint("过一会儿再刷新。"))
                            }
                        }
                    }
                    Err(refresh_err) => Err(refresh_err),
                }
            }
            Err(err) => {
                let _ = self.repo.record_failure(id, &err.message, None);
                Err(AppError::upstream(err.message).with_hint("过一会儿再刷新。"))
            }
        }
    }

    /// 网关要的短票。快过期就用 PAT 再换一把（按账号串行单飞）。
    pub async fn credential(&self, id: &QoderAccountId) -> Result<Secret> {
        self.credential_with_proxy(id, None).await
    }

    pub async fn credential_with_proxy(
        &self,
        id: &QoderAccountId,
        proxy_override: Option<&str>,
    ) -> Result<Secret> {
        let account = self.repo.get(id)?;
        if !auth::expired(account.access_expires_at.as_deref()) {
            if let Some(token) = self
                .repo
                .secret(id, QoderSecret::JobToken)?
                .filter(|t| !t.expose().is_empty())
            {
                return Ok(token);
            }
        }

        let lock = self.refresh_lock(id);
        let _guard = lock.lock().await;

        let account = self.repo.get(id)?;
        if !auth::expired(account.access_expires_at.as_deref()) {
            if let Some(token) = self
                .repo
                .secret(id, QoderSecret::JobToken)?
                .filter(|t| !t.expose().is_empty())
            {
                return Ok(token);
            }
        }

        self.refresh_with_proxy(&account, proxy_override).await?;
        match self.repo.secret(id, QoderSecret::JobToken)? {
            Some(token) if !token.expose().is_empty() => Ok(token),
            _ => {
                let _ =
                    self.repo
                        .record_failure(id, "没有 job token", Some(QoderStatus::NeedsLogin));
                Err(AppError::new(
                    ErrorCode::SecretMissing,
                    "这个 Qoder 账号没有可用的登录态。",
                )
                .with_hint("重新贴一次 Personal Access Token。"))
            }
        }
    }

    async fn refresh(&self, account: &QoderAccount) -> Result<()> {
        self.refresh_with_proxy(account, None).await
    }

    async fn refresh_with_proxy(
        &self,
        account: &QoderAccount,
        proxy_override: Option<&str>,
    ) -> Result<()> {
        let pat = self
            .repo
            .secret(&account.id, QoderSecret::Pat)?
            .filter(|s| !s.expose().is_empty())
            .ok_or_else(|| {
                let _ = self.repo.record_failure(
                    &account.id,
                    "PAT 不在了",
                    Some(QoderStatus::NeedsLogin),
                );
                AppError::new(ErrorCode::SecretMissing, "这个 Qoder 账号的 PAT 不在了。")
                    .with_hint("重新贴一次 Personal Access Token。")
            })?;
        let http = match proxy_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(url) => build_http_client(Some(url)),
            None => self.http_client_for_account(&account.id, Some(account))?,
        };
        let exchanged = auth::exchange_pat(&http, account.backend, pat.expose())
            .await
            .map_err(|message| self.record_exchange_failure(&account.id, message))?;
        let machine_id = self.repo.identity_of(account).machine_id;
        self.repo.store_secrets(
            &account.id,
            &StoredPat {
                backend: account.backend,
                pat: pat.expose().to_string(),
                user_id: if exchanged.user_id.is_empty() {
                    account.user_id.clone().unwrap_or_default()
                } else {
                    exchanged.user_id
                },
                email: if exchanged.email.is_empty() {
                    account.email.clone().unwrap_or_default()
                } else {
                    exchanged.email
                },
                name: if exchanged.name.is_empty() {
                    account.display_name.clone().unwrap_or_default()
                } else {
                    exchanged.name
                },
                machine_id,
                job_token: exchanged.job_token,
                job_refresh: exchanged.job_refresh,
                expires_at: exchanged.expires_at,
            },
        )
    }

    fn record_exchange_failure(&self, id: &QoderAccountId, message: String) -> AppError {
        if is_permanent_pat_rejection(&message) {
            let _ = self
                .repo
                .record_failure(id, &message, Some(QoderStatus::NeedsLogin));
            AppError::unauthorized(message).with_hint("重新贴一次 Personal Access Token。")
        } else {
            let _ = self.repo.record_failure(id, &message, None);
            AppError::upstream(message)
        }
    }
}

fn expires_within(expires_at: Option<&str>, margin_secs: i64) -> bool {
    let Some(raw) = expires_at.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Ok(when) = time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
    else {
        return true;
    };
    time::OffsetDateTime::now_utc() + time::Duration::seconds(margin_secs.max(0)) >= when
}

/// 区分 PAT 永久失效（401/403 或明确无效 PAT）与暂时性网络/超时/5xx/429 抖动。
fn is_permanent_pat_rejection(message: &str) -> bool {
    let trimmed = message.trim();
    if trimmed.starts_with("连不上 Qoder") {
        return false;
    }
    if trimmed.contains("（500）")
        || trimmed.contains("（502）")
        || trimmed.contains("（503）")
        || trimmed.contains("（504）")
        || trimmed.contains("（429）")
        || trimmed.contains("(500)")
        || trimmed.contains("(502)")
        || trimmed.contains("(503)")
        || trimmed.contains("(504)")
        || trimmed.contains("(429)")
    {
        return false;
    }
    if trimmed.contains("（401）")
        || trimmed.contains("(401)")
        || trimmed.contains("（403）")
        || trimmed.contains("(403)")
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    [
        "invalid_grant",
        "invalid_token",
        "invalid token",
        "invalid pat",
        "invalid personal",
        "personal access token is invalid",
        "pat expired",
        "pat invalid",
        "token revoked",
        "token expired",
        "token has expired",
        "unauthorized",
        "access_denied",
        "无效的 pat",
        "pat 已失效",
        "pat 已过期",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn parse_lines(text: &str, default_backend: QoderBackend) -> Result<Vec<(QoderBackend, String)>> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (backend, token) = match line.split_once(char::is_whitespace) {
            Some((head, rest))
                if matches!(
                    head.to_ascii_lowercase().as_str(),
                    "cn" | "global" | "qoder-cn"
                ) =>
            {
                (QoderBackend::parse(head), rest.trim())
            }
            _ => (default_backend, line),
        };
        if token.chars().any(char::is_whitespace) || token.chars().count() < 8 {
            return Err(AppError::invalid("每一行应该是一把 PAT，不要夹空格。").with_hint(
                "国际版在 qoder.com/account/integrations 创建，国内版在 qoder.com.cn 的同一页。",
            ));
        }
        out.push((backend, token.to_string()));
    }
    if out.is_empty() {
        return Err(AppError::invalid("没有贴到 PAT。").with_hint(
            "国际版在 qoder.com/account/integrations 创建，国内版在 qoder.com.cn 的同一页。",
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aetherhub_store::MemorySecrets;

    fn service() -> QoderService {
        QoderService::new(
            Arc::new(Db::open_in_memory().unwrap()),
            Arc::new(MemorySecrets::new()),
        )
    }

    #[test]
    fn set_proxy_normalizes_and_clears_proxy_url() {
        let svc = service();
        svc.set_proxy(Some("  http://127.0.0.1:7890  ".into()));
        assert_eq!(
            svc.proxy_url.read().unwrap().as_deref(),
            Some("http://127.0.0.1:7890")
        );
        svc.set_proxy(Some("   ".into()));
        assert!(svc.proxy_url.read().unwrap().is_none());
    }

    #[tokio::test]
    async fn credential_waits_on_per_account_lock_and_double_checks_expiry() {
        let svc = Arc::new(service());
        let up = svc
            .repo
            .upsert(
                &StoredPat {
                    backend: QoderBackend::Global,
                    pat: "pat_1234567890".into(),
                    user_id: "u1".into(),
                    email: "u1@example.com".into(),
                    name: "u1".into(),
                    machine_id: "m1".into(),
                    job_token: "stale-job-token".into(),
                    job_refresh: "jr1".into(),
                    expires_at: "2020-01-01T00:00:00Z".into(),
                },
                None,
            )
            .unwrap();
        let id = up.account.id.clone();

        // 模拟前一个并发任务正持有账号刷新锁并刚刚把新票写回库：
        // 后一个任务拿到锁后双检发现已不过期，不应再去联网 exchange_pat。
        let lock = svc.refresh_lock(&id);
        let guard = lock.lock().await;
        let svc_waiter = Arc::clone(&svc);
        let id_waiter = id.clone();
        let waiter = tokio::spawn(async move { svc_waiter.credential(&id_waiter).await });
        tokio::task::yield_now().await;

        svc.repo
            .store_secrets(
                &id,
                &StoredPat {
                    backend: QoderBackend::Global,
                    pat: "pat_1234567890".into(),
                    user_id: "u1".into(),
                    email: "u1@example.com".into(),
                    name: "u1".into(),
                    machine_id: "m1".into(),
                    job_token: "fresh-job-token".into(),
                    job_refresh: "jr2".into(),
                    expires_at: "2099-01-01T00:00:00Z".into(),
                },
            )
            .unwrap();
        drop(guard);

        let token = waiter.await.unwrap().unwrap();
        assert_eq!(token.expose(), "fresh-job-token");
    }

    #[test]
    fn invalidate_label_expires_job_token_and_keeps_account_active() {
        let svc = service();
        let up = svc
            .repo
            .upsert(
                &StoredPat {
                    backend: QoderBackend::Global,
                    pat: "pat_1234567890".into(),
                    user_id: "u-inv".into(),
                    email: "inv@example.com".into(),
                    name: "inv".into(),
                    machine_id: "m-inv".into(),
                    job_token: "jt-live".into(),
                    job_refresh: "jr-live".into(),
                    expires_at: "2099-01-01T00:00:00Z".into(),
                },
                None,
            )
            .unwrap();
        assert_eq!(up.account.status, QoderStatus::Active);

        svc.invalidate_label(&up.account.label());
        let after = svc.get(&up.account.id).unwrap();
        assert_eq!(
            after.status,
            QoderStatus::Active,
            "job_token 失效不应把持有有效 PAT 的 Qoder 账号标为 NeedsLogin"
        );
        assert!(
            auth::expired(after.access_expires_at.as_deref()),
            "应仅将 job_token 过期时间置为过期，让下次取票自动用 PAT 重换"
        );
    }

    #[test]
    fn refresh_failure_only_marks_needs_login_on_permanent_auth_rejection() {
        let svc = service();
        let up = svc
            .repo
            .upsert(
                &StoredPat {
                    backend: QoderBackend::Global,
                    pat: "pat_1234567890".into(),
                    user_id: "u-err".into(),
                    email: "err@example.com".into(),
                    name: "err".into(),
                    machine_id: "m-err".into(),
                    job_token: "jt-1".into(),
                    job_refresh: "jr-1".into(),
                    expires_at: "2099-01-01T00:00:00Z".into(),
                },
                None,
            )
            .unwrap();

        for transient in [
            "连不上 Qoder：connection timed out",
            "PAT 交换失败（502）：Bad Gateway",
            "PAT 交换失败（503）：Service Unavailable",
            "PAT 交换失败（429）：Too Many Requests",
        ] {
            let err = svc.record_exchange_failure(&up.account.id, transient.into());
            assert_eq!(err.code, ErrorCode::Upstream);
            assert_eq!(
                svc.get(&up.account.id).unwrap().status,
                QoderStatus::Active,
                "暂态错误 `{transient}` 不应把账号标成 NeedsLogin"
            );
        }

        let err = svc.record_exchange_failure(
            &up.account.id,
            "PAT 交换失败（401）：invalid personal access token".into(),
        );
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert_eq!(
            svc.get(&up.account.id).unwrap().status,
            QoderStatus::NeedsLogin
        );
    }

    #[tokio::test]
    async fn keepalive_refresh_if_due_skips_fresh_and_disabled_accounts() {
        let svc = service();
        let up = svc
            .repo
            .upsert(
                &StoredPat {
                    backend: QoderBackend::Global,
                    pat: "pat_1234567890".into(),
                    user_id: "u-ka".into(),
                    email: "ka@example.com".into(),
                    name: "ka".into(),
                    machine_id: "m-ka".into(),
                    job_token: "jt-fresh".into(),
                    job_refresh: "jr-fresh".into(),
                    expires_at: "2099-01-01T00:00:00Z".into(),
                },
                None,
            )
            .unwrap();
        assert!(!svc
            .keepalive_refresh_if_due(up.account.id.as_str(), 600)
            .await
            .unwrap());

        svc.invalidate_id(&up.account.id);
        svc.set_enabled(&up.account.id, false).unwrap();
        assert!(!svc
            .keepalive_refresh_if_due(up.account.id.as_str(), 600)
            .await
            .unwrap());
    }
}
