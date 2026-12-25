//! 应用级命令：自检、设置、活动日志。

use crate::state::AppState;
use aetherhub_core::{AppError, ErrorCode, Result};
use aetherhub_cursor::{is_cursor_install, normalize_app_dir, Cursor, SchemaCheck};
use aetherhub_store::{activity, settings};
use serde::Serialize;
use tauri::{AppHandle, State};

/// 启动后第一屏要知道的一切。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppStatus {
    pub version: String,
    /// Cursor 的自检结果。不通过时切号降级为只读（§5.2）。
    pub cursor: SchemaCheck,
    pub cursor_user_dir: String,
    /// **生效的**安装目录。探不到、或者用户填的那个里面没有 Cursor，都是 `None`
    /// —— 只影响启动 Cursor 和 Sand，不影响读写登录态。
    pub cursor_app_dir: Option<String>,
    /// 用户在设置里填的安装目录**原文**。和上面那个分开给：填了却没生效时，
    /// 界面要能说「这个目录里没有 Cursor」而不是含糊的「未检测到」，
    /// 而输入框里还得留着用户填的那行字，不能因为没认出来就抹掉。
    pub cursor_app_dir_setting: String,
    pub cursor_version: Option<String>,
    /// 切号时是否连机器码一起切。
    pub switch_machine_ids: bool,
    pub backup_keep: u32,
}

// 要读 state.vscdb、storage.json、product.json —— 别在主线程上做。
#[tauri::command(async)]
pub fn app_status(state: State<'_, AppState>) -> Result<AppStatus> {
    let paths = &state.switcher.cursor().paths;
    Ok(AppStatus {
        version: env!("CARGO_PKG_VERSION").to_string(),
        cursor: state.switcher.cursor().check(),
        cursor_user_dir: paths.user_dir.display().to_string(),
        cursor_app_dir: paths.app.as_ref().map(|p| p.display().to_string()),
        cursor_app_dir_setting: settings::get_raw(&state.db, settings::CURSOR_APP_DIR)?
            .unwrap_or_default(),
        cursor_version: paths.version(),
        switch_machine_ids: settings::get_or(&state.db, settings::SWITCH_MACHINE_IDS, false),
        backup_keep: settings::get_or(
            &state.db,
            settings::BACKUP_KEEP,
            aetherhub_switcher::DEFAULT_KEEP,
        ),
    })
}

#[tauri::command(async)]
pub fn app_activity(
    state: State<'_, AppState>,
    limit: Option<u32>,
) -> Result<Vec<activity::Entry>> {
    activity::recent(&state.db, limit.unwrap_or(100).min(500))
}

/// 设置页能改的东西。每一项都能单独改，`None` = 不动。
///
/// 改 Cursor 目录会立刻换上：切号、Sand、CRSR、网关一起指到新路径，不用重启客户端。
/// 切号或补丁正在跑时会拒绝，目录也不会落库。
#[tauri::command(async)]
pub fn app_update_settings(
    state: State<'_, AppState>,
    switch_machine_ids: Option<bool>,
    backup_keep: Option<u32>,
    cursor_user_dir: Option<String>,
    cursor_app_dir: Option<String>,
) -> Result<AppStatus> {
    if let Some(v) = switch_machine_ids {
        settings::set(&state.db, settings::SWITCH_MACHINE_IDS, &v)?;
    }
    if let Some(v) = backup_keep {
        settings::set(&state.db, settings::BACKUP_KEEP, &v.clamp(1, 200))?;
    }
    if cursor_user_dir.is_some() || cursor_app_dir.is_some() {
        let mut user = settings::get_raw(&state.db, settings::CURSOR_USER_DIR)?.unwrap_or_default();
        let mut app = settings::get_raw(&state.db, settings::CURSOR_APP_DIR)?.unwrap_or_default();
        if let Some(v) = cursor_user_dir {
            user = persist_user_dir(&v);
        }
        if let Some(v) = cursor_app_dir {
            app = persist_app_dir(&v);
        }
        let cursor = AppState::assemble_cursor(
            if user.is_empty() {
                None
            } else {
                Some(user.as_str())
            },
            if app.is_empty() {
                None
            } else {
                Some(app.as_str())
            },
        )?;
        state.retarget_cursor(cursor)?;
        settings::set_raw(&state.db, settings::CURSOR_USER_DIR, &user)?;
        settings::set_raw(&state.db, settings::CURSOR_APP_DIR, &app)?;
        activity::info(&state.db, "app", None, "已更新 Cursor 目录");
    }
    app_status(state)
}

/// 系统文件夹选择器。必须在主线程上弹，否则 macOS 上对话框出不来。
#[tauri::command]
pub async fn app_pick_dir(app: AppHandle) -> Result<Option<String>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let picked = rfd::FileDialog::new()
            .set_title("选择目录")
            .pick_folder()
            .map(|p| p.display().to_string());
        let _ = tx.send(picked);
    })
    .map_err(|err| AppError::new(ErrorCode::Internal, format!("打不开文件夹选择器：{err}")))?;
    rx.await
        .map_err(|_| AppError::new(ErrorCode::Internal, "文件夹选择器没有返回。"))
}

const RELEASE_MANIFEST_URL: &str =
    "https://github.com/csmar432/aetherhub/releases/latest/download/release.json";
const GITHUB_LATEST_API_URL: &str =
    "https://api.github.com/repos/csmar432/aetherhub/releases/latest";
const GITHUB_LATEST_PAGE_URL: &str = "https://github.com/csmar432/aetherhub/releases/latest";
const RELEASE_TAG_URL_PREFIX: &str = "https://github.com/csmar432/aetherhub/releases/tag/v";
const RELEASE_NOTES_MAX_CHARS: usize = 1200;

/// GitHub Release 兜底更新检查结果（当 Tauri 签名 updater 不可用或密钥未对齐时仍能提示更新）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LatestReleaseInfo {
    pub version: String,
    pub url: String,
    pub notes: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct ReleaseManifestJson {
    version: String,
    #[serde(default)]
    notes: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct GithubReleaseApiJson {
    tag_name: String,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    body: Option<String>,
}

/// 从 `csmar432/aetherhub` 的 GitHub Releases 查询最新版本号（按网关代理 → 实时系统代理 → 直连依次探测；
/// 优先读 `release.json`，其次 GitHub Releases API，最后 `HEAD` 重定向兜底，不依赖签名密钥）。
/// 仅当远端版本严格高于当前 `CARGO_PKG_VERSION` 时返回 `Some`；全部线路均失败时返回 `Err`。
#[tauri::command]
pub async fn app_check_latest_release(
    state: State<'_, AppState>,
) -> Result<Option<LatestReleaseInfo>> {
    let current = env!("CARGO_PKG_VERSION");

    let mut transports: Vec<Option<String>> = Vec::with_capacity(3);
    if let Some(gw_proxy) = state
        .gateway
        .settings()
        .proxy_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        transports.push(Some(gw_proxy));
    }
    if let Some(os_proxy) = crate::detect_os_proxy()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        let dup = transports
            .iter()
            .flatten()
            .any(|existing| existing.eq_ignore_ascii_case(&os_proxy));
        if !dup {
            transports.push(Some(os_proxy));
        }
    }
    // 兜底直连（显式关闭环境代理，防止旧系统代理残留阻断直连）
    transports.push(None);

    let mut errors: Vec<String> = Vec::new();
    for proxy_opt in transports {
        let label = if proxy_opt.is_some() {
            "代理"
        } else {
            "直连"
        };
        let client = match build_update_client(current, proxy_opt.as_deref()) {
            Ok(c) => c,
            Err(err) => {
                errors.push(format!("{label}初始化失败：{err}"));
                continue;
            }
        };
        match fetch_latest_release_with_client(&client, current).await {
            Ok(info) => {
                if is_newer_semver(&info.version, current) {
                    return Ok(Some(info));
                }
                return Ok(None);
            }
            Err(err) => {
                tracing::debug!(transport = label, error = %err, "更新检查线路失败，尝试下一线路");
                errors.push(format!("{label}：{err}"));
            }
        }
    }

    let summary = errors
        .last()
        .cloned()
        .unwrap_or_else(|| "所有网络线路均不可达".to_string());
    tracing::warn!(errors = ?errors, "检查 GitHub 最新版本失败");
    Err(AppError::network(format!(
        "检查更新失败：无法连接 GitHub Releases（{summary}）。"
    ))
    .with_hint("请检查网络连接，或在「网关设置」中配置可用出站代理后重试。"))
}

fn build_update_client(
    current_version: &str,
    proxy_url: Option<&str>,
) -> std::result::Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .user_agent(format!("AetherHub/{current_version}"))
        .no_proxy();
    if let Some(url) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        let proxy = reqwest::Proxy::all(url).map_err(|e| format!("代理地址无效：{e}"))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))
}

async fn fetch_latest_release_with_client(
    client: &reqwest::Client,
    current: &str,
) -> std::result::Result<LatestReleaseInfo, String> {
    let mut last_err: Option<String> = None;

    // 1. 优先读 Release 资产里的 `release.json`（不消耗 GitHub API 匿名配额，且自带发布说明）。
    match client.get(RELEASE_MANIFEST_URL).send().await {
        Ok(resp) => {
            if resp.status().is_success() {
                if let Ok(body) = resp.text().await {
                    if let Some(mut info) = parse_release_manifest(&body) {
                        // 若 release.json 未携带 notes 且确有新版本，尽力向 GitHub API 补一次摘要（遇限流静默跳过）。
                        if info.notes.is_none() && is_newer_semver(&info.version, current) {
                            if let Ok(Some(api_info)) = fetch_github_release_api(client).await {
                                if api_info.version == info.version {
                                    info.notes = api_info.notes;
                                }
                            }
                        }
                        return Ok(info);
                    }
                }
            } else {
                last_err = Some(format!("release.json HTTP {}", resp.status().as_u16()));
            }
        }
        Err(err) => {
            if err.is_connect() {
                return Err(format!("连接失败：{err}"));
            }
            last_err = Some(format!("release.json 请求失败：{err}"));
        }
    }

    // 2. 次选 GitHub Releases API（可拿到真实 release body 摘要；403/429 限流时无损降级到 HEAD 重定向）。
    match fetch_github_release_api(client).await {
        Ok(Some(info)) => return Ok(info),
        Ok(None) => {}
        Err(err) => {
            if err.is_connect {
                return Err(err.message);
            }
            last_err = Some(err.message);
        }
    }

    // 3. 兜底 `HEAD /releases/latest` 重定向（仅拿响应头与跳转 tag，不下载整页 HTML，不受 API 限流影响）。
    match client.head(GITHUB_LATEST_PAGE_URL).send().await {
        Ok(resp) => {
            let status = resp.status();
            let loc_tag = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(extract_tag_from_release_url);
            let final_tag = extract_tag_from_release_url(resp.url().as_str());
            if let Some(version) = loc_tag.or(final_tag) {
                return Ok(LatestReleaseInfo {
                    url: format!("{RELEASE_TAG_URL_PREFIX}{version}"),
                    version,
                    notes: None,
                });
            }
            Err(last_err
                .unwrap_or_else(|| format!("HEAD /releases/latest 返回 HTTP {}", status.as_u16())))
        }
        Err(err) => Err(format!("HEAD /releases/latest 请求失败：{err}")),
    }
}

struct ApiFetchErr {
    message: String,
    is_connect: bool,
}

async fn fetch_github_release_api(
    client: &reqwest::Client,
) -> std::result::Result<Option<LatestReleaseInfo>, ApiFetchErr> {
    let resp = client
        .get(GITHUB_LATEST_API_URL)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| ApiFetchErr {
            is_connect: e.is_connect(),
            message: format!("GitHub API 请求失败：{e}"),
        })?;
    let status = resp.status();
    if status == reqwest::StatusCode::FORBIDDEN
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || status == reqwest::StatusCode::NOT_FOUND
    {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(ApiFetchErr {
            is_connect: false,
            message: format!("GitHub API HTTP {}", status.as_u16()),
        });
    }
    let body = resp.text().await.map_err(|e| ApiFetchErr {
        is_connect: false,
        message: format!("读取 GitHub API 响应失败：{e}"),
    })?;
    Ok(parse_github_release_api(&body))
}

fn summarize_release_notes(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace("\r\n", "\n");
    let mut lines: Vec<&str> = Vec::new();
    let mut blank_run = 0usize;
    for line in normalized.lines() {
        let l = line.trim_end();
        if l.is_empty() {
            blank_run += 1;
            if blank_run <= 1 {
                lines.push("");
            }
        } else {
            blank_run = 0;
            lines.push(l);
        }
    }
    let joined = lines.join("\n").trim().to_string();
    if joined.is_empty() {
        return None;
    }
    if joined.chars().count() <= RELEASE_NOTES_MAX_CHARS {
        return Some(joined);
    }
    let truncated: String = joined.chars().take(RELEASE_NOTES_MAX_CHARS).collect();
    Some(format!("{}…", truncated.trim_end()))
}

fn sanitize_release_tag(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_start_matches(['v', 'V'])
        .trim_end_matches('/');
    parse_semver(trimmed)?;
    Some(trimmed.to_string())
}

fn extract_tag_from_release_url(raw_url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(raw_url).ok()?;
    let mut segments = parsed.path_segments()?;
    while let Some(seg) = segments.next() {
        if seg == "tag" {
            let tag_seg = segments.next()?;
            return sanitize_release_tag(tag_seg);
        }
    }
    None
}

fn parse_release_manifest(body: &str) -> Option<LatestReleaseInfo> {
    let manifest: ReleaseManifestJson = serde_json::from_str(body).ok()?;
    let version = sanitize_release_tag(&manifest.version)?;
    Some(LatestReleaseInfo {
        url: format!("{RELEASE_TAG_URL_PREFIX}{version}"),
        version,
        notes: summarize_release_notes(manifest.notes.as_deref()),
    })
}

fn parse_github_release_api(body: &str) -> Option<LatestReleaseInfo> {
    let api: GithubReleaseApiJson = serde_json::from_str(body).ok()?;
    let version = sanitize_release_tag(&api.tag_name)?;
    let url = api
        .html_url
        .as_deref()
        .map(str::trim)
        .filter(|u| u.starts_with("https://"))
        .map(str::to_string)
        .unwrap_or_else(|| format!("{RELEASE_TAG_URL_PREFIX}{version}"));
    Some(LatestReleaseInfo {
        version,
        url,
        notes: summarize_release_notes(api.body.as_deref()),
    })
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedSemver<'a> {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<&'a str>,
}

fn parse_semver(raw: &str) -> Option<ParsedSemver<'_>> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let without_build = trimmed.split('+').next()?;
    let (core, prerelease) = match without_build.split_once('-') {
        Some((c, pre)) if !pre.is_empty() => (c, Some(pre)),
        Some(_) => return None,
        None => (without_build, None),
    };
    let mut it = core.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    let patch = it.next()?.parse().ok()?;
    if it.next().is_some() {
        return None;
    }
    Some(ParsedSemver {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn cmp_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let mut ia = a.split('.');
    let mut ib = b.split('.');
    loop {
        match (ia.next(), ib.next()) {
            (Some(sa), Some(sb)) => {
                let ord = match (sa.parse::<u64>(), sb.parse::<u64>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => sa.cmp(sb),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return Ordering::Equal,
        }
    }
}

fn is_newer_semver(remote: &str, current: &str) -> bool {
    let (Some(r), Some(c)) = (parse_semver(remote), parse_semver(current)) else {
        return false;
    };
    let r_core = (r.major, r.minor, r.patch);
    let c_core = (c.major, c.minor, c.patch);
    if r_core != c_core {
        return r_core > c_core;
    }
    match (r.prerelease, c.prerelease) {
        (None, Some(_)) => true,
        (Some(_), None) | (None, None) => false,
        (Some(rp), Some(cp)) => cmp_prerelease(rp, cp) == std::cmp::Ordering::Greater,
    }
}

fn persist_user_dir(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        String::new()
    } else {
        Cursor::at(t).paths.user_dir.display().to_string()
    }
}

fn persist_app_dir(raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return String::new();
    }
    let norm = normalize_app_dir(t);
    if is_cursor_install(&norm) {
        norm.display().to_string()
    } else {
        t.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_newer_semver_handles_prereleases_and_builds() {
        assert!(is_newer_semver("0.12.2", "0.12.1"));
        assert!(is_newer_semver("v0.13.0", "0.12.1"));
        assert!(!is_newer_semver("0.12.1", "0.12.1"));
        assert!(!is_newer_semver("0.12.0", "0.12.1"));

        // 稳定版严格高于同主次补丁号的预发布版
        assert!(is_newer_semver("0.12.1", "0.12.1-beta.1"));
        assert!(!is_newer_semver("0.12.1-rc.1", "0.12.1"));
        assert!(is_newer_semver("0.12.1-beta.10", "0.12.1-beta.2"));
        assert!(!is_newer_semver("0.12.1-beta.2", "0.12.1-beta.10"));
        assert!(is_newer_semver("0.12.1-rc.1", "0.12.1-beta.9"));
        assert!(!is_newer_semver("0.12.1+build.2", "0.12.1+build.1"));
        assert!(!is_newer_semver("invalid", "0.12.1"));
        assert!(!is_newer_semver("0.12.1-", "0.12.1"));
    }

    #[test]
    fn extract_tag_from_release_url_strips_query_fragment_and_trailing_slash() {
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/csmar432/aetherhub/releases/tag/v0.12.2"
            )
            .as_deref(),
            Some("0.12.2")
        );
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/csmar432/aetherhub/releases/tag/v0.12.2/?ref=nav#top"
            )
            .as_deref(),
            Some("0.12.2")
        );
        assert_eq!(
            extract_tag_from_release_url(
                "https://github.com/csmar432/aetherhub/releases/tag/v0.13.0-rc.1?foo=1"
            )
            .as_deref(),
            Some("0.13.0-rc.1")
        );
        assert_eq!(
            extract_tag_from_release_url("https://github.com/csmar432/aetherhub/releases/latest"),
            None
        );
    }

    #[test]
    fn parse_release_manifest_and_github_api_extract_notes() {
        let manifest = r#"{
            "schemaVersion": 1,
            "version": "0.12.2",
            "notes": "修复更新检查代理回退\r\n\r\n\r\n新增发布说明摘要"
        }"#;
        let info = parse_release_manifest(manifest).expect("manifest");
        assert_eq!(info.version, "0.12.2");
        assert_eq!(
            info.url,
            "https://github.com/csmar432/aetherhub/releases/tag/v0.12.2"
        );
        assert_eq!(
            info.notes.as_deref(),
            Some("修复更新检查代理回退\n\n新增发布说明摘要")
        );

        let api = r#"{
            "tag_name": "v0.12.3",
            "html_url": "https://github.com/csmar432/aetherhub/releases/tag/v0.12.3",
            "body": "  ### 更新内容\n- 增强稳定性  "
        }"#;
        let api_info = parse_github_release_api(api).expect("api");
        assert_eq!(api_info.version, "0.12.3");
        assert_eq!(
            api_info.url,
            "https://github.com/csmar432/aetherhub/releases/tag/v0.12.3"
        );
        assert_eq!(
            api_info.notes.as_deref(),
            Some("### 更新内容\n- 增强稳定性")
        );
    }
}
