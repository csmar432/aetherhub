//! 「我的账号」命令：托管、授权、刷用量、取码。

use crate::commands::events;
use crate::state::AppState;
use aetherhub_accounts::{
    Account, AccountBilling, AccountPatch, AccountUsage, ActiveSession, KickOutcome,
    MintedApiKeyInfo, NewAccount, OauthSession, OauthState, ProvisionPlan, ProvisionReport,
    UsageEventsReport,
};
use aetherhub_core::{AccountId, AppError, Clock, ErrorCode, Result};
use aetherhub_cursor::AuthBundle;
use aetherhub_store::activity;
use aetherhub_store::keys::AccountSecret;
use aetherhub_switcher::SwitchProfile;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};

/// 账号页要连归档的一起拿：它自己按 `archivedAt` 分开画，切到「已归档」视图不用再问一次。
/// 网关选号走 `repo.list()`（只给没归档的）；刷用量若带了 id，归档的号也能刷。
#[tauri::command(async)]
pub fn accounts_list(state: State<'_, AppState>) -> Result<Vec<Account>> {
    state.accounts.repo.list_all()
}

/// 归档 / 取消归档一批号。归档只是收起来：凭证不动，随时能取回。
#[tauri::command(async)]
pub fn accounts_set_archived(
    state: State<'_, AppState>,
    ids: Vec<String>,
    archived: bool,
) -> Result<Vec<Account>> {
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let account = state
            .accounts
            .repo
            .set_archived(&AccountId::from_raw(id), archived)?;
        activity::info(
            &state.db,
            "accounts",
            Some(&account.email),
            if archived {
                "已归档"
            } else {
                "已取消归档"
            },
        );
        out.push(account);
    }
    Ok(out)
}

/// 按解析后的代理地址构造出站 HTTP 客户端（遵循 Fail-Closed 隔离策略，绝不走裸 `reqwest::Client::new()`）。
fn build_http_client_for_proxy(proxy_url: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(30));
    match proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => {
            let mut proxy = reqwest::Proxy::all(url)
                .map_err(|e| AppError::invalid(format!("代理地址格式无效：{e}")))?;
            if let Some(no_proxy) =
                reqwest::NoProxy::from_string(aetherhub_gateway::outbound::BYPASS_LOCAL)
            {
                proxy = proxy.no_proxy(Some(no_proxy));
            }
            builder = builder.no_proxy().proxy(proxy);
        }
        None => {
            builder = builder.no_proxy();
        }
    }
    builder
        .build()
        .map_err(|e| AppError::internal(format!("初始化 HTTP 客户端失败：{e}")))
}

/// 判断批量文本中是否存在需要联网反查邮箱的裸 Token / `crsr_` 行。
fn has_bare_token_lines(text: &str) -> bool {
    text.lines().any(|raw_line| {
        let line = raw_line.trim();
        if line.is_empty() || line.contains('@') {
            return false;
        }
        let cleaned = line
            .strip_prefix("WorkosCursorSessionToken=")
            .unwrap_or(line)
            .trim();
        aetherhub_accounts::token::normalize_access(cleaned).is_ok()
            || aetherhub_accounts::token::looks_like_user_api_key(cleaned)
    })
}

/// 尝试从裸凭证（session / refresh JWT 或 `crsr_` API Key）自动识别邮箱。
async fn resolve_email_from_creds(
    state: &AppState,
    refresh_token: Option<&str>,
    access_token: Option<&str>,
    api_key: Option<&str>,
    proxy_url: Option<&str>,
) -> Result<String> {
    let http = build_http_client_for_proxy(proxy_url)?;
    for cand in [access_token, refresh_token].into_iter().flatten() {
        let trimmed = cand.trim();
        if !trimmed.is_empty() {
            if let Ok(email) =
                aetherhub_accounts::token::resolve_email_from_token(&http, trimmed).await
            {
                return Ok(email);
            }
        }
    }
    if let Some(key) = api_key
        .map(str::trim)
        .filter(|s| aetherhub_accounts::token::looks_like_user_api_key(s))
    {
        let jwt = aetherhub_accounts::token::exchange_api_key(&http, key).await?;
        if let Some(uid) = aetherhub_accounts::token::extract_user_id(&jwt) {
            if let Ok(existing) = state.accounts.repo.list() {
                if let Some(found) = existing
                    .into_iter()
                    .find(|a| a.workos_user_id.as_deref() == Some(uid.as_str()))
                {
                    return Ok(found.email);
                }
            }
            return Ok(format!("{uid}@cursor.api"));
        }
    }
    Err(aetherhub_core::AppError::invalid(
        "未能从凭证中自动识别邮箱，请检查 Token 是否有效或手动填写邮箱。",
    ))
}

/// 预处理批量粘贴文本：把不含邮箱的裸 Token / `WorkosCursorSessionToken=` / `crsr_` 行
/// 自动在线识别邮箱并补成 `email----token`，其余行原样保留。
async fn enrich_bare_token_lines(
    state: &AppState,
    text: &str,
    proxy_url: Option<&str>,
) -> Result<String> {
    if !has_bare_token_lines(text) {
        return Ok(text.to_string());
    }
    // 先校验代理配置可构建客户端，避免静默忽略无效代理
    let _ = build_http_client_for_proxy(proxy_url)?;
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.contains('@') {
            out.push(raw_line.to_string());
            continue;
        }
        let cleaned = line
            .strip_prefix("WorkosCursorSessionToken=")
            .unwrap_or(line)
            .trim();
        let is_token = aetherhub_accounts::token::normalize_access(cleaned).is_ok();
        let is_key = aetherhub_accounts::token::looks_like_user_api_key(cleaned);
        if is_token || is_key {
            let resolved = if is_key {
                resolve_email_from_creds(state, None, None, Some(cleaned), proxy_url).await
            } else {
                resolve_email_from_creds(state, None, Some(cleaned), None, proxy_url).await
            };
            if let Ok(email) = resolved {
                out.push(format!("{email}----{cleaned}"));
                continue;
            }
        }
        out.push(raw_line.to_string());
    }
    Ok(out.join("\n"))
}

/// 手工添加一个号。支持只粘 Token / `crsr_` API Key 留空邮箱，后端自动识别真实邮箱。
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn accounts_add(
    state: State<'_, AppState>,
    email: String,
    refresh_token: Option<String>,
    // access_token：session / access token（`user_xxx::<jwt>` 或裸 JWT），没 refresh 时靠它撑到过期。
    access_token: Option<String>,
    cursor_password: Option<String>,
    email_password: Option<String>,
    recovery_email: Option<String>,
    api_key: Option<String>,
    note: Option<String>,
    tag: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<Account> {
    let cleaned_access = access_token.map(|s| {
        s.trim()
            .strip_prefix("WorkosCursorSessionToken=")
            .unwrap_or(s.trim())
            .to_string()
    });
    let raw_proxy_node = proxy_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wants_proxy = raw_proxy_node.is_some();
    let needs_online_email = email.trim().is_empty();
    let (resolved_node_id, proxy_url) = if wants_proxy || needs_online_email {
        resolve_login_proxy(&state, raw_proxy_node.clone(), "添加 Cursor 账号")?
    } else {
        (None, None)
    };
    let resolved_email = if needs_online_email {
        resolve_email_from_creds(
            &state,
            refresh_token.as_deref(),
            cleaned_access.as_deref(),
            api_key.as_deref(),
            proxy_url.as_deref(),
        )
        .await?
    } else {
        email
    };
    let tags = tag
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .map(|t| vec![t])
        .unwrap_or_default();
    let account = state.accounts.repo.upsert(NewAccount {
        email: resolved_email,
        refresh_token,
        access_token: cleaned_access,
        cursor_password,
        email_password,
        recovery_email,
        api_key,
        note,
        source: None,
        tags,
    })?;
    if resolved_node_id.is_some() || wants_proxy || auto_pin_machine_id == Some(true) {
        let _ = state.gateway.apply_account_isolation(
            "cursor",
            account.id.as_str(),
            &account.email,
            resolved_node_id.as_deref().or(raw_proxy_node.as_deref()),
            auto_pin_machine_id.unwrap_or(true),
        );
    }
    activity::info(&state.db, "accounts", Some(&account.email), "已添加账号");
    Ok(account)
}

/// 解析一份粘进来的清单，**只预览不写库**。支持裸粘 Token / `WorkosCursorSessionToken=` / `crsr_` 自动反查邮箱。
#[tauri::command]
pub async fn accounts_parse_dump(
    state: State<'_, AppState>,
    text: String,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<aetherhub_accounts::ImportPreview> {
    let _ = auto_pin_machine_id;
    let raw_proxy_node = proxy_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let (_, proxy_url) = if raw_proxy_node.is_some() || has_bare_token_lines(&text) {
        resolve_login_proxy(&state, raw_proxy_node, "解析 Cursor 凭证")?
    } else {
        (None, None)
    };
    let enriched = enrich_bare_token_lines(&state, &text, proxy_url.as_deref()).await?;
    Ok(aetherhub_accounts::preview_import(&enriched).1)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportOutcome {
    pub imported: u32,
    pub skipped: u32,
    /// 逐条失败原因。整批里坏一条不该让其余的都不进来。
    pub failures: Vec<String>,
    /// 收下的那些号的 id，**按清单顺序**。
    ///
    /// 导入完紧接着要自动配置这一批（`accounts_provision_all`），而「这一批」指的就是刚收下的
    /// 这几个，不是库里全部——重新导一次同一份清单，不该把上个月那两百个号又跑一遍。
    /// 同名号是 upsert（更新已有那条），所以 id 里可能有本来就在库里的。
    pub ids: Vec<String>,
}

/// 执行导入。同一份文本再解析一次 —— 前端只拿到预览，明文凭证从没出过 Rust。
#[tauri::command]
pub async fn accounts_import_dump(
    state: State<'_, AppState>,
    text: String,
    tag: Option<String>,
    proxy_node_id: Option<String>,
    auto_pin_machine_id: Option<bool>,
) -> Result<ImportOutcome> {
    let raw_proxy_node = proxy_node_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wants_proxy = raw_proxy_node.is_some();
    let (resolved_node_id, proxy_url) = if wants_proxy || has_bare_token_lines(&text) {
        resolve_login_proxy(&state, raw_proxy_node.clone(), "导入 Cursor 凭证")?
    } else {
        (None, None)
    };
    let enriched = enrich_bare_token_lines(&state, &text, proxy_url.as_deref()).await?;
    let (accepted, report) = aetherhub_accounts::preview_import(&enriched);
    let mut outcome = ImportOutcome {
        imported: 0,
        skipped: report.rejected_count,
        failures: Vec::new(),
        ids: Vec::new(),
    };
    let tag = tag.map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    let node_for_isolation = if raw_proxy_node.as_deref() == Some("__auto__") {
        Some("__auto__")
    } else {
        resolved_node_id.as_deref()
    };
    let should_isolate = wants_proxy || auto_pin_machine_id == Some(true);
    let auto_pin = auto_pin_machine_id.unwrap_or(true);

    for parsed in accepted {
        let email = parsed.email.clone();
        let mut new_account: NewAccount = parsed.into();
        if let Some(ref t) = tag {
            new_account.tags = vec![t.clone()];
        }
        match state.accounts.repo.upsert(new_account) {
            Ok(account) => {
                if should_isolate {
                    let _ = state.gateway.apply_account_isolation(
                        "cursor",
                        account.id.as_str(),
                        &account.email,
                        node_for_isolation,
                        auto_pin,
                    );
                }
                outcome.imported += 1;
                outcome.ids.push(account.id.to_string());
            }
            Err(err) => outcome.failures.push(format!("{email}：{}", err.message)),
        }
    }

    activity::info(
        &state.db,
        "accounts",
        None,
        format!(
            "批量导入：收下 {}，跳过 {}",
            outcome.imported,
            outcome.skipped + outcome.failures.len() as u32
        ),
    );
    Ok(outcome)
}

/// 多选账号按格式复制。格式支持：email / email_password / email_refresh / email_session / json。
/// `info` 按账号 id 附一行说明（界面排好的用量 / 按需 / 积分 / 重置），另起一行跟在凭证后面。
///
/// 复制 Session 时先把每个号的会话过一遍 `session()`：手上那把还活着就原样用，过期了、又有
/// refresh 的换一把新的落库 —— 给出去的 `user_xxx::<jwt>` 才是能登的。换不出来的（仅会话且已过期）
/// 不拦整批，照库里现有的给；与查看单个号的会话 token 一样，记一条活动日志。
#[tauri::command(async)]
pub async fn accounts_copy_selected(
    state: State<'_, AppState>,
    ids: Vec<String>,
    format: String,
    info: Option<HashMap<String, String>>,
) -> Result<String> {
    let ids: Vec<AccountId> = ids.into_iter().map(AccountId::from_raw).collect();
    if format == "email_session" {
        for id in &ids {
            let _ = state.accounts.session(id).await;
        }
        activity::warn(
            &state.db,
            "accounts",
            None,
            format!(
                "已批量复制 {} 个账号的会话 token（user_id::access）",
                ids.len()
            ),
        );
    }
    state
        .accounts
        .repo
        .copy_selected(&ids, &format, &info.unwrap_or_default())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportOutcome {
    /// 写到了哪。前端只拿到路径，文件内容从没经过 IPC。
    pub path: String,
    pub count: u32,
}

/// 把全部账号连凭证导出成一份清单文件，落在 `~/.roviix/exports`。
///
/// 与 `accounts_import_dump` 是同一种文件的两个方向：导出去的文件粘回「批量添加」就能
/// 原样收回。**明文凭证**：文件权限收到 0600，并记一条 warn 级活动日志 —— 和「显示明文」
/// 一样，这是秘密离开 Rust 的显式动作，得留痕。
#[tauri::command(async)]
pub fn accounts_export_dump(state: State<'_, AppState>) -> Result<ExportOutcome> {
    let export = state.accounts.repo.export_dump()?;
    let path = state.exports_dir.join(format!(
        "aetherhub-accounts-{}.json",
        aetherhub_core::file_stamp(aetherhub_core::SystemClock.now())
    ));
    super::backup::write_private(&path, export.json.as_bytes())?;
    activity::warn(
        &state.db,
        "accounts",
        None,
        format!(
            "已导出 {} 个账号的明文凭证：{}",
            export.count,
            path.display()
        ),
    );
    Ok(ExportOutcome {
        path: path.display().to_string(),
        count: export.count as u32,
    })
}

#[tauri::command(async)]
pub fn accounts_patch(
    state: State<'_, AppState>,
    id: String,
    patch: AccountPatch,
) -> Result<Account> {
    state.accounts.repo.patch(&AccountId::from_raw(id), patch)
}

/// 删账号，连带把它从切号池移出。
///
/// 「账号 → 切号」会把号顺带带进池（ARCHITECTURE §5.2 的那次显式拷贝）；账号删了还把档留着，
/// 池里就多一个「已不在账号中」的孤儿，用户得再去切号页删一遍。池里本来没有它是常态，不算错。
/// 只靠「收录当前登录」进池、从没进过账号库的档不受影响——这条路根本走不到它。
#[tauri::command(async)]
pub fn accounts_remove(state: State<'_, AppState>, id: String) -> Result<()> {
    let id = AccountId::from_raw(id);
    let email = state.accounts.repo.get(&id)?.email;
    state.accounts.repo.remove(&id)?;
    activity::info(&state.db, "accounts", Some(&email), "已删除账号");
    match state.switcher.book.remove_by_email(&email) {
        Ok(true) => activity::info(
            &state.db,
            "switcher",
            Some(&email),
            "账号已删除，连带移出切号池",
        ),
        Ok(false) => {}
        // 账号已经删掉了，池里那一档清不掉只是留个孤儿，切号页还能手动移出；不把删账号报成失败。
        Err(err) => tracing::warn!(%err, email, "账号已删除，但从切号池移出失败"),
    }
    Ok(())
}

/// `day_start_ms` 是前端的本地零点（epoch ms）：有它才有「今天 / 近 7 天」两个时间窗。
/// 本地时区只有 WebView 那边知道得可靠，所以由前端递进来。
#[tauri::command]
pub async fn accounts_refresh_usage(
    state: State<'_, AppState>,
    id: String,
    day_start_ms: Option<i64>,
) -> Result<AccountUsage> {
    state
        .accounts
        .refresh_usage(&AccountId::from_raw(id), day_start_ms)
        .await
}

/// 读这个号的 Stripe 订阅账单（标价 / 折扣 / 历史发票）。
///
/// 走 Customer Portal，不走 dashboard。门户密钥不回给前端、不写库。
#[tauri::command]
pub async fn accounts_refresh_billing(
    state: State<'_, AppState>,
    id: String,
) -> Result<AccountBilling> {
    state
        .accounts
        .refresh_billing(&AccountId::from_raw(id))
        .await
}

/// 拉取这个号的单次调用明细（官方 `GetFilteredUsageEvents` / `get-filtered-usage-events`）。
#[tauri::command]
pub async fn accounts_list_usage_events(
    state: State<'_, AppState>,
    id: String,
    page: Option<u32>,
    page_size: Option<u32>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
) -> Result<UsageEventsReport> {
    state
        .accounts
        .list_usage_events(
            &AccountId::from_raw(id),
            page.unwrap_or(1),
            page_size.unwrap_or(50),
            start_ms,
            end_ms,
        )
        .await
}

/// 改这个号的按需计费（开/关 + 每月上限），成功后立刻再刷一遍用量。
///
/// `limit_cents` 是美分；`None` 且开启 = 不封顶。关掉时上限会被忽略。
#[tauri::command]
pub async fn accounts_set_on_demand(
    state: State<'_, AppState>,
    id: String,
    enabled: bool,
    limit_cents: Option<f64>,
    day_start_ms: Option<i64>,
) -> Result<AccountUsage> {
    let account_id = AccountId::from_raw(id);
    let usage = state
        .accounts
        .set_on_demand(&account_id, enabled, limit_cents, day_start_ms)
        .await?;
    let email = state.accounts.repo.get(&account_id).ok().map(|a| a.email);
    let summary = if !enabled {
        "已关闭按需计费".to_string()
    } else if let Some(cents) = limit_cents.filter(|c| *c > 0.0) {
        format!("已开启按需计费（上限 ${:.0}）", cents / 100.0)
    } else {
        "已开启按需计费（不封顶）".to_string()
    };
    activity::info(&state.db, "accounts", email.as_deref(), summary);
    Ok(usage)
}

/// 批量刷。逐个推事件，界面能一行一行亮起来而不是整片转圈。
#[tauri::command]
pub async fn accounts_refresh_all(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Option<Vec<String>>,
    day_start_ms: Option<i64>,
) -> Result<u32> {
    let ids: Vec<AccountId> = match ids {
        Some(list) => list.into_iter().map(AccountId::from_raw).collect(),
        // 没指定就刷所有查得动的。
        None => state
            .accounts
            .repo
            .list()?
            .into_iter()
            .filter(Account::can_query_usage)
            .map(|a| a.id)
            .collect(),
    };

    #[derive(Serialize, Clone)]
    #[serde(rename_all = "camelCase")]
    struct Refreshed {
        id: String,
        ok: bool,
        message: Option<String>,
    }

    let results = state
        .accounts
        .refresh_all(&ids, day_start_ms, &|id, outcome| {
            let _ = app.emit(
                events::ACCOUNT_REFRESHED,
                Refreshed {
                    id: id.to_string(),
                    ok: outcome.is_ok(),
                    message: outcome.err().map(|e| e.message.clone()),
                },
            );
        })
        .await?;
    Ok(results.iter().filter(|(_, r)| r.is_ok()).count() as u32)
}

// ── 自动配置 ────────────────────────────────────────────────────────────────

/// 给一个号跑一遍自动配置：铸 `crsr_` Key → 换桌面 session → 开按需（不封顶）→ 开数据保留 → 刷用量。
/// 哪几步跑、为什么跳过，见 `aetherhub_accounts::provision`。
///
/// 返回的报告里每一步都有结论（做了 / 跳过了为什么 / 失败了什么话），因为这几步的失败多半
/// 是**正当的**：Apple 内购的号开不了按需、团队成员号只有管理员能改。把它们当整体错误抛出来，
/// 用户就只能看到一句「配置失败」而不知道哪一步、还剩什么能用。
#[tauri::command]
pub async fn accounts_provision(
    state: State<'_, AppState>,
    id: String,
    plan: Option<ProvisionPlan>,
    day_start_ms: Option<i64>,
) -> Result<ProvisionReport> {
    let plan = plan.unwrap_or_default();
    if plan.is_empty() {
        return Err(AppError::invalid("没勾任何要配置的项。").with_hint("至少勾一项再开始。"));
    }
    let report = state
        .accounts
        .provision(&AccountId::from_raw(id), &plan, day_start_ms)
        .await?;
    log_provision(&state, &report);
    Ok(report)
}

/// 批量自动配置。逐个推 `ACCOUNT_PROVISIONED` 事件：一个号要走五步十来个请求，一批几十个号
/// 是分钟级的活，只在最后一次性交付结果的话界面得空着转几分钟。
///
/// 不带 `ids` 就配所有**没归档、此刻拿得出会话**的号：没有会话的号五步全都会被跳过，
/// 把它们放进批次只是在报告里堆一片「跳过」。
#[tauri::command]
pub async fn accounts_provision_all(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Option<Vec<String>>,
    plan: Option<ProvisionPlan>,
    day_start_ms: Option<i64>,
) -> Result<Vec<ProvisionReport>> {
    let ids: Vec<AccountId> = match ids {
        Some(list) => list.into_iter().map(AccountId::from_raw).collect(),
        None => state
            .accounts
            .repo
            .list()?
            .into_iter()
            .filter(Account::has_usable_session)
            .map(|a| a.id)
            .collect(),
    };

    let reports = state
        .accounts
        .provision_all(&ids, &plan.unwrap_or_default(), day_start_ms, &|report| {
            let _ = app.emit(events::ACCOUNT_PROVISIONED, report);
        })
        .await?;

    for report in &reports {
        log_provision(&state, report);
    }
    Ok(reports)
}

fn log_provision(state: &State<'_, AppState>, report: &ProvisionReport) {
    let log = match report.ok() {
        true => activity::info,
        false => activity::warn,
    };
    log(&state.db, "accounts", Some(&report.email), report.summary());
}

/// 把一个只有**网站 web token** 的号转成长期号：拿它还活着的网站会话走一次官方
/// `loginDeepControl`，换出桌面 session + refresh 落库。
///
/// 这件事原先只藏在「加入切号本」里顺手做。单独开一个入口是因为它的价值跟切号无关：转完
/// 这个号就有了 refresh，从此能续期、能切号、能复制出一把别人也能用的 `type=session` token，
/// 不再是「几小时后就死」的一次性号。凭证页对 web-only 的号直接给这个动作。
#[tauri::command]
pub async fn accounts_convert_web_to_session(
    state: State<'_, AppState>,
    id: String,
) -> Result<Account> {
    let id = AccountId::from_raw(id);
    let before = state.accounts.repo.get(&id)?;
    if before.has_refresh {
        return Err(AppError::invalid(format!(
            "{} 已经有 refresh_token，不用转换。",
            before.email
        )));
    }
    let account = state.accounts.convert_web_to_session(&id).await?;
    activity::info(
        &state.db,
        "accounts",
        Some(&account.email),
        "已把 web token 转成桌面 session（loginDeepControl）",
    );
    Ok(account)
}

// ── OAuth ──────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OauthStarted {
    pub uuid: String,
    /// 已经在浏览器打开了；这里回一份，方便用户手动复制。
    pub login_url: String,
    /// 是否成功拉起独立隐私 / 无痕窗口；回落到默认浏览器时为 `false`，前端据此提醒防串号。
    pub opened_private: bool,
}

/// 统一解析登录 / 导入期选定的代理节点（支持 `"__auto__"` 按最小负载均衡分配与强隔离守卫检查）。
pub(crate) fn resolve_login_proxy(
    state: &AppState,
    proxy_node_id: Option<String>,
    action_label: &str,
) -> Result<(Option<String>, Option<String>)> {
    let raw_node = proxy_node_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let chosen_node_id = if raw_node.as_deref() == Some("__auto__") {
        let nodes: Vec<_> = aetherhub_store::proxy_nodes::list_nodes(&state.db)
            .into_iter()
            .filter(|n| n.enabled)
            .collect();
        if nodes.is_empty() {
            if aetherhub_store::proxy_nodes::strict_isolation_enabled(&state.db) {
                return Err(AppError::invalid(
                    "已开启「强隔离守卫」，但代理节点池中没有已启用的节点，请先在「线路与体检」中添加并启用代理节点。",
                ));
            }
            None
        } else {
            let bindings = aetherhub_store::proxy_nodes::list_bindings(&state.db);
            let mut counts: HashMap<String, usize> = HashMap::new();
            for b in bindings {
                *counts.entry(b.node_id).or_insert(0) += 1;
            }
            nodes
                .into_iter()
                .min_by_key(|n| counts.get(&n.id).copied().unwrap_or(0))
                .map(|n| n.id)
        }
    } else {
        raw_node
    };

    let proxy_url = if let Some(ref nid) = chosen_node_id {
        let resolved =
            aetherhub_store::proxy_nodes::resolved_node_url(&state.db, nid).ok_or_else(|| {
                AppError::invalid(
                    "所选代理节点不存在或已停用，请先在「线路与体检」中检查节点状态。",
                )
            })?;
        Some(resolved)
    } else if aetherhub_store::proxy_nodes::strict_isolation_enabled(&state.db) {
        return Err(AppError::invalid(format!(
            "已开启「强隔离守卫」：为避免多号共用本机直连 IP，请先选择专属代理节点（或选「自动分配均衡节点」）再{action_label}。"
        )));
    } else {
        state.gateway.settings().proxy_url
    };

    Ok((chosen_node_id, proxy_url))
}

/// 开一次 OAuth：生成 PKCE、优先用隐私窗口打开登录页、后台开始轮询。
///
/// **弹窗关掉不影响收 token** —— 轮询是后台任务，跟窗口没关系（§2.3）。
#[tauri::command]
pub async fn accounts_start_oauth(
    app: AppHandle,
    state: State<'_, AppState>,
    email: String,
    proxy_node_id: Option<String>,
    open_browser: Option<bool>,
) -> Result<OauthStarted> {
    let (resolved_node_id, proxy_url) =
        resolve_login_proxy(&state, proxy_node_id, "发起 Cursor 授权")?;
    let session = Arc::new(OauthSession::start());
    let handle = session.handle();

    let opened_private = if open_browser.unwrap_or(true) {
        open_in_browser(&app, &handle.login_url)?
    } else {
        false
    };
    state
        .oauth
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(handle.uuid.clone(), session.clone());

    let accounts = state.accounts.clone();
    let gateway = state.gateway.clone();
    let db = state.db.clone();
    let emitter = app.clone();
    let uuid = handle.uuid.clone();

    tauri::async_runtime::spawn(async move {
        let http = accounts.http().clone();
        let result = session
            .poll_with_proxy(
                &http,
                aetherhub_accounts::DEFAULT_TIMEOUT,
                proxy_url.as_deref(),
                &|st: OauthState| {
                    let _ = emitter.emit(events::OAUTH_STATE, st);
                },
            )
            .await;

        // 无论成败都从进行中列表里摘掉，否则这张表只增不减。
        emitter
            .state::<crate::state::AppState>()
            .oauth
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&uuid);

        let log_email = (!email.trim().is_empty()).then_some(email.trim());
        match result {
            Ok(tokens) => match accounts
                .complete_oauth_with_proxy(&email, &tokens, proxy_url.as_deref())
                .await
            {
                Ok(account) => {
                    if resolved_node_id.is_some() {
                        let _ = gateway.apply_account_isolation(
                            "cursor",
                            account.id.as_str(),
                            &account.email,
                            resolved_node_id.as_deref(),
                            true,
                        );
                    }
                    activity::info(
                        &db,
                        "accounts",
                        Some(&account.email),
                        "已通过授权获取 token",
                    );
                    let _ = emitter.emit(
                        events::OAUTH_STATE,
                        OauthState::Succeeded {
                            uuid,
                            email: Some(account.email),
                        },
                    );
                }
                Err(err) => {
                    activity::error(
                        &db,
                        "accounts",
                        log_email,
                        format!("授权后落库失败：{}", err.message),
                    );
                    let _ = emitter.emit(
                        events::OAUTH_STATE,
                        OauthState::Failed {
                            uuid,
                            message: err.message,
                        },
                    );
                }
            },
            // 超时 / 取消的事件已经在 poll 里发过了，这里只补一条日志。
            Err(err) if err.code != ErrorCode::Cancelled => {
                activity::warn(
                    &db,
                    "accounts",
                    log_email,
                    format!("授权未完成：{}", err.message),
                );
            }
            Err(_) => {}
        }
    });

    Ok(OauthStarted {
        uuid: handle.uuid,
        login_url: handle.login_url,
        opened_private,
    })
}

#[tauri::command(async)]
pub fn accounts_cancel_oauth(state: State<'_, AppState>, uuid: String) -> Result<()> {
    if let Some(session) = state
        .oauth
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&uuid)
    {
        session.cancel();
    }
    Ok(())
}

/// 这个号在 Cursor 侧还有哪些活跃会话（IDE / 网页 / 移动端…）。
#[tauri::command]
pub async fn accounts_list_sessions(
    state: State<'_, AppState>,
    id: String,
) -> Result<Vec<ActiveSession>> {
    state.accounts.list_sessions(&AccountId::from_raw(id)).await
}

/// 踢掉其它活跃会话，尽量只留 Nexus 当前这把；保不住就全踢，可能要重新授权。
#[tauri::command]
pub async fn accounts_kick_sessions(state: State<'_, AppState>, id: String) -> Result<KickOutcome> {
    let id = AccountId::from_raw(id);
    let email = state.accounts.repo.get(&id)?.email;
    let outcome = state.accounts.kick_other_sessions(&id).await?;
    let note = if outcome.kept_current {
        format!("已踢掉 {} 个会话，保留当前", outcome.revoked)
    } else if outcome.refresh_alive {
        format!(
            "已踢掉 {} 个会话（未能识别当前会话，已全踢；refresh 仍可用）",
            outcome.revoked
        )
    } else {
        format!(
            "已踢掉 {} 个会话；refresh 失效，需要重新授权",
            outcome.revoked
        )
    };
    activity::info(&state.db, "accounts", Some(&email), note);
    Ok(outcome)
}

// ── 凭证 ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SecretKind {
    Refresh,
    /// 裸 access JWT。粘进来时接受 `user_xxx::<jwt>` 形态，落库前剥前缀（见 `put_access`）。
    Access,
    /// 当初导入的网站会话 JWT。转成桌面 session 后单独留着。
    Web,
    CursorPassword,
    EmailPassword,
    RecoveryEmail,
    /// 长期 `crsr_…` User API Key。
    ApiKey,
}

impl From<SecretKind> for AccountSecret {
    fn from(k: SecretKind) -> Self {
        match k {
            SecretKind::Refresh => AccountSecret::Refresh,
            SecretKind::Access => AccountSecret::Access,
            SecretKind::Web => AccountSecret::Web,
            SecretKind::CursorPassword => AccountSecret::CursorPassword,
            SecretKind::EmailPassword => AccountSecret::EmailPassword,
            SecretKind::RecoveryEmail => AccountSecret::RecoveryEmail,
            SecretKind::ApiKey => AccountSecret::ApiKey,
        }
    }
}

/// 显示一条凭证的明文。
///
/// **这是秘密唯一的 IPC 出口**（§4.3），所以它是显式动作、一次一条、并且记活动日志。
#[tauri::command(async)]
pub fn accounts_reveal_secret(
    state: State<'_, AppState>,
    id: String,
    kind: SecretKind,
) -> Result<String> {
    let id = AccountId::from_raw(id);
    let account = state.accounts.repo.get(&id)?;
    let secret = state.accounts.repo.require_secret(&id, kind.into())?;
    activity::warn(
        &state.db,
        "accounts",
        Some(&account.email),
        format!("已查看明文凭证（{:?}）", kind),
    );
    Ok(secret.expose().to_string())
}

/// 显示这个号的**会话 token**（`user_xxx::<access jwt>`，即 `WorkosCursorSessionToken` cookie 的值）。
///
/// 它是 access 的派生物：手上那把还有效就直接给，过期了拿 refresh 换一把新的（顺带把轮换后的
/// refresh 落库）；只有 session token 的号过期了就报错让人粘新的。和 `accounts_reveal_secret` 一样是显式动作、
/// 记活动日志——它能直接登进 cursor.com，泄露的后果和 refresh_token 一样重。
#[tauri::command(async)]
pub async fn accounts_reveal_session(state: State<'_, AppState>, id: String) -> Result<String> {
    let id = AccountId::from_raw(id);
    let account = state.accounts.repo.get(&id)?;
    let session = state.accounts.session(&id).await?;
    activity::warn(
        &state.db,
        "accounts",
        Some(&account.email),
        "已查看会话 token（user_id::access）",
    );
    Ok(session.session_token.expose().to_string())
}

/// 用这个号手上那把 access 铸一把长期 `crsr_` API Key 并落库。
///
/// **给只有一把 session token 的号保命。** 那批号没有 refresh、接不了验证码，授权链走不通；
/// access 的 `exp`（约 60 天）一到就彻底拿不回来了。`DashboardService/CreateUserApiKey`
/// 只认 `Bearer access_token`，趁 access 还活着铸一把 `crsr_`，这个号的额度就不再挂在
/// 那把会死的 token 上：查用量、进网关、走 CRSR 通道都能接着用。
///
/// 铸出来的 key **仍然切不回 Cursor 登录**（兑出来的是 `api_key_token`）。记活动日志。
#[tauri::command(async)]
pub async fn accounts_mint_api_key(
    state: State<'_, AppState>,
    id: String,
) -> Result<MintedApiKeyInfo> {
    let id = AccountId::from_raw(id);
    let account = state.accounts.repo.get(&id)?;
    let minted = state.accounts.mint_api_key(&id).await?;
    activity::info(
        &state.db,
        "accounts",
        Some(&account.email),
        format!("已铸一把 crsr_ API Key（{}）", minted.masked),
    );
    Ok(minted)
}

/// 改一条凭证：线下改过密码、手上换了一份 refresh_token，都从这里落库。
///
/// `value` 为空即**清除**这一条。这里之所以敢把「空」当清除，是因为它来自用户在界面上
/// 的一次明确编辑；仓库层的 `put_secret` 反过来把空当「没提供」——那是给批量导入用的，
/// 一份清单少给一个字段不该把本地的抹了（见 `put_secret` 的注释）。两种语义都需要，
/// 区别在于调用方知不知道自己在说「清掉它」。
///
/// 改完不自动去验证：验密码要走一次真登录，那是「授权」按钮的事。
#[tauri::command(async)]
pub fn accounts_set_secret(
    state: State<'_, AppState>,
    id: String,
    kind: SecretKind,
    value: Option<String>,
) -> Result<Account> {
    let id = AccountId::from_raw(id);
    let account = state.accounts.repo.get(&id)?;
    let trimmed = value.as_deref().map(str::trim).unwrap_or("");

    if trimmed.is_empty() {
        state.accounts.repo.clear_secret(&id, kind.into())?;
        activity::warn(
            &state.db,
            "accounts",
            Some(&account.email),
            format!("已清除凭证（{:?}）", kind),
        );
    } else {
        match kind {
            // access / web 都要过一遍形状检查并剥掉 `user_xxx::` 前缀，不能原样塞进去。
            SecretKind::Access => state.accounts.repo.put_access(&id, trimmed)?,
            SecretKind::Web => state.accounts.repo.put_web(&id, trimmed)?,
            _ => state
                .accounts
                .repo
                .put_secret(&id, kind.into(), Some(trimmed))?,
        }
        activity::info(
            &state.db,
            "accounts",
            Some(&account.email),
            format!("已更新凭证（{:?}）", kind),
        );
    }
    state.accounts.repo.get(&id)
}

// ── 跨模块的那一次显式拷贝 ───────────────────────────────────────────────────

/// 「加入切号本」。
///
/// **这是 `aetherhub-accounts` 与 `aetherhub-switcher` 之间唯一的数据通路**（ARCHITECTURE R1）。
/// 两个 crate 互不依赖，拷贝发生在这里、由用户点击触发、一次一个号。
///
/// 收三类号：有 refresh 的、有一把活着的**桌面 session** JWT 的、以及只有一把活着的**网站 web**
/// token 的——最后这类会先在后台转成 session（见下）。
///
/// - 有 refresh：切号那步用 refresh 换一把新鲜 session 再写。
/// - session 型仅会话号：把同一把 JWT 写进 `accessToken` / `refreshToken` 两格。这不是占位——
///   Cursor 自己续期成功后就是这么写盘的（`storeAccessRefreshToken(t, t)`），`/oauth/token` 也接受
///   session JWT 当 `refresh_token`（2026-09-16 实测：200、不 rotate、旧的照活）。
/// - web 型仅会话号：**绝不能直接写**——写进去 Cursor 一续期就 `shouldLogout` 把号踢掉。先用它还活着的
///   网站会话走一次官方 `loginDeepControl` 换出桌面 session + refresh（`convert_web_to_session`，
///   无密码、无验证码、不掉原会话），号升级成有 refresh 的长期号，再照常切。
#[tauri::command]
pub async fn accounts_add_to_switch_book(
    state: State<'_, AppState>,
    id: String,
) -> Result<SwitchProfile> {
    let id = AccountId::from_raw(id);
    let mut account = state.accounts.repo.get(&id)?;

    // web-only 号：先转换。转换成功后它就有 refresh 了，走下面正常那条路。
    if account.web_session_only() {
        activity::info(
            &state.db,
            "accounts",
            Some(&account.email),
            "切号前把 web token 转成桌面 session（loginDeepControl）",
        );
        account = state.accounts.convert_web_to_session(&id).await?;
    }

    if !account.can_write_cursor_login() {
        return Err(AppError::new(
            ErrorCode::ProfileIncomplete,
            format!("{} 不能写进 Cursor 的登录态。", account.email),
        )
        .with_hint(if account.session_only() {
            "这个号的 session token 已经过期，写进去 Cursor 只会显示掉登录。到凭证页粘一份新的，\
             或用密码授权一次拿到 refresh_token。"
        } else {
            "切号要一把活着的会话：粘一份 session token，或授权一次拿到 refresh_token。"
        }));
    }

    // 有 refresh 的号强制换一把足寿的 access 再写进 Cursor：复用的可能只剩一分钟寿命，
    // Cursor 一启动就得先去续期，而那正是用户在切号的当口。session 型仅会话号换不出新的，
    // `session()` 会复用手上那把（`can_write_cursor_login` 已保证它还活着且是 session 型）。
    let session = if account.has_refresh {
        state.accounts.fresh_session(&id).await?
    } else {
        state.accounts.session(&id).await?
    };
    // refresh 那一格：有真 refresh 就写它；没有就写同一把 JWT——与 Cursor 续期后的盘上稳态一致。
    let refresh = match state.accounts.repo.secret(&id, AccountSecret::Refresh)? {
        Some(r) => r,
        None => session.access_token.clone(),
    };

    let mut bundle = AuthBundle::new();
    bundle.insert("cursorAuth/cachedEmail", &account.email);
    bundle.insert("cursorAuth/accessToken", session.access_token.expose());
    bundle.insert("cursorAuth/refreshToken", refresh.expose());
    bundle.insert("cursorAuth/cachedUserId", &session.user_id);
    // 订阅档只影响 Cursor 界面上的显示，有就带上。
    if let Some(plan) = account.membership.as_deref() {
        bundle.insert("cursorAuth/stripeMembershipType", plan);
    }
    if let Some(t) = account.signup_type.as_deref() {
        bundle.insert("cursorAuth/cachedSignUpType", t);
    }

    state.switcher.adopt(&bundle, account.note.as_deref())
}

fn validate_incognito_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let parsed = tauri::Url::parse(trimmed)
        .map_err(|_| AppError::invalid("只允许在无痕窗口打开合法的 https 或本机链接。"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(AppError::invalid(
            "只允许在无痕窗口打开不含认证凭据的 https 或本机链接。",
        ));
    }
    let allowed = match parsed.scheme() {
        "https" => parsed.host_str().is_some(),
        "http" => matches!(
            parsed.host_str(),
            Some("localhost") | Some("127.0.0.1") | Some("[::1]")
        ),
        _ => false,
    };
    if !allowed {
        return Err(AppError::invalid("只允许在无痕窗口打开 https 或本机链接。"));
    }
    Ok(parsed.into())
}

/// 用系统无痕 / 隐私浏览器窗口打开指定链接（防浏览器旧 Cookie 串号）。
#[tauri::command(async)]
pub fn accounts_open_url_incognito(app: AppHandle, url: String) -> Result<bool> {
    let validated = validate_incognito_url(&url)?;
    open_in_browser(&app, &validated)
}

/// 独立配置多开：为该账号生成专属 `--user-data-dir` 与固定机器码，并共享主扩展目录，
/// 在不关闭当前主窗口的前提下直接拉起第二个 Grok Build / Cursor 窗口。
#[tauri::command]
pub async fn accounts_launch_isolated(
    state: State<'_, AppState>,
    id: String,
) -> Result<aetherhub_cursor::IsolatedProfileLaunch> {
    let id = AccountId::from_raw(id);
    let account = state.accounts.repo.get(&id)?;
    if !account.can_write_cursor_login() {
        let err = AppError::new(
            ErrorCode::ProfileIncomplete,
            format!("{} 不能直接用于独立窗口多开。", account.email),
        );
        return Err(if account.web_session_only() {
            err.with_hint(
                "这是网站会话（type=web）。请先点击「转成桌面会话」或重新授权获取桌面凭证。",
            )
        } else {
            err.with_hint("需要 refresh token 或未过期的桌面 session（type=session）。")
        });
    }

    let session = state.accounts.session(&id).await?;
    let refresh = match state.accounts.repo.secret(&id, AccountSecret::Refresh)? {
        Some(r) => r,
        None => session.access_token.clone(),
    };

    let mut bundle = AuthBundle::new();
    bundle.insert("cursorAuth/cachedEmail", &account.email);
    bundle.insert("cursorAuth/accessToken", session.access_token.expose());
    bundle.insert("cursorAuth/refreshToken", refresh.expose());
    bundle.insert("cursorAuth/cachedUserId", &session.user_id);
    if let Some(plan) = account.membership.as_deref() {
        bundle.insert("cursorAuth/stripeMembershipType", plan);
    }
    if let Some(t) = account.signup_type.as_deref() {
        bundle.insert("cursorAuth/cachedSignUpType", t);
    }

    let safe_id: String = id
        .as_str()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    let folder = if safe_id.is_empty() {
        "default".to_string()
    } else {
        safe_id
    };
    let profile_dir = state.home_dir.join(".roviix").join("profiles").join(folder);
    let ext_dir = state.home_dir.join(".cursor").join("extensions");
    let app_dir = state.switcher.cursor().paths.app.clone();
    let main_settings = state
        .switcher
        .cursor()
        .paths
        .user_dir
        .join("User/settings.json");

    let launch = crate::commands::switcher::run_blocking(move || {
        aetherhub_cursor::launch_isolated_profile(
            app_dir.as_deref(),
            &profile_dir,
            Some(&ext_dir),
            Some(&main_settings),
            &bundle,
        )
    })
    .await?;

    activity::info(
        &state.db,
        "accounts",
        Some(&account.email),
        format!(
            "已用独立配置窗口打开（机器码 {}，扩展{}）",
            launch.machine_short,
            if launch.extensions_shared {
                "已共享"
            } else {
                "独立"
            }
        ),
    );
    Ok(launch)
}

/// 切换前快速在线探活结果。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountHealthProbe {
    pub ok: bool,
    pub email: String,
    pub membership: Option<String>,
    pub subscription_status: Option<String>,
    pub auto_percent_used: Option<f64>,
    pub api_percent_used: Option<f64>,
    pub warning: Option<String>,
}

/// 切换前快速探活：刷新一次实时用量与订阅状态，提前暴露 401/失效、欠费（past_due）或额度打满。
#[tauri::command]
pub async fn accounts_probe_health(
    state: State<'_, AppState>,
    id: String,
) -> Result<AccountHealthProbe> {
    let aid = AccountId::from_raw(id);
    let account = state.accounts.repo.get(&aid)?;
    match state.accounts.refresh_usage(&aid, None).await {
        Ok(usage) => {
            let sub = usage.subscription_status.clone();
            let warning = match sub.as_deref() {
                Some("past_due") | Some("unpaid") => {
                    Some("该账号存在未支付账单（past_due），切入后请求可能被 Cursor 拦截。".into())
                }
                Some("canceled") => Some("该账号订阅已取消，仅剩基础或免费额度。".into()),
                _ => {
                    let auto_full = usage.auto_percent_used.is_some_and(|v| v >= 99.5);
                    let api_full = usage.api_percent_used.is_some_and(|v| v >= 99.5);
                    if auto_full && api_full {
                        Some("Auto 与 API 额度均已打满（100%）。".into())
                    } else if api_full {
                        Some("API 额度已打满（100%），高级模型可能无法使用。".into())
                    } else {
                        None
                    }
                }
            };
            Ok(AccountHealthProbe {
                ok: warning.is_none(),
                email: usage.email.unwrap_or(account.email),
                membership: usage.plan.or(account.membership),
                subscription_status: sub,
                auto_percent_used: usage.auto_percent_used,
                api_percent_used: usage.api_percent_used,
                warning,
            })
        }
        Err(err) => Ok(AccountHealthProbe {
            ok: false,
            email: account.email,
            membership: account.membership,
            subscription_status: None,
            auto_percent_used: None,
            api_percent_used: None,
            warning: Some(err.message),
        }),
    }
}

/// 用系统浏览器打开。优先隐私 / 无痕窗口，避免默认配置文件里已登录的 Cursor / X（SpaceXSI）账号自动串号。
///
/// **不在应用内 WebView 打开任何远程页面**（§4.4）。找不到支持无痕参数的浏览器时回落到默认浏览器，并返回 `Ok(false)`。
pub(crate) fn open_in_browser(app: &AppHandle, url: &str) -> Result<bool> {
    if open_in_private_browser(url).is_ok() {
        return Ok(true);
    }
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(url, None::<&str>)
        .map(|()| false)
        .map_err(|err| {
            AppError::internal(format!("打不开系统浏览器：{err}"))
                .with_hint("手动复制链接到浏览器里打开也可以。")
        })
}

/// 尽量开一个干净的隐私窗口。Chrome / Brave / Edge / Chromium；Safari 的私人浏览没法可靠地从外部拉起。
fn open_in_private_browser(url: &str) -> std::io::Result<()> {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    // Linux 那一支靠 `which_bin` 找二进制，用不到它。
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn exists(p: &Path) -> bool {
        p.is_file() || p.is_dir()
    }

    fn spawn(bin: &Path, args: &[&str]) -> std::io::Result<()> {
        Command::new(bin).args(args).spawn().map(|_| ())
    }

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        let candidates = [
            ("Google Chrome.app", "Google Chrome", "--incognito"),
            ("Brave Browser.app", "Brave Browser", "--incognito"),
            ("Microsoft Edge.app", "Microsoft Edge", "--inprivate"),
            ("Chromium.app", "Chromium", "--incognito"),
        ];
        for (bundle, exe, private_flag) in candidates {
            for app in [
                PathBuf::from("/Applications").join(bundle),
                home.join("Applications").join(bundle),
            ] {
                let bin = app.join("Contents/MacOS").join(exe);
                if exists(&bin) {
                    // 直接起二进制，浏览器已在跑时隐私窗口参数才会生效。
                    return spawn(&bin, &[private_flag, "--new-window", url]);
                }
                if exists(&app) {
                    return Command::new("open")
                        .args([
                            "-na",
                            app.to_str().unwrap_or(""),
                            "--args",
                            private_flag,
                            "--new-window",
                            url,
                        ])
                        .spawn()
                        .map(|_| ());
                }
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no private-capable browser",
        ))
    }

    #[cfg(target_os = "windows")]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_default();
        let program = std::env::var_os("PROGRAMFILES")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        let program_x86 = std::env::var_os("PROGRAMFILES(X86)")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files (x86)"));

        let incognito_bins = [
            local.join(r"Google\Chrome\Application\chrome.exe"),
            program.join(r"Google\Chrome\Application\chrome.exe"),
            program_x86.join(r"Google\Chrome\Application\chrome.exe"),
            local.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
            program.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
            program_x86.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
        ];
        for bin in &incognito_bins {
            if exists(bin) {
                return spawn(bin, &["--incognito", "--new-window", url]);
            }
        }
        let edge = [
            local.join(r"Microsoft\Edge\Application\msedge.exe"),
            program_x86.join(r"Microsoft\Edge\Application\msedge.exe"),
            program.join(r"Microsoft\Edge\Application\msedge.exe"),
        ];
        for bin in &edge {
            if exists(bin) {
                return spawn(bin, &["--inprivate", "--new-window", url]);
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no private-capable browser",
        ))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        fn which_bin(name: &str) -> std::io::Result<PathBuf> {
            let out = Command::new("which").arg(name).output()?;
            if !out.status.success() {
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, name));
            }
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if p.is_empty() {
                return Err(std::io::Error::new(std::io::ErrorKind::NotFound, name));
            }
            Ok(PathBuf::from(p))
        }

        let bins = [
            "google-chrome",
            "google-chrome-stable",
            "brave-browser",
            "brave",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
            "microsoft-edge-stable",
        ];
        for name in bins {
            if let Ok(path) = which_bin(name) {
                let private = if name.contains("edge") {
                    "--inprivate"
                } else {
                    "--incognito"
                };
                return spawn(&path, &[private, "--new-window", url]);
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no private-capable browser",
        ))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", unix)))]
    {
        let _ = url;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "private browser not supported",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_incognito_url_rejects_host_spoofing_and_userinfo() {
        assert!(validate_incognito_url("https://cursor.com/dashboard").is_ok());
        assert!(validate_incognito_url("http://localhost:1455/callback?code=1").is_ok());
        assert!(validate_incognito_url("http://127.0.0.1:8080/auth").is_ok());
        assert!(validate_incognito_url("http://[::1]:8080/auth").is_ok());

        assert!(validate_incognito_url("http://localhost.evil.com/phish").is_err());
        assert!(validate_incognito_url("http://127.0.0.1.evil.com/phish").is_err());
        assert!(validate_incognito_url("http://127.0.0.1@evil.com/phish").is_err());
        assert!(validate_incognito_url("http://localhost@evil.com/phish").is_err());
        assert!(validate_incognito_url("https://user:pass@cursor.com/").is_err());
        assert!(validate_incognito_url("http://example.com/").is_err());
        assert!(validate_incognito_url("javascript:alert(1)").is_err());
    }
}
