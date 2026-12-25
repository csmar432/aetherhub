//! 本机已登录桌面端 / CLI 一键收割雷达。
//!
//! 只读探测本机已安装并登录的 AI 客户端（豆包 / 腾讯 WorkBuddy / 商汤小浣熊 / 科大讯飞 Loomy /
//! 微服 QuWork / 字节 Trae 国际+国内 / 美团 CatPaw / Kimi Code CLI / Amazon Quick / 华为云 CodeArts /
//! 通义 Qwen Code CLI / 心流 iFlow CLI / 阿里云百炼 Coding Plan / OpenCode Zen），
//! 供账号页顶栏「本机收割雷达」一次性展示探测结果并支持单选或批量一键同步进对应号池。

use aetherhub_core::{AppError, Result};
use aetherhub_store::key_providers::{self, ApiFormat, KeyProvider};
use aetherhub_store::{Db, SecretStore};
use serde::Serialize;

use super::{
    amazon_quick, bailian_coding, catpaw, codearts, doubao, iflow, kimicode, loomy, opencode_zen,
    quwork, qwen_code, raccoon, trae, workbuddy,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalClientRadarItem {
    /// 对应内置号池平台 ID（`doubao` / `workbuddy` / `loomy` / `quwork` / `raccoon` / `kimicode` / `codearts` / `trae` / `catpaw` / `amazon-quick`）。
    pub platform: String,
    /// 中文展示名称。
    pub name: String,
    /// 是否探测到本机客户端或本地有效凭证。
    pub detected: bool,
    /// 当前是否支持一键自动同步（`true` 表示可直接一键收割，`false` 表示需引导手动导出/登录）。
    pub can_one_click: bool,
    /// 库中当前已导入的该平台账号数。
    pub imported_count: usize,
    /// 探测到的摘要信息（版本、路径、识别到的身份或说明）。
    pub summary: String,
    /// 定位到的凭证/客户端路径（如有）。
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalClientImportOutcome {
    pub platform: String,
    pub imported: usize,
    pub names: Vec<String>,
    pub message: String,
}

fn count_format(all: &[KeyProvider], fmt: ApiFormat) -> usize {
    all.iter().filter(|p| p.api_format == fmt).count()
}

#[allow(clippy::too_many_arguments)]
fn build_radar_items(
    all: &[KeyProvider],
    db_probe: doubao::DoubaoLocalProbe,
    wb_probe: workbuddy::WorkBuddyLocalProbe,
    aq_probe: amazon_quick::AmazonQuickLocalProbe,
    trae_probe: trae::TraeLocalProbe,
    loomy_probe: loomy::LoomyLocalProbe,
    qw_probe: quwork::QuworkLocalProbe,
    rac_probe: raccoon::RaccoonLocalProbe,
    kimi_probe: kimicode::KimiCodeLocalProbe,
    cp_probe: catpaw::CatpawLocalProbe,
    ca_probe: codearts::CodeArtsLocalProbe,
    qwen_probe: qwen_code::QwenCodeLocalProbe,
    iflow_probe: iflow::IflowLocalProbe,
    bc_probe: bailian_coding::BailianCodingLocalProbe,
    oz_probe: opencode_zen::OpencodeZenLocalProbe,
) -> Vec<LocalClientRadarItem> {
    vec![
        LocalClientRadarItem {
            platform: "doubao".into(),
            name: "豆包桌面端".into(),
            detected: db_probe.present,
            can_one_click: db_probe.present && db_probe.cookie_count > 0,
            imported_count: count_format(all, ApiFormat::Doubao),
            summary: db_probe.message,
            path: db_probe.cookies_path,
        },
        LocalClientRadarItem {
            platform: "workbuddy".into(),
            name: "腾讯 WorkBuddy / CodeBuddy".into(),
            detected: wb_probe.present,
            can_one_click: wb_probe.has_token || wb_probe.has_refresh_token,
            imported_count: count_format(all, ApiFormat::Workbuddy),
            summary: wb_probe.message,
            path: wb_probe.path,
        },
        LocalClientRadarItem {
            platform: "amazon-quick".into(),
            name: "Amazon Quick".into(),
            detected: aq_probe.present,
            can_one_click: aq_probe.present,
            imported_count: count_format(all, ApiFormat::AmazonQuick),
            summary: aq_probe.message,
            path: aq_probe.binary_path,
        },
        LocalClientRadarItem {
            platform: "trae".into(),
            name: "字节 Trae IDE（国际 / 国内 / SOLO）".into(),
            detected: trae_probe.present,
            can_one_click: trae_probe.present && !trae_probe.accounts.is_empty(),
            imported_count: count_format(all, ApiFormat::Trae),
            summary: trae_probe.message,
            path: trae_probe.accounts.first().map(|a| a.path.clone()),
        },
        LocalClientRadarItem {
            platform: "loomy".into(),
            name: "科大讯飞 Loomy".into(),
            detected: loomy_probe.present,
            can_one_click: loomy_probe.has_session,
            imported_count: count_format(all, ApiFormat::Loomy),
            summary: loomy_probe.message,
            path: loomy_probe.path,
        },
        LocalClientRadarItem {
            platform: "quwork".into(),
            name: "微服 QuWork".into(),
            detected: qw_probe.present,
            can_one_click: qw_probe.source.is_some(),
            imported_count: count_format(all, ApiFormat::Quwork),
            summary: qw_probe.message,
            path: qw_probe.path,
        },
        LocalClientRadarItem {
            platform: "raccoon".into(),
            name: "商汤小浣熊".into(),
            detected: rac_probe.present,
            can_one_click: rac_probe.has_access_token || rac_probe.has_refresh_token,
            imported_count: count_format(all, ApiFormat::Raccoon),
            summary: rac_probe.message,
            path: rac_probe.auth_path,
        },
        LocalClientRadarItem {
            platform: "kimicode".into(),
            name: "Kimi Code CLI".into(),
            detected: kimi_probe.present,
            can_one_click: kimi_probe.has_access_token || kimi_probe.has_refresh_token,
            imported_count: count_format(all, ApiFormat::Kimicode),
            summary: kimi_probe.message,
            path: kimi_probe.credentials_path,
        },
        LocalClientRadarItem {
            platform: "catpaw".into(),
            name: "美团 CatPaw".into(),
            detected: cp_probe.present,
            can_one_click: cp_probe.uid.is_some(),
            imported_count: count_format(all, ApiFormat::Catpaw),
            summary: cp_probe.message,
            path: cp_probe.auth_path,
        },
        LocalClientRadarItem {
            platform: "codearts".into(),
            name: "华为云 CodeArts（码道）".into(),
            detected: ca_probe.present,
            can_one_click: ca_probe.has_plaintext_session,
            imported_count: count_format(all, ApiFormat::Codearts),
            summary: ca_probe.message,
            path: ca_probe.session_path.or(ca_probe.data_dir),
        },
        LocalClientRadarItem {
            platform: "qwen-code".into(),
            name: "通义 Qwen Code CLI".into(),
            detected: qwen_probe.present,
            can_one_click: qwen_probe.has_access_token || qwen_probe.has_refresh_token,
            imported_count: count_format(all, ApiFormat::QwenCode),
            summary: qwen_probe.message,
            path: qwen_probe.credentials_path,
        },
        LocalClientRadarItem {
            platform: "iflow".into(),
            name: "心流 iFlow CLI".into(),
            detected: iflow_probe.present,
            can_one_click: iflow_probe.has_api_key || iflow_probe.has_bx_auth,
            imported_count: count_format(all, ApiFormat::Iflow),
            summary: iflow_probe.message,
            path: iflow_probe.settings_path.or(iflow_probe.oauth_path),
        },
        LocalClientRadarItem {
            platform: "bailian-coding".into(),
            name: "百炼 Coding Plan".into(),
            detected: bc_probe.present,
            can_one_click: bc_probe.has_api_key,
            imported_count: count_format(all, ApiFormat::BailianCoding),
            summary: bc_probe.message,
            path: bc_probe.source_path,
        },
        LocalClientRadarItem {
            platform: "opencode-zen".into(),
            name: "OpenCode Zen".into(),
            detected: oz_probe.present,
            can_one_click: oz_probe.has_api_key,
            imported_count: count_format(all, ApiFormat::OpencodeZen),
            summary: oz_probe.message,
            path: oz_probe.auth_path,
        },
    ]
}

/// 一次性扫描本机所有支持收割的桌面端与 CLI 客户端（纯本地快速探测，不发起网络请求）。
pub fn scan_local_clients(db: &Db) -> Vec<LocalClientRadarItem> {
    let all = key_providers::list(db).unwrap_or_default();
    build_radar_items(
        &all,
        doubao::probe_local_doubao(),
        workbuddy::probe_local_workbuddy(),
        amazon_quick::probe_local_amazon_quick(),
        trae::probe_local_trae(),
        loomy::probe_local_loomy(),
        quwork::probe_local_quwork(),
        raccoon::probe_local_raccoon(),
        kimicode::probe_local_kimicode(),
        catpaw::probe_local_catpaw(),
        codearts::probe_local_codearts(),
        qwen_code::probe_local_qwen_code(),
        iflow::probe_local_iflow(),
        bailian_coding::probe_local_bailian_coding(),
        opencode_zen::probe_local_opencode_zen(),
    )
}

/// 一键收割指定平台的本机客户端凭证并写入号池。
pub async fn import_local_client(
    platform: &str,
    db: &Db,
    secrets: &dyn SecretStore,
) -> Result<LocalClientImportOutcome> {
    let plat = platform.trim().to_ascii_lowercase();
    match plat.as_str() {
        "doubao" => {
            let p = doubao::import_local_doubao(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "doubao".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机豆包客户端「{}」", p.name),
            })
        }
        "workbuddy" | "wb" | "codebuddy" => {
            let list = workbuddy::import_all_local_workbuddy(db, secrets)?;
            let names: Vec<String> = list.into_iter().map(|p| p.name).collect();
            let imported = names.len();
            Ok(LocalClientImportOutcome {
                platform: "workbuddy".into(),
                imported,
                names: names.clone(),
                message: if imported == 1 {
                    format!("已一键同步本机腾讯 WorkBuddy「{}」", names[0])
                } else {
                    format!(
                        "已一键同步本机腾讯 WorkBuddy / CodeBuddy 账号（{} 个：{}）",
                        imported,
                        names.join("、")
                    )
                },
            })
        }
        "amazon-quick" | "amazon_quick" => {
            let p = amazon_quick::import_local_amazon_quick(db, secrets).await?;
            Ok(LocalClientImportOutcome {
                platform: "amazon-quick".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已从本机 Amazon Quick 同步「{}」", p.name),
            })
        }
        "trae" => {
            let list = trae::import_all_local_trae(db, secrets)?;
            let names: Vec<String> = list.into_iter().map(|p| p.name).collect();
            let imported = names.len();
            Ok(LocalClientImportOutcome {
                platform: "trae".into(),
                imported,
                names: names.clone(),
                message: format!(
                    "已同步本机 Trae 账号（{} 个：{}）",
                    imported,
                    names.join("、")
                ),
            })
        }
        "loomy" => {
            let p = loomy::import_local_loomy(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "loomy".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机 Loomy 桌面端「{}」", p.name),
            })
        }
        "quwork" => {
            let p = quwork::import_local_quwork(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "quwork".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机 QuWork 桌面端「{}」", p.name),
            })
        }
        "raccoon" | "xhx" => {
            let p = raccoon::import_local_raccoon(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "raccoon".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机商汤小浣熊「{}」", p.name),
            })
        }
        "kimicode" | "kimi-code" => {
            let p = kimicode::import_local_kimicode(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "kimicode".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机 Kimi Code CLI「{}」", p.name),
            })
        }
        "catpaw" => {
            let p = catpaw::import_local_catpaw(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "catpaw".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机美团 CatPaw「{}」", p.name),
            })
        }
        "codearts" => {
            let p = codearts::import_local_codearts(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "codearts".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机华为云 CodeArts「{}」", p.name),
            })
        }
        "qwen-code" | "qwen_code" | "qwencode" => {
            let p = qwen_code::import_local_qwen_code(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "qwen-code".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机通义 Qwen Code CLI「{}」", p.name),
            })
        }
        "iflow" | "iflow-cli" | "xinliu" => {
            let p = iflow::import_local_iflow(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "iflow".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机心流 iFlow CLI「{}」", p.name),
            })
        }
        "bailian-coding" | "bailian_coding" | "dashscope-coding" => {
            let p = bailian_coding::import_local_bailian_coding(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "bailian-coding".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机百炼 Coding Plan「{}」", p.name),
            })
        }
        "opencode-zen" | "opencode_zen" | "zen" => {
            let p = opencode_zen::import_local_opencode_zen(db, secrets)?;
            Ok(LocalClientImportOutcome {
                platform: "opencode-zen".into(),
                imported: 1,
                names: vec![p.name.clone()],
                message: format!("已一键同步本机 OpenCode Zen「{}」", p.name),
            })
        }
        other => Err(AppError::invalid(format!("不支持一键收割的平台：{other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radar_lists_all_14_clients_and_gates_can_one_click_on_real_credentials() {
        let db = Db::open_in_memory().unwrap();
        let scanned = scan_local_clients(&db);
        assert_eq!(scanned.len(), 14);
        let platforms: Vec<&str> = scanned.iter().map(|i| i.platform.as_str()).collect();
        for expected in [
            "doubao",
            "workbuddy",
            "amazon-quick",
            "trae",
            "loomy",
            "quwork",
            "raccoon",
            "kimicode",
            "catpaw",
            "codearts",
            "qwen-code",
            "iflow",
            "bailian-coding",
            "opencode-zen",
        ] {
            assert!(platforms.contains(&expected), "missing platform {expected}");
        }

        // 所有目录都存在（present=true）但均无有效登录凭证 -> can_one_click 必须全为 false（amazon-quick 除外，因其无本地令牌字段）
        let empty_creds = build_radar_items(
            &[],
            doubao::DoubaoLocalProbe {
                present: true,
                app_version: None,
                cookies_path: Some("/tmp/Cookies".into()),
                cookie_count: 0,
                message: "no cookies".into(),
            },
            workbuddy::WorkBuddyLocalProbe {
                present: true,
                has_token: false,
                has_refresh_token: false,
                uid: None,
                realm: None,
                path: Some("/tmp/wb".into()),
                message: "no token".into(),
            },
            amazon_quick::AmazonQuickLocalProbe {
                present: false,
                binary_path: None,
                message: "absent".into(),
            },
            trae::TraeLocalProbe {
                present: true,
                accounts: vec![],
                message: "empty".into(),
            },
            loomy::LoomyLocalProbe {
                present: true,
                has_session: false,
                path: Some("/tmp/loomy".into()),
                userid: None,
                phone: None,
                message: "no session".into(),
            },
            quwork::QuworkLocalProbe {
                present: true,
                source: None,
                path: Some("/tmp/quwork".into()),
                user_id: None,
                display_name: None,
                message: "no source".into(),
            },
            raccoon::RaccoonLocalProbe {
                present: true,
                auth_path: Some("/tmp/raccoon".into()),
                has_access_token: false,
                has_refresh_token: false,
                expired: false,
                message: "no token".into(),
            },
            kimicode::KimiCodeLocalProbe {
                present: true,
                credentials_path: Some("/tmp/kimi".into()),
                device_id_path: None,
                has_access_token: false,
                has_refresh_token: false,
                expired: false,
                message: "no token".into(),
            },
            catpaw::CatpawLocalProbe {
                present: true,
                auth_path: Some("/tmp/catpaw".into()),
                uid: None,
                login_name: None,
                message: "no uid".into(),
            },
            codearts::CodeArtsLocalProbe {
                present: true,
                data_dir: Some("/tmp/ca".into()),
                session_path: None,
                has_plaintext_session: false,
                encrypted_only: true,
                message: "encrypted only".into(),
            },
            qwen_code::QwenCodeLocalProbe {
                present: true,
                credentials_path: Some("/tmp/qwen/oauth_creds.json".into()),
                has_access_token: false,
                has_refresh_token: false,
                expired: false,
                resource_url: None,
                message: "no token".into(),
            },
            iflow::IflowLocalProbe {
                present: true,
                settings_path: Some("/tmp/iflow/settings.json".into()),
                oauth_path: None,
                has_api_key: false,
                has_bx_auth: false,
                expired: false,
                model_name: None,
                account_label: None,
                message: "no cred".into(),
            },
            bailian_coding::BailianCodingLocalProbe {
                present: true,
                source_path: Some("/tmp/bailian/config.json".into()),
                region: Some("cn".into()),
                base_url: Some(bailian_coding::DEFAULT_BASE_URL_CN.into()),
                has_api_key: false,
                account_label: None,
                message: "no key".into(),
            },
            opencode_zen::OpencodeZenLocalProbe {
                present: true,
                auth_path: Some("/tmp/opencode/auth.json".into()),
                has_api_key: false,
                is_public_free: false,
                skipped_self_token: false,
                account_label: None,
                message: "no key".into(),
            },
        );
        assert_eq!(empty_creds.len(), 14);
        for item in &empty_creds {
            assert!(
                !item.can_one_click,
                "platform {} should NOT allow one-click without valid credentials",
                item.platform
            );
        }

        // 所有客户端均检测到有效凭据 -> can_one_click 必须全为 true
        let ready = build_radar_items(
            &[],
            doubao::DoubaoLocalProbe {
                present: true,
                app_version: Some("2.41".into()),
                cookies_path: Some("/tmp/Cookies".into()),
                cookie_count: 5,
                message: "ok".into(),
            },
            workbuddy::WorkBuddyLocalProbe {
                present: true,
                has_token: false,
                has_refresh_token: true,
                uid: Some("u1".into()),
                realm: Some("cn".into()),
                path: Some("/tmp/wb".into()),
                message: "ok".into(),
            },
            amazon_quick::AmazonQuickLocalProbe {
                present: true,
                binary_path: Some("/Applications/Amazon Quick.app".into()),
                message: "ok".into(),
            },
            trae::TraeLocalProbe {
                present: true,
                accounts: vec![trae::TraeLocalAccountInfo {
                    display_name: "Trae CN".into(),
                    realm: "cn".into(),
                    edition: "cn".into(),
                    email: None,
                    user_id: Some("u1".into()),
                    path: "/tmp/trae".into(),
                    encrypted: false,
                }],
                message: "ok".into(),
            },
            loomy::LoomyLocalProbe {
                present: true,
                has_session: true,
                path: Some("/tmp/loomy".into()),
                userid: Some("u1".into()),
                phone: None,
                message: "ok".into(),
            },
            quwork::QuworkLocalProbe {
                present: true,
                source: Some("sqlite".into()),
                path: Some("/tmp/quwork".into()),
                user_id: Some("u1".into()),
                display_name: None,
                message: "ok".into(),
            },
            raccoon::RaccoonLocalProbe {
                present: true,
                auth_path: Some("/tmp/raccoon".into()),
                has_access_token: false,
                has_refresh_token: true,
                expired: true,
                message: "ok".into(),
            },
            kimicode::KimiCodeLocalProbe {
                present: true,
                credentials_path: Some("/tmp/kimi".into()),
                device_id_path: None,
                has_access_token: true,
                has_refresh_token: false,
                expired: false,
                message: "ok".into(),
            },
            catpaw::CatpawLocalProbe {
                present: true,
                auth_path: Some("/tmp/catpaw".into()),
                uid: Some("1001".into()),
                login_name: Some("alice".into()),
                message: "ok".into(),
            },
            codearts::CodeArtsLocalProbe {
                present: true,
                data_dir: Some("/tmp/ca".into()),
                session_path: Some("/tmp/ca/session.json".into()),
                has_plaintext_session: true,
                encrypted_only: false,
                message: "ok".into(),
            },
            qwen_code::QwenCodeLocalProbe {
                present: true,
                credentials_path: Some("/tmp/qwen/oauth_creds.json".into()),
                has_access_token: true,
                has_refresh_token: true,
                expired: false,
                resource_url: Some("portal.qwen.ai".into()),
                message: "ok".into(),
            },
            iflow::IflowLocalProbe {
                present: true,
                settings_path: Some("/tmp/iflow/settings.json".into()),
                oauth_path: None,
                has_api_key: false,
                has_bx_auth: true,
                expired: false,
                model_name: Some("qwen3-coder-plus".into()),
                account_label: Some("alice".into()),
                message: "ok".into(),
            },
            bailian_coding::BailianCodingLocalProbe {
                present: true,
                source_path: Some("/tmp/bailian/config.json".into()),
                region: Some("cn".into()),
                base_url: Some(bailian_coding::DEFAULT_BASE_URL_CN.into()),
                has_api_key: true,
                account_label: Some("alice".into()),
                message: "ok".into(),
            },
            opencode_zen::OpencodeZenLocalProbe {
                present: true,
                auth_path: Some("/tmp/opencode/auth.json".into()),
                has_api_key: true,
                is_public_free: false,
                skipped_self_token: false,
                account_label: Some("alice".into()),
                message: "ok".into(),
            },
        );
        assert_eq!(ready.len(), 14);
        for item in &ready {
            assert!(
                item.can_one_click,
                "platform {} should allow one-click when valid credentials exist",
                item.platform
            );
        }
    }
}
