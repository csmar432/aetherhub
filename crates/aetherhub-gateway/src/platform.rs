//! 能建通道的平台。
//!
//! 通道是用户建的：选一个平台、起一个前缀、挑几个号。同一个平台可以建好几条（工作 / 个人各一条），
//! 平台自己的前缀和别名（`claude/` `codex/` `xai/` …）落到这个平台排在最前的那条——客户端配置里
//! 早就写着 `codex/gpt-5.5` 的，建了通道照样能用。一个平台还一条通道都没有时，这些前缀是墓碑。

use crate::channel::{
    parse_id, ANTIGRAVITY, CHATGPT, CLAUDE, CURSOR, GEMINI_WEB, KIRO, MESH, PROVIDER, QODER, ZCODE,
};

pub struct PlatformInfo {
    pub id: &'static str,
    /// 给人看的名字，也是新建通道时的默认名。
    pub label: &'static str,
    /// 平台自己的前缀和别名。
    pub prefixes: &'static [&'static str],
}

/// 能建通道的全部平台。各家的前缀互不重叠，这里的顺序不影响选路。
pub const PLATFORMS: &[PlatformInfo] = &[
    PlatformInfo {
        id: CHATGPT,
        label: "ChatGPT",
        prefixes: crate::codex::protocol::ROUTE_PREFIXES,
    },
    PlatformInfo {
        id: KIRO,
        label: "Kiro",
        prefixes: aetherhub_kiro::protocol::ROUTE_PREFIXES,
    },
    PlatformInfo {
        id: ZCODE,
        label: "ZCode",
        prefixes: aetherhub_zcode::protocol::ROUTE_PREFIXES,
    },
    PlatformInfo {
        id: QODER,
        label: "Qoder",
        prefixes: aetherhub_qoder::ROUTE_PREFIXES,
    },
    PlatformInfo {
        id: CLAUDE,
        label: "Claude",
        prefixes: aetherhub_claude::ROUTE_PREFIXES,
    },
    PlatformInfo {
        id: ANTIGRAVITY,
        label: "Antigravity",
        prefixes: aetherhub_antigravity::ROUTE_PREFIXES,
    },
    PlatformInfo {
        id: GEMINI_WEB,
        label: "Gemini Web",
        prefixes: aetherhub_gemini_web::ROUTE_PREFIXES,
    },
    PlatformInfo {
        id: PROVIDER,
        label: "供应商",
        prefixes: crate::provider::PREFIXES,
    },
];

pub fn platform(id: &str) -> Option<&'static PlatformInfo> {
    let id = id.trim().to_ascii_lowercase();
    PLATFORMS.iter().find(|p| p.id == id)
}

/// 前缀里 `/` 之前那一段。
fn head(prefix: &str) -> &str {
    prefix.trim_end_matches('/')
}

/// 不能拿来当通道 id 的名字：内置通道、Mesh、几个有固定含义的模型名开头。
const RESERVED: &[&str] = &[
    CURSOR, MESH, "p2p", "auto", "default", "nexus", "client", "v1",
];

pub const MAX_SLUG_LEN: usize = 32;

/// 校验一个通道 id（也就是 `{id}/{模型}` 里那一段）。返回规范化（小写、去空白）后的样子。
///
/// 规矩：小写字母、数字、连字符，不以连字符开头或结尾，最长 32 个字符；不能是内置的名字，
/// 不能是**别的**平台的前缀或别名（`kiro` 不能拿来给 Claude 通道用，不然 `kiro/…` 就落错了地方）。
/// 自己平台的前缀可以用：一条 Claude 通道就叫 `claude` 再自然不过。
pub fn validate_slug(raw: &str, platform_id: &str) -> Result<String, String> {
    let slug = raw.trim().to_ascii_lowercase();
    if slug.is_empty() {
        return Err("通道前缀不能为空。".into());
    }
    if slug.len() > MAX_SLUG_LEN {
        return Err(format!("通道前缀最长 {MAX_SLUG_LEN} 个字符。"));
    }
    if !slug
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err("通道前缀只能用小写字母、数字和连字符（-）。".into());
    }
    if slug.starts_with('-') || slug.ends_with('-') {
        return Err("通道前缀不能以连字符开头或结尾。".into());
    }
    if RESERVED.contains(&slug.as_str()) {
        return Err(format!("「{slug}」是保留的名字，换一个。"));
    }
    let own = platform(platform_id);
    let owned_by_me =
        |s: &str| own.is_some_and(|p| p.id == s || p.prefixes.iter().any(|q| head(q) == s));
    if !owned_by_me(&slug) {
        if let Some(other) = PLATFORMS
            .iter()
            .find(|p| p.id == slug || p.prefixes.iter().any(|q| head(q) == slug))
        {
            return Err(format!(
                "「{slug}/」是 {} 的前缀，换一个名字。",
                other.label
            ));
        }
        if parse_id(&slug).is_some_and(|alias| own.is_none_or(|p| p.id != alias)) {
            return Err(format!("「{slug}」是另一个平台的别名，换一个名字。"));
        }
    }
    Ok(slug)
}

/// 新建通道时建议的前缀：平台 id 没人用就用它，否则 `{平台}-2`、`{平台}-3`…
pub fn suggest_slug(platform_id: &str, taken: &[String]) -> String {
    let base = platform_id.trim().to_ascii_lowercase();
    let free = |s: &str| !taken.iter().any(|t| t.eq_ignore_ascii_case(s));
    if free(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|s| free(s))
        .expect("总有一个数字没人用")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_follow_the_rules() {
        assert_eq!(
            validate_slug(" Claude-Work ", CLAUDE).unwrap(),
            "claude-work"
        );
        assert_eq!(
            validate_slug("claude", CLAUDE).unwrap(),
            "claude",
            "自己平台的名字能用"
        );
        assert_eq!(
            validate_slug("codex", CHATGPT).unwrap(),
            "codex",
            "自己平台的别名也能用"
        );
        assert!(validate_slug("kiro", CLAUDE).is_err(), "别的平台的前缀不行");
        assert!(
            validate_slug("codex", CLAUDE).is_err(),
            "别的平台的别名前缀也不行"
        );
        assert!(validate_slug("glm", CLAUDE).is_err());
        assert!(validate_slug("cursor", CLAUDE).is_err());
        assert!(validate_slug("mesh", PROVIDER).is_err());
        assert!(validate_slug("a/b", CLAUDE).is_err());
        assert!(validate_slug("中文", CLAUDE).is_err());
        assert!(validate_slug("-x", CLAUDE).is_err());
        assert!(validate_slug("", CLAUDE).is_err());
        assert!(validate_slug(&"a".repeat(33), CLAUDE).is_err());
        assert_eq!(validate_slug("team-2", PROVIDER).unwrap(), "team-2");
    }

    #[test]
    fn suggestions_skip_taken_names() {
        assert_eq!(suggest_slug("claude", &[]), "claude");
        assert_eq!(
            suggest_slug("claude", &["claude".into(), "claude-2".into()]),
            "claude-3"
        );
    }

    #[test]
    fn every_platform_owns_its_own_id_as_a_prefix() {
        for p in PLATFORMS {
            assert!(
                p.prefixes.iter().any(|q| head(q) == p.id),
                "{} 的前缀里没有它自己",
                p.id
            );
            assert!(validate_slug(p.id, p.id).is_ok(), "{}", p.id);
        }
    }
}
