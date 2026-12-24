//! YAML 只动我们那几行。
//!
//! DeepSeek Harness 的配置是 YAML：profile 补丁层里有用户的注释和 `!!js` 表达式，凭证文件里有
//! 别家的钥匙。整份解析再序列化回去，等于替用户把文件重排一遍——注释、引号、`!!js` 全会走样。
//! 所以这里和 `toml_edit` 是一个思路：解析只为拿到每个节点在原文里的位置，改动是在原文上
//! 增删、替换那几行，其余字节原样留着。
//!
//! 调用方每改一处都要重新解析，并用 [`verify`] 和「照语义该变成的样子」逐节点比对：对不上
//! （缩进没对齐、撞上了没想到的写法）就拒绝写，原文件一字不动——宁可让人手动改，也不写出一份
//! 客户端读不了的配置。
//!
//! 只改块格式（缩进写法）的映射和序列；行内的 `{...}` / `[...]` 只认空的那种（模板里的 `[]`）。

use saphyr_parser::{Event, Parser, ScalarStyle};

/// 原文里的一个节点。位置都是字节偏移。
#[derive(Debug, Clone)]
pub struct Node {
    pub kind: Kind,
    /// 正文起点：标量含引号与标签；块集合是第一个子节点的起点；行内集合是左括号。
    pub start: usize,
    /// 正文终点（不含）：块集合取最后一个后代的终点；行内集合是右括号之后。
    pub end: usize,
    /// 起点所在列。块映射的列就是它每个键的缩进；块序列的列是 `-` 的位置。
    pub col: usize,
    /// `[...]` / `{...}` 这种行内写法。
    pub flow: bool,
}

#[derive(Debug, Clone)]
pub enum Kind {
    Scalar {
        value: String,
        plain: bool,
        tag: Option<String>,
    },
    Seq(Vec<Node>),
    Map(Vec<(Node, Node)>),
    Alias,
}

impl Node {
    pub fn as_str(&self) -> Option<&str> {
        match &self.kind {
            Kind::Scalar { value, .. } => Some(value),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(&self.kind, Kind::Scalar { value, plain: true, tag: None }
            if matches!(value.as_str(), "" | "~" | "null" | "Null" | "NULL"))
    }

    pub fn is_block_map(&self) -> bool {
        matches!(self.kind, Kind::Map(_)) && !self.flow
    }

    fn is_empty_flow_map(&self) -> bool {
        self.flow && matches!(&self.kind, Kind::Map(m) if m.is_empty())
    }

    pub fn entries(&self) -> &[(Node, Node)] {
        match &self.kind {
            Kind::Map(m) => m,
            _ => &[],
        }
    }

    pub fn items(&self) -> &[Node] {
        match &self.kind {
            Kind::Seq(s) => s,
            _ => &[],
        }
    }

    /// 映射里叫 `key` 的那一条。同一个键写了两遍的文件不碰：客户端自己读它时多半也会报错，
    /// 而我们改哪一条都可能是错的那条。
    pub fn get(&self, key: &str) -> Result<Option<&(Node, Node)>, String> {
        let mut hits = self
            .entries()
            .iter()
            .filter(|(k, _)| k.as_str() == Some(key));
        let first = hits.next();
        if hits.next().is_some() {
            return Err(format!("键 `{key}` 出现了不止一次"));
        }
        Ok(first)
    }

    /// 映射里 `key` 的值。
    pub fn value_of(&self, key: &str) -> Option<&Node> {
        self.get(key).ok().flatten().map(|(_, v)| v)
    }

    /// 映射里 `key` 的字符串值。
    pub fn str_of(&self, key: &str) -> Option<&str> {
        self.value_of(key).and_then(Node::as_str)
    }

    pub fn value(&self) -> V {
        if self.is_null() {
            return V::Null;
        }
        match &self.kind {
            Kind::Scalar { value, plain, tag } => V::Scalar {
                value: value.clone(),
                plain: *plain,
                tag: tag.clone(),
            },
            Kind::Seq(items) => V::Seq(items.iter().map(Node::value).collect()),
            Kind::Map(entries) => V::Map(
                entries
                    .iter()
                    .map(|(k, v)| (k.value(), v.value()))
                    .collect(),
            ),
            Kind::Alias => V::Alias,
        }
    }
}

/// 节点的语义：比对「改完的」和「该变成的」用。不记位置、不记块 / 行内写法。
#[derive(Debug, Clone, PartialEq)]
pub enum V {
    Null,
    Scalar {
        value: String,
        plain: bool,
        tag: Option<String>,
    },
    Seq(Vec<V>),
    Map(Vec<(V, V)>),
    Alias,
}

impl V {
    fn key_is(&self, key: &str) -> bool {
        matches!(self, V::Scalar { value, .. } if value == key)
    }

    pub fn get(&self, key: &str) -> Option<&V> {
        match self {
            V::Map(m) => m.iter().find(|(k, _)| k.key_is(key)).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut V> {
        match self {
            V::Map(m) => m.iter_mut().find(|(k, _)| k.key_is(key)).map(|(_, v)| v),
            _ => None,
        }
    }

    /// 设键：已有就连键带值换成我们写的样子，没有就追加在末尾——和 [`set_in`] 在原文上做的一致。
    pub fn set(&mut self, key: &str, value: V) {
        if !matches!(self, V::Map(_)) {
            *self = V::Map(Vec::new());
        }
        let V::Map(m) = self else { unreachable!() };
        match m.iter().position(|(k, _)| k.key_is(key)) {
            Some(i) => m[i] = (key_v(key), value),
            None => m.push((key_v(key), value)),
        }
    }

    pub fn remove(&mut self, key: &str) {
        if let V::Map(m) = self {
            m.retain(|(k, _)| !k.key_is(key));
        }
    }
}

/// 我们要写进去的值。
#[derive(Debug, Clone)]
pub enum Y {
    Str(String),
    Int(u64),
    Map(Vec<(String, Y)>),
    Seq(Vec<Y>),
}

impl Y {
    pub fn str(s: impl Into<String>) -> Y {
        Y::Str(s.into())
    }

    pub fn map(entries: Vec<(&str, Y)>) -> Y {
        Y::Map(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        )
    }

    pub fn to_v(&self) -> V {
        match self {
            Y::Str(s) => V::Scalar {
                value: s.clone(),
                plain: plain_ok(s),
                tag: None,
            },
            Y::Int(n) => V::Scalar {
                value: n.to_string(),
                plain: true,
                tag: None,
            },
            Y::Map(m) => V::Map(m.iter().map(|(k, v)| (key_v(k), v.to_v())).collect()),
            Y::Seq(s) => V::Seq(s.iter().map(Y::to_v).collect()),
        }
    }
}

fn key_v(key: &str) -> V {
    V::Scalar {
        value: key.to_string(),
        plain: plain_ok(key),
        tag: None,
    }
}

/// 能不加引号写的字串：字母开头、只含字母数字和 `_-./`，且不会被读成布尔 / 空值。
/// 冒号一律加引号（网址），省得撞上 `a: b` 这种歧义。
fn plain_ok(s: &str) -> bool {
    let Some(first) = s.chars().next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/'))
        && !matches!(
            s.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "y" | "n"
        )
}

/// 不能裸写的用 JSON 字串：它本身就是合法的 YAML 双引号标量。
fn scalar_text(s: &str) -> String {
    if plain_ok(s) {
        s.to_string()
    } else {
        serde_json::to_string(s).unwrap_or_else(|_| format!("'{}'", s.replace('\'', "''")))
    }
}

fn render_scalar(y: &Y) -> String {
    match y {
        Y::Str(s) => scalar_text(s),
        Y::Int(n) => n.to_string(),
        Y::Map(m) if m.is_empty() => "{}".into(),
        Y::Seq(s) if s.is_empty() => "[]".into(),
        // 非空集合不走这里。
        Y::Map(_) | Y::Seq(_) => String::new(),
    }
}

/// `key: value` 渲染成若干行：不带外层缩进、不带换行，子级每层两格。
pub fn render_entry(key: &str, value: &Y) -> Vec<String> {
    let head = scalar_text(key);
    match value {
        Y::Map(m) if !m.is_empty() => {
            let mut out = vec![format!("{head}:")];
            for (k, v) in m {
                out.extend(render_entry(k, v).into_iter().map(|l| format!("  {l}")));
            }
            out
        }
        Y::Seq(items) if !items.is_empty() => {
            let mut out = vec![format!("{head}:")];
            for item in items {
                out.extend(render_item(item).into_iter().map(|l| format!("  {l}")));
            }
            out
        }
        _ => vec![format!("{head}: {}", render_scalar(value))],
    }
}

/// 序列里的一项：`- …`。映射的第一个键跟在 `- ` 后面，其余键对齐到它。
pub fn render_item(value: &Y) -> Vec<String> {
    match value {
        Y::Map(m) if !m.is_empty() => {
            let mut out = Vec::new();
            for (k, v) in m {
                for line in render_entry(k, v) {
                    let prefix = if out.is_empty() { "- " } else { "  " };
                    out.push(format!("{prefix}{line}"));
                }
            }
            out
        }
        Y::Seq(items) if !items.is_empty() => {
            let mut out = Vec::new();
            for item in items {
                for line in render_item(item) {
                    let prefix = if out.is_empty() { "- " } else { "  " };
                    out.push(format!("{prefix}{line}"));
                }
            }
            out
        }
        _ => vec![format!("- {}", render_scalar(value))],
    }
}

/// 解析一份文档。没有内容（空文件 / 只有注释）是 `None`。不收多文档的文件。
pub fn parse(text: &str) -> Result<Option<Node>, String> {
    // saphyr 的位置按字符计；注释里常有中文，换成字节偏移才能切原文。
    let offsets: Vec<usize> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()))
        .collect();
    let byte = |idx: usize| offsets.get(idx).copied().unwrap_or(text.len());

    enum Frame {
        Seq {
            start: usize,
            col: usize,
            flow: bool,
            items: Vec<Node>,
        },
        Map {
            start: usize,
            col: usize,
            flow: bool,
            items: Vec<Node>,
        },
    }

    fn put(stack: &mut [Frame], root: &mut Option<Node>, node: Node) {
        match stack.last_mut() {
            Some(Frame::Seq { items, .. }) | Some(Frame::Map { items, .. }) => items.push(node),
            None => *root = Some(node),
        }
    }

    let mut stack: Vec<Frame> = Vec::new();
    let mut root: Option<Node> = None;
    let mut documents = 0;
    for event in Parser::new_from_str(text) {
        let (event, span) = event.map_err(|e| {
            format!(
                "第 {} 行第 {} 列：{}",
                e.marker().line(),
                e.marker().col() + 1,
                e.info()
            )
        })?;
        let (start, end) = (byte(span.start.index()), byte(span.end.index()));
        match event {
            Event::DocumentStart(_) => {
                documents += 1;
                if documents > 1 {
                    return Err("一个文件里有多份文档（`---`）".into());
                }
            }
            Event::Scalar(value, style, _, tag) => put(
                &mut stack,
                &mut root,
                Node {
                    kind: Kind::Scalar {
                        value: value.into_owned(),
                        plain: style == ScalarStyle::Plain,
                        tag: tag.map(|t| format!("{}{}", t.handle, t.suffix)),
                    },
                    start,
                    end,
                    col: span.start.col(),
                    flow: false,
                },
            ),
            Event::Alias(_) => put(
                &mut stack,
                &mut root,
                Node {
                    kind: Kind::Alias,
                    start,
                    end,
                    col: span.start.col(),
                    flow: false,
                },
            ),
            Event::SequenceStart(..) => stack.push(Frame::Seq {
                start,
                col: span.start.col(),
                flow: !span.is_empty(),
                items: Vec::new(),
            }),
            Event::MappingStart(..) => stack.push(Frame::Map {
                start,
                col: span.start.col(),
                flow: !span.is_empty(),
                items: Vec::new(),
            }),
            Event::SequenceEnd => {
                let Some(Frame::Seq {
                    start: s,
                    col,
                    flow,
                    items,
                }) = stack.pop()
                else {
                    return Err("序列没有正常收尾".into());
                };
                let last = items.last().map_or(s, |n| n.end);
                let node = Node {
                    kind: Kind::Seq(items),
                    start: s,
                    end: if flow { end } else { last },
                    col,
                    flow,
                };
                put(&mut stack, &mut root, node);
            }
            Event::MappingEnd => {
                let Some(Frame::Map {
                    start: s,
                    col,
                    flow,
                    items,
                }) = stack.pop()
                else {
                    return Err("映射没有正常收尾".into());
                };
                if items.len() % 2 != 0 {
                    return Err("映射的键值没有配对".into());
                }
                let last = items.last().map_or(s, |n| n.end);
                let mut pairs = Vec::with_capacity(items.len() / 2);
                let mut it = items.into_iter();
                while let (Some(k), Some(v)) = (it.next(), it.next()) {
                    pairs.push((k, v));
                }
                let node = Node {
                    kind: Kind::Map(pairs),
                    start: s,
                    end: if flow { end } else { last },
                    col,
                    flow,
                };
                put(&mut stack, &mut root, node);
            }
            _ => {}
        }
    }
    Ok(root)
}

/// 原文用的换行：Windows 上手改过的文件可能是 CRLF，加进去的行跟着它走。
fn newline(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn line_start(text: &str, pos: usize) -> usize {
    text[..pos].rfind('\n').map_or(0, |i| i + 1)
}

/// `pos` 所在那一行之后（越过换行）。已经在行首（块标量的终点就在下一行行首）就原地。
fn after_line(text: &str, pos: usize) -> usize {
    if pos > 0 && text.as_bytes()[pos - 1] == b'\n' {
        return pos;
    }
    text[pos..].find('\n').map_or(text.len(), |i| pos + i + 1)
}

/// 节点前面那一截是不是只有缩进。
fn blank_before(text: &str, pos: usize) -> bool {
    text[line_start(text, pos)..pos]
        .chars()
        .all(|c| c == ' ' || c == '\t')
}

/// 节点前面那一截是不是 `- `（序列项的第一个键）或纯缩进。
fn entry_start_ok(text: &str, pos: usize) -> bool {
    let lead = text[line_start(text, pos)..pos].trim();
    lead.is_empty() || lead == "-"
}

/// 在块集合末尾追加若干行（行里已带相对缩进），整体再缩进到集合的列。
fn append_lines(text: &str, node: &Node, lines: &[String]) -> String {
    let nl = newline(text);
    let at = after_line(text, node.end);
    let mut out = String::with_capacity(text.len() + 256);
    out.push_str(&text[..at]);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(nl);
    }
    for line in lines {
        out.push_str(&" ".repeat(node.col));
        out.push_str(line);
        out.push_str(nl);
    }
    out.push_str(&text[at..]);
    out
}

/// 把 `[from, to)` 换成若干行：第一行接在原位置（前面的缩进 / `- ` 原样留着），其余行缩进到
/// `col`。`to` 是 [`after_line`] 的结果，所以每行都补上换行。
fn replace_lines(text: &str, from: usize, to: usize, col: usize, lines: &[String]) -> String {
    let nl = newline(text);
    let mut out = String::with_capacity(text.len() + 256);
    out.push_str(&text[..from]);
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push_str(&" ".repeat(col));
        }
        out.push_str(line);
        out.push_str(nl);
    }
    out.push_str(&text[to..]);
    out
}

/// 在文件末尾追加若干顶格的行（没有内容的文件：空的 / 只有注释的）。
pub fn append_top(text: &str, lines: &[String]) -> String {
    let nl = newline(text);
    let mut out = text.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(nl);
    }
    for line in lines {
        out.push_str(line);
        out.push_str(nl);
    }
    out
}

/// 一个空的行内集合（`[]` / `{}`）换成块格式的若干行：第一行占它原来的位置，其余行缩进到它的列。
pub fn replace_flow(text: &str, node: &Node, lines: &[String]) -> Result<String, String> {
    if !node.flow {
        return Err("不是行内写法的集合".into());
    }
    let nl = newline(text);
    let mut out = String::with_capacity(text.len() + 256);
    out.push_str(&text[..node.start]);
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push_str(nl);
            out.push_str(&" ".repeat(node.col));
        }
        out.push_str(line);
    }
    out.push_str(&text[node.end..]);
    Ok(out)
}

/// 把一项追加到块序列末尾。
pub fn append_item(text: &str, seq: &Node, item: &Y) -> Result<String, String> {
    if !matches!(seq.kind, Kind::Seq(_)) || seq.flow {
        return Err("不是块格式的序列".into());
    }
    Ok(append_lines(text, seq, &render_item(item)))
}

/// 在 `map` 下沿 `path` 往下，把 `key` 设成 `value`：缺的层级补出来，已有的键连值整条换掉。
/// 只改一处，返回改好的全文。
pub fn set_in(
    text: &str,
    map: &Node,
    path: &[&str],
    key: &str,
    value: &Y,
) -> Result<String, String> {
    if !map.is_block_map() {
        return Err("不是块格式的映射".into());
    }
    let (name, rest) = match path.split_first() {
        Some((head, rest)) => (*head, rest),
        None => (key, &[][..]),
    };
    let wanted = if path.is_empty() {
        value.clone()
    } else {
        nest(rest, key, value)
    };
    match map.get(name)? {
        Some((k, v)) => {
            if !path.is_empty() {
                if v.is_block_map() {
                    return set_in(text, v, rest, key, value);
                }
                if !(v.is_null() || v.is_empty_flow_map()) {
                    return Err(if v.flow && matches!(v.kind, Kind::Map(_)) {
                        format!("`{name}` 是行内写法（`{{…}}`）")
                    } else {
                        format!("`{name}` 的值不是映射")
                    });
                }
            }
            if !entry_start_ok(text, k.start) {
                return Err(format!("`{name}` 的写法没法安全地改"));
            }
            Ok(replace_lines(
                text,
                k.start,
                after_line(text, v.end),
                k.col,
                &render_entry(name, &wanted),
            ))
        }
        None => Ok(append_lines(text, map, &render_entry(name, &wanted))),
    }
}

/// 和 [`set_in`] 同一个改动，落在语义树上。
pub fn v_set_in(map: &mut V, path: &[&str], key: &str, value: V) {
    let Some((name, rest)) = path.split_first() else {
        map.set(key, value);
        return;
    };
    // 非空的映射在原文里一定是块格式（行内的只认空的）：往里走，键原样留着。
    if matches!(map.get(name), Some(V::Map(m)) if !m.is_empty()) {
        if let Some(child) = map.get_mut(name) {
            v_set_in(child, rest, key, value);
        }
        return;
    }
    // 空值 / `{}` / 没有：原文里是整条重写，键也换成我们的写法。
    let mut fresh = V::Map(Vec::new());
    v_set_in(&mut fresh, rest, key, value);
    map.set(name, fresh);
}

/// `path` 一层层包住 `key: value`：`["a", "b"]` → `{a: {b: {key: value}}}`。
pub fn nest(path: &[&str], key: &str, value: &Y) -> Y {
    let leaf = Y::Map(vec![(key.to_string(), value.clone())]);
    path.iter()
        .rev()
        .fold(leaf, |acc, p| Y::Map(vec![(p.to_string(), acc)]))
}

/// 删掉块映射里的一条（连同它占的那几行）。键前面得是纯缩进：序列项的第一个键删了会把 `- `
/// 留成孤儿，这种不碰。
pub fn remove_entry(text: &str, k: &Node, v: &Node) -> Result<String, String> {
    if !blank_before(text, k.start) {
        return Err("这一条的写法没法安全地删".into());
    }
    let from = line_start(text, k.start);
    let to = after_line(text, v.end);
    Ok(format!("{}{}", &text[..from], &text[to..]))
}

/// 删掉块序列里的一项（连同它占的那几行）。
pub fn remove_item(text: &str, item: &Node) -> Result<String, String> {
    let from = line_start(text, item.start);
    if text[from..item.start].trim() != "-" {
        return Err("这一项的写法没法安全地删".into());
    }
    let to = after_line(text, item.end);
    Ok(format!("{}{}", &text[..from], &text[to..]))
}

/// 改完的文本解析出来必须和预期一模一样，否则这次改动作废。
pub fn verify(text: &str, expected: Option<&V>) -> Result<(), String> {
    let got = parse(text)?;
    let got = got.as_ref().map(Node::value);
    if got.as_ref() != expected {
        return Err("改完的结构和预期不一致".into());
    }
    Ok(())
}
