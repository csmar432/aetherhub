//! DeepSeek Harness（dsh）：`~/.dsh/profiles/web/cordis.patch.yml` + `~/.dsh/.credentials.yaml`。
//!
//! dsh 的配置是一棵插件树，用户自己那一层是 profile 目录下的 `cordis.patch.yml`：一个 YAML 序列，
//! 每一项按 `id` 覆盖某个插件的 `config`（整份替换，不合并）。Web 界面「设置 → 模型」加自定义
//! 供应商，写的就是这份文件里的这几处，我们写得和它一样：
//!
//! - `llm-pi-ai` 那一行的 `config.providers.nexus`：一个 OpenAI Chat 协议的自定义供应商，地址是
//!   网关上 dsh 自己的口。钥匙不进这份文件，`apiKeyEnv` 只是个引用；
//! - `agent-default-model` 那一行：新会话默认用它（已有的会话按各自记下的模型走）；
//! - 钥匙写进凭证文件的 `refs.NEXUS_API_KEY`。设置页给自定义供应商存钥匙用的也是这个名字
//!   （`<供应商 ID>_API_KEY`），所以之后在设置页里看到的是「已保存」，不是「缺钥匙」。
//!
//! 只写 `web` 这个 profile：`dsh web` 用的就是它。home 级补丁（`~/.dsh/cordis.patch.yml`）
//! 优先级比 profile 高，写在那里会让设置页之后对模型的修改全被拒，不碰。
//!
//! 撤销时补丁层和别的客户端一样按备份还原；凭证文件例外，只剔我们那把钥匙（见 `lib.rs` 的
//! `strip_only`）。YAML 怎么只动那几行见 [`crate::yamlx`]。
//!
//! **写进去的键与前端 `relay/snippets.ts::dshPatchYaml` / `dshCredentialsYaml` 一致。**

use crate::yamlx::{self, Kind, Node, Y};
use crate::{Seen, Target};
use aetherhub_core::{AppError, Result};

pub const PROVIDER: &str = "nexus";
pub const KEY_REF: &str = "NEXUS_API_KEY";
const API: &str = "openai-completions";

const PATCH: &str = "~/.dsh/profiles/web/cordis.patch.yml";
const CREDENTIALS: &str = "~/.dsh/.credentials.yaml";

/// 没描述过的模型，dsh 默认按 1M 上下文、128K 输出算。网关背后的上游多半接不住 128K 的
/// `max_completion_tokens`（Claude 64K、Kiro 32K），先给一个各家都收的值；设置页里随时能改，
/// 改过的不覆盖。
const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;
const DEFAULT_MAX_TOKENS: u64 = 32_000;

/// dsh 新建 profile 时写的那份补丁层模板。文件不存在时照它起头。
const TEMPLATE: &str =
    "# Your patch layer for this dsh profile, applied after every bundle layer:\n\
# a top-level YAML array of loader patch entries (id-targeted config\n\
# overrides, disables, and insert lists; `!!js` expressions allowed).\n\
[]\n";

/// 补丁层里的一行：按 `id` 找插件，`name` 对不上的行加载器会跳过，我们也不认。
#[derive(Clone, Copy)]
struct Row {
    id: &'static str,
    name: &'static str,
}

const LLM_ROW: Row = Row {
    id: "llm-pi-ai",
    name: "@deepseek-ai/dsh-llm-pi-ai",
};
const DEFAULT_ROW: Row = Row {
    id: "agent-default-model",
    name: "@deepseek-ai/dsh-agent-default-model",
};

const OURS: &[&str] = &["config", "providers", PROVIDER];

fn refused(what: &str, why: String) -> AppError {
    AppError::invalid(format!("{what} 没法安全地改（{why}），没有改动它。"))
        .with_hint("手动修好这份文件，或先备份后删掉它再接入；也可以照右侧的配置在 dsh 的「设置 → 模型」里手动添加。")
}

/// 最后一个能覆盖到 `row` 的行（加载器按顺序打补丁，后写的赢；设置页改的也是最后那一行）。
/// `insert` 行是另起新插件，不算。
fn find_row(seq: &Node, row: Row) -> std::result::Result<Option<(usize, &Node)>, String> {
    let mut hit = None;
    for (i, item) in seq.items().iter().enumerate() {
        if !matches!(item.kind, Kind::Map(_)) {
            continue;
        }
        if item.str_of("id") != Some(row.id) || item.get("insert")?.is_some() {
            continue;
        }
        if item.get("name")?.is_some() && item.str_of("name") != Some(row.name) {
            continue;
        }
        hit = Some((i, item));
    }
    Ok(hit)
}

/// 顶层序列。没有内容（空文件 / 只有注释）是 `None`。
fn top(root: &Option<Node>) -> std::result::Result<Option<&Node>, String> {
    match root {
        None => Ok(None),
        Some(n) if matches!(n.kind, Kind::Seq(_)) => Ok(Some(n)),
        Some(_) => Err("顶层不是 YAML 序列".into()),
    }
}

/// 沿 `path` 往下走块映射。
fn walk<'a>(node: &'a Node, path: &[&str]) -> Option<&'a Node> {
    path.iter().try_fold(node, |n, key| n.value_of(key))
}

fn walk_v<'a>(v: &'a mut yamlx::V, path: &[&str]) -> Option<&'a mut yamlx::V> {
    path.iter().try_fold(v, |n, key| n.get_mut(key))
}

fn items_mut(v: &mut yamlx::V) -> &mut Vec<yamlx::V> {
    if !matches!(v, yamlx::V::Seq(_)) {
        *v = yamlx::V::Seq(Vec::new());
    }
    let yamlx::V::Seq(items) = v else {
        unreachable!()
    };
    items
}

/// 新补一行：`id` + `name` + 沿 `path` 包好的 `key: value`。
fn new_row(row: Row, path: &[&str], key: &str, value: &Y) -> Y {
    let Y::Map(body) = yamlx::nest(path, key, value) else {
        unreachable!()
    };
    let mut entries = vec![
        ("id".to_string(), Y::str(row.id)),
        ("name".to_string(), Y::str(row.name)),
    ];
    entries.extend(body);
    Y::Map(entries)
}

/// 补丁层里改一处：找到（或补出）`row` 那一行，在它下面沿 `path` 设 `key`。
/// `keep` 为真时，已经有这个键就不动（用户在设置页里调过的值）。
fn upsert(
    text: &str,
    row: Row,
    path: &[&str],
    key: &str,
    value: &Y,
    keep: bool,
) -> std::result::Result<String, String> {
    let root = yamlx::parse(text)?;
    let seq = top(&root)?;
    let mut expected = seq.map_or(yamlx::V::Seq(Vec::new()), Node::value);
    let next = match seq {
        None => {
            let fresh = new_row(row, path, key, value);
            items_mut(&mut expected).push(fresh.to_v());
            yamlx::append_top(text, &yamlx::render_item(&fresh))
        }
        Some(seq) => match find_row(seq, row)? {
            Some((index, node)) => {
                if keep && walk(node, path).and_then(|n| n.value_of(key)).is_some() {
                    return Ok(text.to_string());
                }
                let next = yamlx::set_in(text, node, path, key, value)?;
                yamlx::v_set_in(
                    &mut items_mut(&mut expected)[index],
                    path,
                    key,
                    value.to_v(),
                );
                next
            }
            None => {
                let fresh = new_row(row, path, key, value);
                let next = if seq.flow {
                    if !seq.items().is_empty() {
                        return Err("顶层序列是行内写法".into());
                    }
                    yamlx::replace_flow(text, seq, &yamlx::render_item(&fresh))?
                } else {
                    yamlx::append_item(text, seq, &fresh)?
                };
                items_mut(&mut expected).push(fresh.to_v());
                next
            }
        },
    };
    yamlx::verify(&next, Some(&expected))?;
    Ok(next)
}

/// 补丁层：`llm-pi-ai` 里补上我们的供应商，默认模型指过去。
pub fn merge_patch(existing: Option<&str>, t: &Target) -> Result<String> {
    let model = t.model.trim();
    let mut text = match existing {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => TEMPLATE.to_string(),
    };
    let steps: [(Row, &[&str], &str, Y, bool); 8] = [
        (LLM_ROW, OURS, "displayName", Y::str("AetherHub"), true),
        (LLM_ROW, OURS, "api", Y::str(API), false),
        (LLM_ROW, OURS, "baseURL", Y::str(t.v1_url()), false),
        (LLM_ROW, OURS, "apiKeyEnv", Y::str(KEY_REF), false),
        (
            LLM_ROW,
            OURS,
            "defaultContextWindow",
            Y::Int(DEFAULT_CONTEXT_WINDOW),
            true,
        ),
        (
            LLM_ROW,
            OURS,
            "defaultMaxTokens",
            Y::Int(DEFAULT_MAX_TOKENS),
            true,
        ),
        (
            LLM_ROW,
            OURS,
            "models",
            Y::Seq(vec![Y::map(vec![("id", Y::str(model))])]),
            false,
        ),
        (
            DEFAULT_ROW,
            &[],
            "config",
            Y::map(vec![
                ("provider", Y::str(PROVIDER)),
                ("model", Y::str(model)),
            ]),
            false,
        ),
    ];
    for (row, path, key, value, keep) in steps {
        text = upsert(&text, row, path, key, &value, keep).map_err(|why| refused(PATCH, why))?;
    }
    Ok(text)
}

/// 删 `row` 行里 `path` 下的 `key`。没有这个键就原样返回。删完那一层空了，YAML 里它就成了
/// 空值（`providers:` 后面什么都没有），预期里也照这个样子记。
fn remove_at(
    text: &str,
    row: Row,
    path: &[&str],
    key: &str,
) -> std::result::Result<(String, bool), String> {
    let root = yamlx::parse(text)?;
    let Some(seq) = top(&root)? else {
        return Ok((text.to_string(), false));
    };
    let Some((index, node)) = find_row(seq, row)? else {
        return Ok((text.to_string(), false));
    };
    let Some(map) = walk(node, path).filter(|n| n.is_block_map()) else {
        return Ok((text.to_string(), false));
    };
    let Some((k, v)) = map.get(key)? else {
        return Ok((text.to_string(), false));
    };
    let next = yamlx::remove_entry(text, k, v)?;
    let mut expected = seq.value();
    if let Some(target) = walk_v(&mut items_mut(&mut expected)[index], path) {
        target.remove(key);
        if matches!(target, yamlx::V::Map(m) if m.is_empty()) {
            *target = yamlx::V::Null;
        }
    }
    yamlx::verify(&next, Some(&expected))?;
    Ok((next, true))
}

/// 行里只剩 `id` / `name`（我们的覆盖删光了）：整行删掉。序列删空了放回 `[]`——dsh 不认没有
/// 内容的补丁层。
fn drop_bare_row(text: &str, row: Row) -> std::result::Result<String, String> {
    let root = yamlx::parse(text)?;
    let Some(seq) = top(&root)? else {
        return Ok(text.to_string());
    };
    let Some((index, node)) = find_row(seq, row)? else {
        return Ok(text.to_string());
    };
    let bare = node
        .entries()
        .iter()
        .all(|(k, _)| matches!(k.as_str(), Some("id") | Some("name")));
    if !bare {
        return Ok(text.to_string());
    }
    let mut next = yamlx::remove_item(text, node)?;
    let mut expected = seq.value();
    items_mut(&mut expected).remove(index);
    if seq.items().len() == 1 {
        next = yamlx::append_top(&next, &["[]".to_string()]);
    }
    yamlx::verify(&next, Some(&expected))?;
    Ok(next)
}

/// 删掉 `path` 下的 `key`，然后一路往上：哪一层删空了就把那一层也删掉，最后行里只剩
/// `id` / `name` 就删整行。和设置页「恢复默认」时做的一样。
fn remove_pruned(
    text: &str,
    row: Row,
    path: &[&str],
    key: &str,
) -> std::result::Result<String, String> {
    let (mut text, removed) = remove_at(text, row, path, key)?;
    if !removed {
        return Ok(text);
    }
    for depth in (0..path.len()).rev() {
        let (parent, name) = (&path[..depth], path[depth]);
        let root = yamlx::parse(&text)?;
        let empty = top(&root)?
            .and_then(|seq| find_row(seq, row).ok().flatten())
            .and_then(|(_, node)| walk(node, parent))
            .and_then(|n| n.value_of(name))
            .is_some_and(Node::is_null);
        if !empty {
            break;
        }
        text = remove_at(&text, row, parent, name)?.0;
    }
    drop_bare_row(&text, row)
}

/// 撤销：删掉我们的供应商；默认模型正指着它的话，把默认模型的覆盖也删掉（回到 dsh 自带的）。
/// 补丁层是 dsh 的设置文件，删空了也留着，返回的总是 `Some`。
pub fn strip_patch(existing: &str) -> Result<Option<String>> {
    let run = || -> std::result::Result<String, String> {
        let text = remove_pruned(existing, LLM_ROW, &OURS[..2], PROVIDER)?;
        let root = yamlx::parse(&text)?;
        let points_at_us = top(&root)?
            .and_then(|seq| find_row(seq, DEFAULT_ROW).ok().flatten())
            .and_then(|(_, node)| node.value_of("config"))
            .and_then(|c| c.str_of("provider"))
            == Some(PROVIDER);
        if points_at_us {
            return remove_pruned(&text, DEFAULT_ROW, &[], "config");
        }
        Ok(text)
    };
    run().map(Some).map_err(|why| refused(PATCH, why))
}

/// 凭证文件：`refs.NEXUS_API_KEY`。
pub fn merge_credentials(existing: Option<&str>, t: &Target) -> Result<String> {
    let text = existing.unwrap_or("");
    let run = || -> std::result::Result<String, String> {
        let root = yamlx::parse(text)?;
        let key = Y::str(t.api_key.as_str());
        let (next, expected) = match &root {
            None => {
                let doc = Y::map(vec![
                    ("version", Y::Int(1)),
                    ("refs", Y::Map(vec![(KEY_REF.to_string(), key)])),
                ]);
                let Y::Map(entries) = &doc else {
                    unreachable!()
                };
                let lines: Vec<String> = entries
                    .iter()
                    .flat_map(|(k, v)| yamlx::render_entry(k, v))
                    .collect();
                (yamlx::append_top(text, &lines), doc.to_v())
            }
            Some(map) if map.is_block_map() => {
                match map.str_of("version") {
                    Some("1") => {}
                    // 没有 version 的是预发布的平铺格式：dsh 下次启动会自己升级它。
                    None => return Err("还是旧版的平铺格式，先启动一次 dsh 让它升级".into()),
                    Some(other) => return Err(format!("格式版本是 {other}，只认 1")),
                }
                let next = yamlx::set_in(text, map, &["refs"], KEY_REF, &key)?;
                let mut expected = map.value();
                yamlx::v_set_in(&mut expected, &["refs"], KEY_REF, key.to_v());
                (next, expected)
            }
            Some(_) => return Err("顶层不是块格式的映射".into()),
        };
        yamlx::verify(&next, Some(&expected))?;
        Ok(next)
    };
    run().map_err(|why| refused(CREDENTIALS, why))
}

/// 撤销：删掉我们那把钥匙，`refs` 删空了连它一起删；整份只剩 `version` 就返回 `None`。
pub fn strip_credentials(existing: &str) -> Result<Option<String>> {
    let run = || -> std::result::Result<Option<String>, String> {
        let root = yamlx::parse(existing)?;
        let Some(map) = root.as_ref().filter(|n| n.is_block_map()) else {
            return Ok(Some(existing.to_string()));
        };
        let Some(refs) = map.value_of("refs").filter(|n| n.is_block_map()) else {
            return Ok(Some(existing.to_string()));
        };
        let Some((k, v)) = refs.get(KEY_REF)? else {
            return Ok(Some(existing.to_string()));
        };
        let mut text = yamlx::remove_entry(existing, k, v)?;
        let mut expected = map.value();
        if let Some(r) = expected.get_mut("refs") {
            r.remove(KEY_REF);
            if matches!(r, yamlx::V::Map(m) if m.is_empty()) {
                *r = yamlx::V::Null;
            }
        }
        yamlx::verify(&text, Some(&expected))?;

        let root = yamlx::parse(&text)?;
        if let Some(map) = root.as_ref().filter(|n| n.is_block_map()) {
            if let Some((k, v)) = map.get("refs")?.filter(|(_, v)| v.is_null()) {
                text = yamlx::remove_entry(&text, k, v)?;
                expected.remove("refs");
                yamlx::verify(&text, Some(&expected))?;
            }
        }
        let only_version = matches!(&expected, yamlx::V::Map(m)
            if m.iter().all(|(k, _)| matches!(k, yamlx::V::Scalar { value, .. } if value == "version")));
        let has_comments = text.lines().any(|l| l.trim_start().starts_with('#'));
        Ok((!only_version || has_comments).then_some(text))
    };
    run().map_err(|why| refused(CREDENTIALS, why))
}

/// 现在指向哪。钥匙按我们那条供应商里写的 `apiKeyEnv` 去凭证文件里找（用户在设置页里换过
/// 引用名也认得）；只在环境变量里的钥匙这里看不到，会显示成口令对不上。
pub fn inspect(patch: Option<&str>, credentials: Option<&str>) -> Seen {
    let root = patch.and_then(|t| yamlx::parse(t).ok().flatten());
    let seq = root.as_ref().filter(|n| matches!(n.kind, Kind::Seq(_)));
    let row = |r: Row| {
        seq.and_then(|s| find_row(s, r).ok().flatten())
            .map(|(_, n)| n)
    };
    let text = |n: Option<&Node>| {
        n.and_then(Node::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let ours = row(LLM_ROW).and_then(|n| walk(n, OURS));
    let first_model = ours
        .and_then(|p| p.value_of("models"))
        .and_then(|m| m.items().first())
        .and_then(|m| m.value_of("id"));
    let default = row(DEFAULT_ROW)
        .and_then(|n| n.value_of("config"))
        .filter(|c| c.str_of("provider") == Some(PROVIDER))
        .and_then(|c| c.value_of("model"));
    let key_ref =
        text(ours.and_then(|p| p.value_of("apiKeyEnv"))).unwrap_or_else(|| KEY_REF.into());
    let creds = credentials.and_then(|t| yamlx::parse(t).ok().flatten());
    let api_key = creds
        .as_ref()
        .and_then(|c| c.value_of("refs"))
        .and_then(|r| r.value_of(&key_ref));
    Seen {
        base_url: text(ours.and_then(|p| p.value_of("baseURL"))),
        model: text(default).or_else(|| text(first_model)),
        api_key: text(api_key),
    }
}
