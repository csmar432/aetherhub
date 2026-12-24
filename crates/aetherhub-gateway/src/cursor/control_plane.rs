//! Cursor 零补丁控制面响应重写（`GetServerConfig` 与 `BootstrapStatsig`）。
//!
//! 当通过官方 `--test-backend-url=http://localhost:<port>` 启动 Cursor 时，Cursor 会把初始请求发往
//! 本地网关；但如果不改写下面两个控制面响应，对话流会中途脱轨：
//! 1. `ServerConfigService/GetServerConfig`：官方返回 `agent_url_config`（指向 `agent*.api5.cursor.sh`），
//!    Cursor 收到后会把后续 `agent.v1.AgentService/Run` 改回直连官方 `api5`；同时若 `http2_config`
//!    不是 `HTTP2_CONFIG_FORCE_BIDI_ENABLED`（枚举值 `4`），部分环境下会退回 HTTP/1.1。
//! 2. `AnalyticsService/BootstrapStatsig`：若 `agent_host_local_loop` 门控为 `true`，新版 Cursor
//!    会切入本地循环去调无状态的 `RunInference`（而非标准 `AgentService/Run` 双向流）。
//!
//! 这里的字段编号与枚举值核实自本机 Cursor 3.27.22 `workbench.desktop.main.js`：
//! - `aiserver.v1.GetServerConfigResponse`: `http2_config = 7` (`FORCE_BIDI_ENABLED = 4`), `agent_url_config = 27`
//! - `aiserver.v1.AgentUrlConfig`: `agent_url = 1`, `agentn_url = 2`, `local_loop_inference_url = 3`
//! - `aiserver.v1.BootstrapStatsigResponse`: `config = 1` (JSON 字符串), `generated_at_ms = 2`

use base64::Engine as _;
use bytes::{BufMut, Bytes, BytesMut};
use sha2::{Digest, Sha256};

/// `aiserver.v1.Http2Config::HTTP2_CONFIG_FORCE_BIDI_ENABLED`
pub const HTTP2_FORCE_BIDI_ENABLED: u64 = 4;

const FIELD_HTTP2_CONFIG: u32 = 7;
const FIELD_AGENT_URL_CONFIG: u32 = 27;

const STATSIG_LOCAL_LOOP_GATE: &str = "agent_host_local_loop";

/// 判断给定 JWT 是否由本机 Nexus 签发（免登占位 / 子密钥 JWT），而非 Cursor 官方签发的真实会话令牌。
pub fn is_nexus_issued_jwt(jwt: &str) -> bool {
    let Some(payload_b64) = jwt.split('.').nth(1) else {
        return false;
    };
    let Ok(bytes) =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload_b64.trim_end_matches('='))
    else {
        return false;
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    val.get("iss").and_then(|v| v.as_str()) == Some("nexus")
        || val.get("email").and_then(|v| v.as_str()) == Some("relay@nexus.local")
}

/// 判断路径是否为 `GetServerConfig`。
pub fn is_server_config_path(path: &str) -> bool {
    path.to_ascii_lowercase()
        .contains("aiserver.v1.serverconfigservice/getserverconfig")
}

/// 判断路径是否为 `BootstrapStatsig`。
pub fn is_statsig_bootstrap_path(path: &str) -> bool {
    path.to_ascii_lowercase()
        .contains("aiserver.v1.analyticsservice/bootstrapstatsig")
}

/// 判断该 Connect-RPC 路径是否属于需要走号池凭证替换或 Mesh 加密隧道的官方认证服务。
///
/// 免登占位模式（`relay@nexus.local`）、云端 `aetherhubd` 子密钥 JWT 模式（`iss: "nexus"`）以及
/// Mesh 远端出借模式下，本地客户端本身不持有任何官方有效 WorkOS JWT；因此除纯匿名分析上报外，
/// 模型目录、代码库索引（`@Codebase`）、`Cmd+K`、FastApply、Tab 补全与 Agent 会话流都必须纳入号池换票范围，
/// 防止将本机占位或自签 JWT 裸透传给 `api2.cursor.sh` 触发 HTTP 401。
pub fn is_relay_target_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("agent.v1.")
        || lower.contains("backgroundcomposerservice")
        || lower.contains("inferenceservice/")
        || lower.contains("bidiservice/")
        || lower.contains("chatservice")
        || lower.contains("aiservice/")
        || lower.contains("cmdkservice/")
        || lower.contains("fastapplyservice/")
        || lower.contains("speculativeedits")
        || lower.contains("repositoryservice/")
        || lower.contains("cppservice/")
        || lower.contains("dashboardservice/")
        || lower.contains("mcpservice/")
}

/// 判断该路径是否属于实际消耗模型额度的主推理轮次（用于子密钥 RPM 限速、按次计费与请求账本落库，
/// 避免 `GetServerConfig`、`AvailableModels`、代码库握手同步或 `BidiAppend` 工具回执重复扣费）。
pub fn is_billable_inference_path(path: &str) -> bool {
    let lower = path
        .split('?')
        .next()
        .unwrap_or(path)
        .trim_end_matches('/')
        .to_ascii_lowercase();
    lower.ends_with("/agent.v1.agentservice/run")
        || lower.ends_with("/agent.v1.agentservice/runsse")
        || lower.contains("inferenceservice/stream")
        || lower.contains("inferenceservice/runinference")
        || lower.contains("chatservice/stream")
        || lower.contains("aiservice/streamunifiedchat")
        || lower.contains("aiservice/streamchat")
        || lower.contains("aiservice/streamedit")
        || lower.contains("cmdkservice/stream")
}

/// 编码 `aiserver.v1.AgentUrlConfig { agent_url: base, agentn_url: base, local_loop_inference_url: base }`。
fn encode_agent_url_config(local_base_url: &str) -> Vec<u8> {
    let b = local_base_url.as_bytes();
    let mut out = Vec::with_capacity((b.len() + 4) * 3);
    for field_no in [1u32, 2, 3] {
        push_tag(&mut out, field_no, 2);
        push_varint(&mut out, b.len() as u64);
        out.extend_from_slice(b);
    }
    out
}

/// 改写 `GetServerConfigResponse`（兼容裸 Protobuf 与 Connect-RPC 5 字节信封，同时兼容 JSON 编码）。
///
/// 在 Protobuf 线格式顶层无损扫描，保留上游下发的全部未知字段（如索引密钥、迁移配置等），
/// 仅替换 `http2_config (7) = 4` 与 `agent_url_config (27) = local_base_url`。
pub fn rewrite_server_config_body(
    raw: &[u8],
    content_type: Option<&str>,
    local_base_url: &str,
) -> Bytes {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    if ct.contains("json") {
        if let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(raw) {
            if rewrite_server_config_json(&mut val, local_base_url) {
                if let Ok(encoded) = serde_json::to_vec(&val) {
                    return Bytes::from(encoded);
                }
            }
        }
    }

    let (framed, inner) = unwrap_unary_connect(raw);
    if framed {
        if ct.contains("json") {
            if let Ok(mut val) = serde_json::from_slice::<serde_json::Value>(inner) {
                let _ = rewrite_server_config_json(&mut val, local_base_url);
                if let Ok(encoded) = serde_json::to_vec(&val) {
                    return wrap_unary_connect(&encoded);
                }
            }
        }
        let rewritten = rewrite_server_config_proto(inner, local_base_url);
        wrap_unary_connect(&rewritten)
    } else {
        Bytes::from(rewrite_server_config_proto(raw, local_base_url))
    }
}

pub fn rewrite_server_config_json(val: &mut serde_json::Value, local_base_url: &str) -> bool {
    let Some(obj) = val.as_object_mut() else {
        return false;
    };
    obj.insert(
        "http2Config".to_string(),
        serde_json::Value::String("HTTP2_CONFIG_FORCE_BIDI_ENABLED".to_string()),
    );
    let url_cfg = serde_json::json!({
        "agentUrl": local_base_url,
        "agentnUrl": local_base_url,
        "localLoopInferenceUrl": local_base_url,
    });
    if obj.contains_key("agent_url_config") {
        obj.insert("agent_url_config".to_string(), url_cfg);
    } else {
        obj.insert("agentUrlConfig".to_string(), url_cfg);
    }
    true
}

pub fn rewrite_server_config_proto(proto_bytes: &[u8], local_base_url: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(proto_bytes.len() + 128);
    if let Some(fields) = split_proto_fields(proto_bytes) {
        for f in fields {
            if f.field_no == FIELD_HTTP2_CONFIG || f.field_no == FIELD_AGENT_URL_CONFIG {
                continue;
            }
            out.extend_from_slice(f.raw);
        }
    } else {
        // 如果上游传了非空但异常的字节，原样保留前缀再追加新字段（protobuf 后出现的值覆盖单值字段）。
        out.extend_from_slice(proto_bytes);
    }

    // 写入 field 7: http2_config = 4 (FORCE_BIDI_ENABLED)
    push_tag(&mut out, FIELD_HTTP2_CONFIG, 0);
    push_varint(&mut out, HTTP2_FORCE_BIDI_ENABLED);

    // 写入 field 27: agent_url_config
    let url_cfg = encode_agent_url_config(local_base_url);
    push_tag(&mut out, FIELD_AGENT_URL_CONFIG, 2);
    push_varint(&mut out, url_cfg.len() as u64);
    out.extend_from_slice(&url_cfg);
    out
}

/// Statsig 客户端会对 gate 名字做三种格式查找：原名、DJB2 十进制字符串、SHA-256 标准 Base64。
pub fn statsig_gate_keys(gate: &str) -> [String; 3] {
    let mut djb2: i32 = 0;
    for ch in gate.chars() {
        djb2 = djb2
            .wrapping_shl(5)
            .wrapping_sub(djb2)
            .wrapping_add(ch as i32);
    }
    // Statsig JS SDK 的 DJB2 对最终结果取无符号 32 位十进制（`>>> 0`）或有符号，这里同时覆盖常见无符号表示：
    let djb2_unsigned = (djb2 as u32).to_string();
    let sha_b64 = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(gate.as_bytes()));
    [gate.to_string(), djb2_unsigned, sha_b64]
}

/// 把 Statsig JSON 配置字符串里的 `agent_host_local_loop` 置为 `false`。
pub fn disable_local_loop_in_statsig_json(config_json: &str) -> Option<String> {
    let mut root: serde_json::Value = serde_json::from_str(config_json).ok()?;
    let keys = statsig_gate_keys(STATSIG_LOCAL_LOOP_GATE);
    // 也兼容带符号 DJB2 键
    let mut signed_djb2: i32 = 0;
    for ch in STATSIG_LOCAL_LOOP_GATE.chars() {
        signed_djb2 = signed_djb2
            .wrapping_shl(5)
            .wrapping_sub(signed_djb2)
            .wrapping_add(ch as i32);
    }
    let signed_str = signed_djb2.to_string();

    let mut touched = false;
    if let Some(obj) = root.as_object_mut() {
        for section in ["feature_gates", "featureGates"] {
            if let Some(gates) = obj.get_mut(section).and_then(|v| v.as_object_mut()) {
                for key in keys.iter().chain(std::iter::once(&signed_str)) {
                    if let Some(entry) = gates.get_mut(key) {
                        if entry.is_boolean() {
                            *entry = serde_json::Value::Bool(false);
                            touched = true;
                        } else if let Some(eobj) = entry.as_object_mut() {
                            eobj.insert("value".to_string(), serde_json::Value::Bool(false));
                            touched = true;
                        }
                    }
                }
            }
        }
    }
    touched.then(|| serde_json::to_string(&root).ok()).flatten()
}

/// 改写 `BootstrapStatsigResponse`（兼容裸 Protobuf、Connect-RPC 信封与 JSON）。
pub fn rewrite_statsig_bootstrap_body(raw: &[u8], content_type: Option<&str>) -> Bytes {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    if ct.contains("json") {
        if let Ok(mut outer) = serde_json::from_slice::<serde_json::Value>(raw) {
            if let Some(cfg_str) = outer.get("config").and_then(|v| v.as_str()) {
                if let Some(updated) = disable_local_loop_in_statsig_json(cfg_str) {
                    outer["config"] = serde_json::Value::String(updated);
                    if let Ok(vec) = serde_json::to_vec(&outer) {
                        return Bytes::from(vec);
                    }
                }
            }
        }
    }

    let (framed, inner) = unwrap_unary_connect(raw);
    if let Some(rewritten) = rewrite_statsig_proto(inner) {
        if framed {
            wrap_unary_connect(&rewritten)
        } else {
            Bytes::from(rewritten)
        }
    } else {
        Bytes::copy_from_slice(raw)
    }
}

fn rewrite_statsig_proto(proto_bytes: &[u8]) -> Option<Vec<u8>> {
    let fields = split_proto_fields(proto_bytes)?;
    let mut changed = false;
    let mut out = Vec::with_capacity(proto_bytes.len());
    for f in fields {
        if f.field_no == 1 && f.wire_type == 2 {
            if let Some(s) = f.len_delimited.and_then(|b| std::str::from_utf8(b).ok()) {
                if let Some(updated) = disable_local_loop_in_statsig_json(s) {
                    push_tag(&mut out, 1, 2);
                    push_varint(&mut out, updated.len() as u64);
                    out.extend_from_slice(updated.as_bytes());
                    changed = true;
                    continue;
                }
            }
        }
        out.extend_from_slice(f.raw);
    }
    changed.then_some(out)
}

fn unwrap_unary_connect(raw: &[u8]) -> (bool, &[u8]) {
    if raw.len() >= 5 && raw[0] == 0 {
        let len = u32::from_be_bytes([raw[1], raw[2], raw[3], raw[4]]) as usize;
        if len + 5 == raw.len() {
            return (true, &raw[5..]);
        }
    }
    (false, raw)
}

fn wrap_unary_connect(inner: &[u8]) -> Bytes {
    let mut buf = BytesMut::with_capacity(5 + inner.len());
    buf.put_u8(0);
    buf.put_u32(inner.len() as u32);
    buf.extend_from_slice(inner);
    buf.freeze()
}

struct ProtoField<'a> {
    field_no: u32,
    wire_type: u8,
    raw: &'a [u8],
    len_delimited: Option<&'a [u8]>,
}

fn split_proto_fields(buf: &[u8]) -> Option<Vec<ProtoField<'_>>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < buf.len() {
        let start = i;
        let (tag, next) = read_varint(buf, i)?;
        i = next;
        let field_no = (tag >> 3) as u32;
        let wire_type = (tag & 0x07) as u8;
        if field_no == 0 {
            return None;
        }
        let mut len_delimited = None;
        match wire_type {
            0 => {
                let (_, n2) = read_varint(buf, i)?;
                i = n2;
            }
            1 => {
                if i + 8 > buf.len() {
                    return None;
                }
                i += 8;
            }
            2 => {
                let (len, n2) = read_varint(buf, i)?;
                let len = len as usize;
                if n2 + len > buf.len() {
                    return None;
                }
                len_delimited = Some(&buf[n2..n2 + len]);
                i = n2 + len;
            }
            5 => {
                if i + 4 > buf.len() {
                    return None;
                }
                i += 4;
            }
            _ => return None,
        }
        out.push(ProtoField {
            field_no,
            wire_type,
            raw: &buf[start..i],
            len_delimited,
        });
    }
    Some(out)
}

fn read_varint(buf: &[u8], mut i: usize) -> Option<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while i < buf.len() && shift < 64 {
        let b = buf[i];
        i += 1;
        val |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some((val, i));
        }
        shift += 7;
    }
    None
}

fn push_tag(out: &mut Vec<u8>, field_no: u32, wire_type: u8) {
    push_varint(out, (u64::from(field_no) << 3) | u64::from(wire_type));
}

fn push_varint(out: &mut Vec<u8>, mut val: u64) {
    loop {
        if val < 0x80 {
            out.push(val as u8);
            break;
        }
        out.push(((val & 0x7f) as u8) | 0x80);
        val >>= 7;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    #[derive(Clone, PartialEq, Message)]
    struct TestAgentUrlConfig {
        #[prost(string, tag = "1")]
        agent_url: String,
        #[prost(string, tag = "2")]
        agentn_url: String,
        #[prost(string, tag = "3")]
        local_loop_inference_url: String,
    }

    #[derive(Clone, PartialEq, Message)]
    struct TestServerConfig {
        #[prost(string, tag = "6")]
        config_version: String,
        #[prost(int32, tag = "7")]
        http2_config: i32,
        #[prost(message, optional, tag = "27")]
        agent_url_config: Option<TestAgentUrlConfig>,
    }

    #[derive(Clone, PartialEq, Message)]
    struct TestStatsigResponse {
        #[prost(string, tag = "1")]
        config: String,
        #[prost(uint64, tag = "2")]
        generated_at_ms: u64,
    }

    #[test]
    fn server_config_rewrite_preserves_other_fields_and_pins_h2_and_local_agent_urls() {
        let orig = TestServerConfig {
            config_version: "v42-keep-me".into(),
            http2_config: 1, // FORCE_ALL_DISABLED
            agent_url_config: Some(TestAgentUrlConfig {
                agent_url: "https://agent.api5.cursor.sh".into(),
                agentn_url: "https://agentn.api5.cursor.sh".into(),
                local_loop_inference_url: "https://api2.cursor.sh".into(),
            }),
        };
        let framed = wrap_unary_connect(&orig.encode_to_vec());
        let out = rewrite_server_config_body(
            &framed,
            Some("application/connect+proto"),
            "http://localhost:8787",
        );
        let (was_framed, inner) = unwrap_unary_connect(&out);
        assert!(was_framed);
        let decoded = TestServerConfig::decode(inner).unwrap();
        assert_eq!(decoded.config_version, "v42-keep-me");
        assert_eq!(decoded.http2_config, 4);
        let urls = decoded.agent_url_config.unwrap();
        assert_eq!(urls.agent_url, "http://localhost:8787");
        assert_eq!(urls.agentn_url, "http://localhost:8787");
        assert_eq!(urls.local_loop_inference_url, "http://localhost:8787");
    }

    #[test]
    fn statsig_bootstrap_rewrite_disables_local_loop_across_plain_djb2_and_sha256_keys() {
        let keys = statsig_gate_keys("agent_host_local_loop");
        let cfg_json = serde_json::json!({
            "feature_gates": {
                keys[0].clone(): { "value": true, "rule_id": "r1" },
                keys[1].clone(): { "value": true },
                keys[2].clone(): true,
                "other_gate": { "value": true }
            }
        })
        .to_string();

        let resp = TestStatsigResponse {
            config: cfg_json,
            generated_at_ms: 1_760_000_000_000,
        };
        let framed = wrap_unary_connect(&resp.encode_to_vec());
        let out = rewrite_statsig_bootstrap_body(&framed, Some("application/connect+proto"));
        let (_, inner) = unwrap_unary_connect(&out);
        let decoded = TestStatsigResponse::decode(inner).unwrap();
        assert_eq!(decoded.generated_at_ms, 1_760_000_000_000);

        let v: serde_json::Value = serde_json::from_str(&decoded.config).unwrap();
        assert_eq!(v["feature_gates"][&keys[0]]["value"], false);
        assert_eq!(v["feature_gates"][&keys[0]]["rule_id"], "r1");
        assert_eq!(v["feature_gates"][&keys[1]]["value"], false);
        assert_eq!(v["feature_gates"][&keys[2]], false);
        assert_eq!(v["feature_gates"]["other_gate"]["value"], true);
    }

    #[test]
    fn distinguishes_relay_authenticated_services_from_billable_inference_rpcs() {
        for relay_only in [
            "/aiserver.v1.AiService/AvailableModels",
            "/agent.v1.AgentService/GetUsableModels",
            "/aiserver.v1.RepositoryService/SyncMerkleSubtreeV2",
            "/aiserver.v1.FastApplyService/StreamApply",
            "/aiserver.v1.CppService/StreamCpp",
            "/aiserver.v1.BidiService/BidiAppend",
            "/aiserver.v1.McpService/GetServers",
        ] {
            assert!(
                is_relay_target_path(relay_only),
                "{relay_only} must use pooled Cursor credentials"
            );
            assert!(
                !is_billable_inference_path(relay_only),
                "{relay_only} must NOT trigger per-turn inference billing or RPM"
            );
        }

        for billable in [
            "/agent.v1.AgentService/Run",
            "/agent.v1.AgentService/RunSSE",
            "/aiserver.v1.InferenceService/Stream",
            "/aiserver.v1.CmdKService/StreamCmdK",
            "/aiserver.v1.AiService/StreamEdit",
        ] {
            assert!(is_relay_target_path(billable));
            assert!(
                is_billable_inference_path(billable),
                "{billable} must be billed as an inference turn"
            );
        }

        assert!(!is_relay_target_path(
            "/aiserver.v1.AnalyticsService/BootstrapStatsig"
        ));
    }
}
