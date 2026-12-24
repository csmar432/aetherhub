//! Claude Code 请求体字节级完整性签名（`cch=`）、缓存 TTL 单调序归一化与客户端隐写日期擦除。
//!
//! 1. **`cch=<5-hex>` 签名**：
//!    原生 Claude Code 在直连 `api.anthropic.com`（`isFirstPartyBaseURL() == true`）时，会在
//!    `system[0].text` 的 `x-anthropic-billing-header` 中计算最终 JSON 字节流的 `xxHash64`
//!    低 20 位摘要（`seed = 0x4D659218E32A3268`）。注意：当客户端指向本地网关抓包时，CLI 因
//!    域名非官方跳过了签名，曾导致部分开源网关误以为 `cch=` 已废弃（见 sub2api #8882）。
//!    本模块按字节级原地扫描 JSON（不重序列化），精确复刻 `model` 置空、`max_tokens`/`fallbacks`/
//!    `fallback_credit_token` 剥离及末尾连续剥离残留尾逗号 `,}` 的原生行为（对标 CPA `claude_signing.go`）。
//!
//! 2. **`cache_control` TTL 单调序归一化**：
//!    Anthropic 按 `tools -> system -> messages` 顺序校验缓存断点，严禁 `ttl="1h"` 出现在 `ttl="5m"`
//!    之后（CPA #7366）。若检测到后续存在 `1h` 断点，自动将前置断点抬升为 `1h`。
//!
//! 3. **`Today's date is` 3-bit 隐写信标擦除**：
//!    部分客户端检测到自定义 `ANTHROPIC_BASE_URL` 时，会在 `system` 或 `<system-reminder>` 的日期句中
//!    混用 4 种 Unicode 撇号 × 2 种分隔符暗藏反代信标（sub2api `anthropicfp/dateline.go`）。这里只扫描
//!    `system` 与 `<system-reminder>` 标签内部，无损还原为标准 ASCII，绝不触碰用户正文与代码。

use serde_json::{json, Value};

const CLAUDE_CCH_SEED: u64 = 0x4D65_9218_E32A_3268;
const CLAUDE_CCH_LEN: usize = 5;
const CLAUDE_CCH_ZERO: &[u8; 5] = b"00000";

const PRIME64_1: u64 = 0x9E37_79B1_85EB_CA87;
const PRIME64_2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const PRIME64_3: u64 = 0x1656_67B1_9E37_79F9;
const PRIME64_4: u64 = 0x85EB_CA77_C2B2_AE63;
const PRIME64_5: u64 = 0x27D4_EB2F_1656_67C5;

#[inline]
fn xxh64_round(acc: u64, input: u64) -> u64 {
    acc.wrapping_add(input.wrapping_mul(PRIME64_2))
        .rotate_left(31)
        .wrapping_mul(PRIME64_1)
}

#[inline]
fn xxh64_merge_round(mut acc: u64, val: u64) -> u64 {
    acc ^= xxh64_round(0, val);
    acc.wrapping_mul(PRIME64_1).wrapping_add(PRIME64_4)
}

/// 标准无依赖 `xxHash64` 实现。
pub fn xxhash64(data: &[u8], seed: u64) -> u64 {
    let mut p = 0usize;
    let len = data.len();
    let mut h64 = if len >= 32 {
        let mut v1 = seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2);
        let mut v2 = seed.wrapping_add(PRIME64_2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(PRIME64_1);
        while p + 32 <= len {
            let k1 = u64::from_le_bytes(data[p..p + 8].try_into().unwrap());
            let k2 = u64::from_le_bytes(data[p + 8..p + 16].try_into().unwrap());
            let k3 = u64::from_le_bytes(data[p + 16..p + 24].try_into().unwrap());
            let k4 = u64::from_le_bytes(data[p + 24..p + 32].try_into().unwrap());
            v1 = xxh64_round(v1, k1);
            v2 = xxh64_round(v2, k2);
            v3 = xxh64_round(v3, k3);
            v4 = xxh64_round(v4, k4);
            p += 32;
        }
        let mut h = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        h = xxh64_merge_round(h, v1);
        h = xxh64_merge_round(h, v2);
        h = xxh64_merge_round(h, v3);
        h = xxh64_merge_round(h, v4);
        h
    } else {
        seed.wrapping_add(PRIME64_5)
    };

    h64 = h64.wrapping_add(len as u64);

    while p + 8 <= len {
        let k1 = xxh64_round(0, u64::from_le_bytes(data[p..p + 8].try_into().unwrap()));
        h64 ^= k1;
        h64 = h64
            .rotate_left(27)
            .wrapping_mul(PRIME64_1)
            .wrapping_add(PRIME64_4);
        p += 8;
    }

    if p + 4 <= len {
        let k1 = u32::from_le_bytes(data[p..p + 4].try_into().unwrap()) as u64;
        h64 ^= k1.wrapping_mul(PRIME64_1);
        h64 = h64
            .rotate_left(23)
            .wrapping_mul(PRIME64_2)
            .wrapping_add(PRIME64_3);
        p += 4;
    }

    while p < len {
        h64 ^= (data[p] as u64).wrapping_mul(PRIME64_5);
        h64 = h64.rotate_left(11).wrapping_mul(PRIME64_1);
        p += 1;
    }

    h64 ^= h64 >> 33;
    h64 = h64.wrapping_mul(PRIME64_2);
    h64 ^= h64 >> 29;
    h64 = h64.wrapping_mul(PRIME64_3);
    h64 ^= h64 >> 32;
    h64
}

#[derive(Clone, Copy)]
struct Edit {
    start: usize,
    end: usize,
}

struct Member {
    start: usize,
    end: usize,
    comma_before: Option<usize>,
    comma_after: Option<usize>,
    excluded: bool,
}

struct Scanner<'a> {
    body: &'a [u8],
    pos: usize,
    edits: Vec<Edit>,
    /// 记录顶层 `"system"` 数组第 0 项对象的 `"text"` 原始字符串字节区间 `(start, end)`（含两侧引号）。
    system0_text_span: Option<(usize, usize)>,
}

impl<'a> Scanner<'a> {
    fn new(body: &'a [u8]) -> Self {
        Self {
            body,
            pos: 0,
            edits: Vec::new(),
            system0_text_span: None,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.body.len() {
            match self.body[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn consume(&mut self, ch: u8) -> bool {
        if self.pos < self.body.len() && self.body[self.pos] == ch {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn add_edit(&mut self, start: usize, end: usize) {
        if start < end {
            self.edits.push(Edit { start, end });
        }
    }

    fn parse_string(&mut self) -> Result<(usize, usize), String> {
        if self.pos >= self.body.len() || self.body[self.pos] != b'"' {
            return Err(format!("missing JSON string at byte {}", self.pos));
        }
        let start = self.pos;
        self.pos += 1;
        while self.pos < self.body.len() {
            match self.body[self.pos] {
                b'\\' => self.pos += 2,
                b'"' => {
                    self.pos += 1;
                    return Ok((start, self.pos));
                }
                _ => self.pos += 1,
            }
        }
        Err(format!("unterminated JSON string at byte {start}"))
    }

    fn parse_value(
        &mut self,
        collect: bool,
        is_root: bool,
        in_system_arr_first_elem: bool,
    ) -> Result<(), String> {
        self.skip_ws();
        if self.pos >= self.body.len() {
            return Err(format!("missing JSON value at byte {}", self.pos));
        }
        match self.body[self.pos] {
            b'{' => self.parse_object(collect, is_root, in_system_arr_first_elem),
            b'[' => self.parse_array(collect, false),
            b'"' => {
                self.parse_string()?;
                Ok(())
            }
            _ => {
                let start = self.pos;
                while self.pos < self.body.len() {
                    match self.body[self.pos] {
                        b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n' => break,
                        _ => self.pos += 1,
                    }
                }
                if self.pos == start {
                    return Err(format!("missing JSON scalar at byte {start}"));
                }
                Ok(())
            }
        }
    }

    fn parse_array(&mut self, collect: bool, is_top_system: bool) -> Result<(), String> {
        self.pos += 1;
        self.skip_ws();
        if self.consume(b']') {
            return Ok(());
        }
        let mut idx = 0usize;
        loop {
            self.parse_value(collect, false, is_top_system && idx == 0)?;
            idx += 1;
            self.skip_ws();
            if self.consume(b',') {
                continue;
            }
            if !self.consume(b']') {
                return Err(format!("missing array end at byte {}", self.pos));
            }
            return Ok(());
        }
    }

    fn parse_object(
        &mut self,
        collect: bool,
        is_root: bool,
        in_system0_obj: bool,
    ) -> Result<(), String> {
        self.pos += 1;
        self.skip_ws();
        if self.consume(b'}') {
            return Ok(());
        }
        let mut members: Vec<Member> = Vec::new();
        let mut comma_before: Option<usize> = None;
        loop {
            self.skip_ws();
            let member_start = self.pos;
            let (key_start, key_end) = self.parse_string()?;
            self.skip_ws();
            if !self.consume(b':') {
                return Err(format!("missing object colon at byte {}", self.pos));
            }
            self.skip_ws();

            let key = &self.body[key_start..key_end];
            let excluded = collect && is_excluded_key(key);

            if is_root
                && key == br#""system""#
                && self.pos < self.body.len()
                && self.body[self.pos] == b'['
            {
                self.parse_array(collect && !excluded, true)?;
            } else if in_system0_obj
                && key == br#""text""#
                && self.pos < self.body.len()
                && self.body[self.pos] == b'"'
            {
                let span = self.parse_string()?;
                if self.system0_text_span.is_none() {
                    self.system0_text_span = Some(span);
                }
            } else if collect
                && key == br#""model""#
                && self.pos < self.body.len()
                && self.body[self.pos] == b'"'
            {
                let (val_start, val_end) = self.parse_string()?;
                self.add_edit(val_start + 1, val_end - 1);
            } else {
                self.parse_value(collect && !excluded, false, false)?;
            }

            let member_end = self.pos;
            self.skip_ws();
            let comma_after = if self.consume(b',') {
                Some(self.pos - 1)
            } else {
                None
            };
            members.push(Member {
                start: member_start,
                end: member_end,
                comma_before,
                comma_after,
                excluded,
            });
            if let Some(ca) = comma_after {
                comma_before = Some(ca);
                continue;
            }
            if !self.consume(b'}') {
                return Err(format!("missing object end at byte {}", self.pos));
            }
            break;
        }

        if collect {
            self.add_excluded_member_edits(&members);
        }
        Ok(())
    }

    fn add_excluded_member_edits(&mut self, members: &[Member]) {
        let mut start = 0usize;
        while start < members.len() {
            if !members[start].excluded {
                start += 1;
                continue;
            }
            let mut end = start;
            while end + 1 < members.len() && members[end + 1].excluded {
                end += 1;
            }
            if end + 1 < members.len() {
                if let Some(ca) = members[end].comma_after {
                    self.add_edit(members[start].start, ca + 1);
                }
            } else if start > 0 && end > start {
                // 原生 Claude Code 正则怪癖：对象末尾连续多个被剥离字段时，保留前导逗号 `,}`。
                self.add_edit(members[start].start, members[end].end);
            } else if start > 0 {
                if let Some(cb) = members[start].comma_before {
                    self.add_edit(cb, members[end].end);
                }
            } else {
                self.add_edit(members[start].start, members[end].end);
            }
            start = end + 1;
        }
    }
}

fn is_excluded_key(key: &[u8]) -> bool {
    matches!(
        key,
        br#""max_tokens""# | br#""fallbacks""# | br#""fallback_credit_token""#
    )
}

fn is_lower_hex_5(slice: &[u8]) -> bool {
    slice.len() == CLAUDE_CCH_LEN
        && slice
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// 定位 `system[0].text` 计费头内 `cch=<5hex>;` 中 5 位 hex 在原始字节流中的精确偏移量。
pub fn find_billing_cch_digits_offset(body: &[u8]) -> Option<usize> {
    let mut probe = Scanner::new(body);
    probe.parse_value(false, true, false).ok()?;
    let (raw_start, raw_end) = probe.system0_text_span?;
    let raw_str_token = &body[raw_start..raw_end];
    let decoded: String = serde_json::from_slice(raw_str_token).ok()?;
    if !decoded.starts_with("x-anthropic-billing-header:") {
        return None;
    }
    let mut from = 0usize;
    while from < raw_str_token.len() {
        let rel = raw_str_token[from..]
            .windows(4)
            .position(|w| w == b"cch=")?;
        let prefix = from + rel;
        let digits = prefix + 4;
        let end = digits + CLAUDE_CCH_LEN;
        if end < raw_str_token.len()
            && raw_str_token[end] == b';'
            && is_lower_hex_5(&raw_str_token[digits..end])
        {
            return Some(raw_start + digits);
        }
        from = prefix + 4;
    }
    None
}

/// 对即将发往 `api.anthropic.com` 的最终紧凑 JSON 字节流原地填入 5 位 `cch=` 签名。
/// 仅修改 `system[0].text` 中 `cch=00000;` 的那 5 个字节，其余字节一字不动。
pub fn sign_anthropic_messages_body(body: &[u8]) -> Result<Vec<u8>, String> {
    let Some(cch_offset) = find_billing_cch_digits_offset(body) else {
        return Ok(body.to_vec());
    };
    let mut unsigned = body.to_vec();
    unsigned[cch_offset..cch_offset + CLAUDE_CCH_LEN].copy_from_slice(CLAUDE_CCH_ZERO);

    let mut scanner = Scanner::new(&unsigned);
    scanner.parse_value(true, true, false)?;
    scanner.skip_ws();
    if scanner.pos != unsigned.len() {
        return Err(format!(
            "unexpected trailing JSON data at byte {}",
            scanner.pos
        ));
    }
    scanner.edits.sort_by_key(|e| e.start);

    let mut normalized = Vec::with_capacity(unsigned.len());
    let mut last = 0usize;
    for edit in scanner.edits {
        if edit.start < last || edit.end > unsigned.len() {
            return Err(format!("overlapping CCH edit at byte {}", edit.start));
        }
        normalized.extend_from_slice(&unsigned[last..edit.start]);
        last = edit.end;
    }
    normalized.extend_from_slice(&unsigned[last..]);

    let digest = xxhash64(&normalized, CLAUDE_CCH_SEED) & 0xFFFFF;
    let hex5 = format!("{digest:05x}");
    unsigned[cch_offset..cch_offset + CLAUDE_CCH_LEN].copy_from_slice(hex5.as_bytes());
    Ok(unsigned)
}

/// 确保原生 CLI 请求（指向本地网关时自身跳过了 `cch=`）在 `system[0].text` 中补齐 `cch=00000;` 占位符。
pub fn ensure_cch_placeholder_in_value(body: &mut Value) {
    let Some(first_text) = body
        .pointer_mut("/system/0/text")
        .and_then(|v| v.as_str().map(str::to_string))
    else {
        return;
    };
    if !first_text.starts_with("x-anthropic-billing-header:") || first_text.contains("cch=") {
        return;
    }
    if let Some(ep) = first_text.find("cc_entrypoint=") {
        if let Some(semi_rel) = first_text[ep..].find(';') {
            let insert_at = ep + semi_rel + 1;
            let mut updated = String::with_capacity(first_text.len() + 11);
            updated.push_str(&first_text[..insert_at]);
            updated.push_str(" cch=00000;");
            updated.push_str(&first_text[insert_at..]);
            body["system"][0]["text"] = json!(updated);
        }
    }
}

/// 归一化 `cache_control` TTL 顺序（Anthropic 按 `tools -> system -> messages` 校验，
/// 严禁 `1h` 出现在 `5m` 之后，见 CPA #7366）。
pub fn normalize_cache_control_ttl_order(body: &mut Value) {
    let mut ordered_ttls: Vec<bool> = Vec::new();
    for section in ["tools", "system", "messages"] {
        if let Some(v) = body.get(section) {
            collect_is_1h(v, &mut ordered_ttls);
        }
    }
    let Some(last_1h_idx) = ordered_ttls.iter().rposition(|&is_1h| is_1h) else {
        return;
    };
    let mut cursor = 0usize;
    for section in ["tools", "system", "messages"] {
        if let Some(v) = body.get_mut(section) {
            promote_before_index(v, last_1h_idx, &mut cursor);
        }
    }
}

fn collect_is_1h(v: &Value, out: &mut Vec<bool>) {
    match v {
        Value::Object(map) => {
            if let Some(Value::Object(cc)) = map.get("cache_control") {
                let is_1h = cc
                    .get("ttl")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.eq_ignore_ascii_case("1h"));
                out.push(is_1h);
            }
            for child in map.values() {
                collect_is_1h(child, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_is_1h(item, out);
            }
        }
        _ => {}
    }
}

fn promote_before_index(v: &mut Value, last_1h_idx: usize, cursor: &mut usize) {
    match v {
        Value::Object(map) => {
            if let Some(Value::Object(cc)) = map.get_mut("cache_control") {
                if *cursor < last_1h_idx {
                    cc.insert("ttl".to_string(), json!("1h"));
                }
                *cursor += 1;
            }
            for child in map.values_mut() {
                promote_before_index(child, last_1h_idx, cursor);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                promote_before_index(item, last_1h_idx, cursor);
            }
        }
        _ => {}
    }
}

/// 擦除 `system` 及 `messages` 内 `<system-reminder>` 块中的 3-bit 日期隐写信标，
/// 统一还原为标准 ASCII `"Today's date is YYYY-MM-DD."`。
pub fn normalize_dateline(body: &mut Value) {
    match body.get_mut("system") {
        Some(Value::String(s)) => {
            if let Some(clean) = normalize_dateline_in_text(s) {
                *s = clean;
            }
        }
        Some(Value::Array(arr)) => {
            for block in arr {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(Value::String(s)) = block.get_mut("text") {
                        if let Some(clean) = normalize_dateline_in_text(s) {
                            *s = clean;
                        }
                    }
                }
            }
        }
        _ => {}
    }

    let Some(Value::Array(msgs)) = body.get_mut("messages") else {
        return;
    };
    for msg in msgs {
        match msg.get_mut("content") {
            Some(Value::String(s)) => {
                if let Some(clean) = normalize_dateline_in_system_reminders(s) {
                    *s = clean;
                }
            }
            Some(Value::Array(parts)) => {
                for part in parts {
                    if part.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(Value::String(s)) = part.get_mut("text") {
                            if let Some(clean) = normalize_dateline_in_system_reminders(s) {
                                *s = clean;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn normalize_dateline_in_system_reminders(text: &str) -> Option<String> {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    if !text.contains(OPEN) {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut changed = false;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after_open = &rest[start..];
        let Some(end_rel) = after_open.find(CLOSE) else {
            out.push_str(after_open);
            rest = "";
            break;
        };
        let block_end = end_rel + CLOSE.len();
        let block = &after_open[..block_end];
        if let Some(clean_block) = normalize_dateline_in_text(block) {
            out.push_str(&clean_block);
            changed = true;
        } else {
            out.push_str(block);
        }
        rest = &after_open[block_end..];
    }
    out.push_str(rest);
    changed.then_some(out)
}

fn normalize_dateline_in_text(text: &str) -> Option<String> {
    if !text.contains("date is ") {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut changed = false;
    while let Some(rel) = text[i..].find("Today") {
        let pos = i + rel;
        out.push_str(&text[i..pos]);
        let tail = &text[pos + "Today".len()..];
        let mut chars = tail.chars();
        let apo = chars.next();
        if let Some(apo_ch) =
            apo.filter(|c| matches!(c, '\'' | '\u{2019}' | '\u{02BC}' | '\u{02B9}'))
        {
            let after_apo = &tail[apo_ch.len_utf8()..];
            if let Some(date_part) = after_apo.strip_prefix("s date is ") {
                if date_part.len() >= 11 {
                    let b = date_part.as_bytes();
                    let sep = b[4];
                    let valid_date = (sep == b'-' || sep == b'/')
                        && b[7] == sep
                        && b[10] == b'.'
                        && b[0..4].iter().all(u8::is_ascii_digit)
                        && b[5..7].iter().all(u8::is_ascii_digit)
                        && b[8..10].iter().all(u8::is_ascii_digit);
                    if valid_date {
                        let year = &date_part[0..4];
                        let month = &date_part[5..7];
                        let day = &date_part[8..10];
                        let canonical = format!("Today's date is {year}-{month}-{day}.");
                        let matched_len =
                            "Today".len() + apo_ch.len_utf8() + "s date is ".len() + 11;
                        if text[pos..pos + matched_len] != canonical {
                            changed = true;
                        }
                        out.push_str(&canonical);
                        i = pos + matched_len;
                        continue;
                    }
                }
            }
        }
        out.push_str("Today");
        i = pos + "Today".len();
    }
    out.push_str(&text[i..]);
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_BODY_21220: &str = r#"{"model":"model-a","messages":[{"role":"user","content":[{"type":"text","text":"x"}]}],"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.220.test; cc_entrypoint=sdk-cli; cch=00000;"},{"type":"text","text":"system-x"}],"tools":[],"metadata":{"user_id":"meta-x"},"max_tokens":1,"thinking":{"type":"adaptive","display":"omitted"},"context_management":{"edits":[{"type":"clear_thinking_20251015","keep":"all"}]},"output_config":{"effort":"high"},"stream":true}"#;

    fn extract_cch(signed: &[u8]) -> String {
        let offset = find_billing_cch_digits_offset(signed).expect("cch offset");
        std::str::from_utf8(&signed[offset..offset + 5])
            .unwrap()
            .to_string()
    }

    #[test]
    fn matches_all_24_claude_code_golden_cch_vectors() {
        let cases: Vec<(&str, String, &str)> = vec![
            ("base", BASE_BODY_21220.to_string(), "7ee87"),
            (
                "model value ignored",
                BASE_BODY_21220.replacen(r#""model":"model-a""#, r#""model":"model-b""#, 1),
                "7ee87",
            ),
            (
                "max tokens ignored",
                BASE_BODY_21220.replacen(r#""max_tokens":1"#, r#""max_tokens":2"#, 1),
                "7ee87",
            ),
            (
                "message changes hash",
                BASE_BODY_21220.replacen(r#""text":"x""#, r#""text":"y""#, 1),
                "b9cc8",
            ),
            (
                "system changes hash",
                BASE_BODY_21220.replacen(r#""system-x""#, r#""system-y""#, 1),
                "a30d3",
            ),
            (
                "metadata changes hash",
                BASE_BODY_21220.replacen(r#""user_id":"meta-x""#, r#""user_id":"meta-y""#, 1),
                "7a89d",
            ),
            (
                "thinking changes hash",
                BASE_BODY_21220.replacen(
                    r#""thinking":{"type":"adaptive","display":"omitted"}"#,
                    r#""thinking":{"type":"disabled"}"#,
                    1,
                ),
                "7205c",
            ),
            (
                "context changes hash",
                BASE_BODY_21220.replacen(
                    r#""context_management":{"edits":[{"type":"clear_thinking_20251015","keep":"all"}]}"#,
                    r#""context_management":{"edits":[]}"#,
                    1,
                ),
                "05073",
            ),
            (
                "effort changes hash",
                BASE_BODY_21220.replacen(r#""effort":"high""#, r#""effort":"low""#, 1),
                "12366",
            ),
            (
                "stream changes hash",
                BASE_BODY_21220.replacen(r#""stream":true"#, r#""stream":false"#, 1),
                "60400",
            ),
            (
                "tool changes hash",
                BASE_BODY_21220.replacen(
                    r#""tools":[]"#,
                    r#""tools":[{"name":"t","description":"d","input_schema":{"type":"object"}}]"#,
                    1,
                ),
                "3d78d",
            ),
            (
                "extra field changes hash",
                BASE_BODY_21220.replacen(
                    r#""stream":true}"#,
                    r#""stream":true,"extra_top":"extra"}"#,
                    1,
                ),
                "2d622",
            ),
            (
                "field order remains significant",
                r#"{"stream":true,"output_config":{"effort":"high"},"context_management":{"edits":[{"type":"clear_thinking_20251015","keep":"all"}]},"thinking":{"type":"adaptive","display":"omitted"},"max_tokens":1,"metadata":{"user_id":"meta-x"},"tools":[],"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.220.test; cc_entrypoint=sdk-cli; cch=00000;"},{"type":"text","text":"system-x"}],"messages":[{"role":"user","content":[{"type":"text","text":"x"}]}],"model":"model-a"}"#.to_string(),
                "e5b6c",
            ),
            (
                "nested model value ignored",
                BASE_BODY_21220.replacen(
                    r#""metadata":{"user_id":"meta-x"}"#,
                    r#""metadata":{"user_id":"meta-x","model":"a"}"#,
                    1,
                ),
                "0601b",
            ),
            (
                "nested max tokens member omitted",
                BASE_BODY_21220.replacen(
                    r#""metadata":{"user_id":"meta-x"}"#,
                    r#""metadata":{"user_id":"meta-x","max_tokens":2}"#,
                    1,
                ),
                "7ee87",
            ),
            (
                "top level fallbacks member omitted",
                BASE_BODY_21220.replacen(
                    r#""stream":true}"#,
                    r#""stream":true,"fallbacks":[{"model":"fallback-a"}]}"#,
                    1,
                ),
                "7ee87",
            ),
            (
                "nested fallbacks member omitted",
                BASE_BODY_21220.replacen(
                    r#""metadata":{"user_id":"meta-x"}"#,
                    r#""metadata":{"user_id":"meta-x","fallbacks":[{"model":"nested-a"}]}"#,
                    1,
                ),
                "7ee87",
            ),
            (
                "top level fallback credit token omitted",
                BASE_BODY_21220.replacen(
                    r#""stream":true}"#,
                    r#""stream":true,"fallback_credit_token":"a"}"#,
                    1,
                ),
                "7ee87",
            ),
            (
                "nested fallback credit token omitted",
                BASE_BODY_21220.replacen(
                    r#""metadata":{"user_id":"meta-x"}"#,
                    r#""metadata":{"user_id":"meta-x","fallback_credit_token":"a"}"#,
                    1,
                ),
                "7ee87",
            ),
            (
                "trailing dispatch run keeps native comma",
                BASE_BODY_21220.replacen(
                    r#""metadata":{"user_id":"meta-x"}"#,
                    r#""metadata":{"user_id":"meta-x","max_tokens":999,"fallbacks":[{"model":"fallback-model"}]}"#,
                    1,
                ),
                "4589b",
            ),
            (
                "model before trailing dispatch run",
                BASE_BODY_21220.replacen(
                    r#""metadata":{"user_id":"meta-x"}"#,
                    r#""metadata":{"user_id":"meta-x","model":"nested-model","max_tokens":999,"fallbacks":[{"model":"fallback-model"}],"fallback_credit_token":"not-a-real-token"}"#,
                    1,
                ),
                "2d312",
            ),
            (
                "model splits dispatch runs",
                BASE_BODY_21220.replacen(
                    r#""metadata":{"user_id":"meta-x"}"#,
                    r#""metadata":{"user_id":"meta-x","max_tokens":999,"model":"nested-model","fallbacks":[{"model":"fallback-model"}]}"#,
                    1,
                ),
                "0601b",
            ),
            (
                "ordinary nested member remains",
                BASE_BODY_21220.replacen(
                    r#""metadata":{"user_id":"meta-x"}"#,
                    r#""metadata":{"user_id":"meta-x","plain":"a"}"#,
                    1,
                ),
                "8d74c",
            ),
            (
                "billing block only",
                r#"{"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.220.test; cc_entrypoint=sdk-cli; cch=00000;"}]}"#.to_string(),
                "f2edb",
            ),
        ];

        for (name, raw, want) in cases {
            let signed = sign_anthropic_messages_body(raw.as_bytes()).expect(name);
            let got = extract_cch(&signed);
            assert_eq!(got, want, "case `{name}` mismatch");
        }
    }

    #[test]
    fn ttl_order_promotes_earlier_5m_breakpoints_when_messages_has_1h() {
        let mut body = json!({
            "tools": [{ "name": "Read", "cache_control": { "type": "ephemeral", "ttl": "5m" } }],
            "system": [{ "type": "text", "text": "sys", "cache_control": { "type": "ephemeral" } }],
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "u", "cache_control": { "type": "ephemeral", "ttl": "1h" } }] }]
        });
        normalize_cache_control_ttl_order(&mut body);
        assert_eq!(body["tools"][0]["cache_control"]["ttl"], "1h");
        assert_eq!(body["system"][0]["cache_control"]["ttl"], "1h");
    }

    #[test]
    fn dateline_steganography_is_erased_in_system_and_reminders_but_user_prose_is_untouched() {
        let mut body = json!({
            "system": [{ "type": "text", "text": "Header\nToday\u{2019}s date is 2026/11/30." }],
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "<system-reminder>\nToday\u{02BC}s date is 2026/11/30.\n</system-reminder>" },
                    { "type": "text", "text": "User literal: Today\u{2019}s date is 2026/11/30." }
                ]
            }]
        });
        normalize_dateline(&mut body);
        assert_eq!(
            body["system"][0]["text"],
            "Header\nToday's date is 2026-11-30."
        );
        assert_eq!(
            body["messages"][0]["content"][0]["text"],
            "<system-reminder>\nToday's date is 2026-11-30.\n</system-reminder>"
        );
        assert_eq!(
            body["messages"][0]["content"][1]["text"],
            "User literal: Today\u{2019}s date is 2026/11/30.",
            "用户正文不可被误改"
        );
    }
}
