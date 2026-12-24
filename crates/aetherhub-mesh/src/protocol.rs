//! Nexus Mesh 反向隧道多路复用传输帧协议。

use bytes::{Buf, BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use std::io;

pub const MAGIC: [u8; 4] = *b"NXMS";
pub const PROTOCOL_VERSION: u8 = 1;

/// 出借隧道经 HTTP(S) 升级建立时用的路径与协议名（`Upgrade` 头的值）。客户端与 Broker 必须一致。
pub const TUNNEL_UPGRADE_PATH: &str = "/v2/mesh/tunnel";
pub const TUNNEL_UPGRADE_PROTOCOL: &str = "nexus-tunnel/2";
/// 全双工加密 RPC（如 Cursor `AgentService/Run` 双向流）经 HTTP(S) 升级建立时用的协议名。
pub const RPC_UPGRADE_PROTOCOL: &str = "nexus-rpc/2";

pub type StreamId = u64;

/// 隧道帧可以跑在任何双向字节流上：裸 TCP、TLS，或者 HTTP 升级之后的连接。
pub trait Duplex: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}

impl<T> Duplex for T where T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}

/// 工具调用传输对象 (兼容 Claude Code / Agent 子代理派发等高级能力)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallWire {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// 反向隧道帧定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum TunnelFrame {
    /// 握手认证帧（建立连接后发送的首帧）
    Handshake {
        node_id: String,
        token: Option<String>,
        role: String,
        client_version: String,
        #[serde(default)]
        device_name: Option<String>,
        /// 本机长期公钥（十六进制）。`node_id` 必须是它的哈希。旧版客户端不带，Broker 会拒绝。
        #[serde(default)]
        pubkey: Option<String>,
    },
    /// Broker 出的题：证明你真的持有 `node_id` 对应的私钥。
    HandshakeChallenge { nonce: String, broker_key: String },
    /// 出借方的回答（一条 Noise_X 握手消息，十六进制）。
    HandshakeProof { proof: String },
    /// 握手回执
    HandshakeAck {
        success: bool,
        node_id: String,
        error: Option<String>,
    },
    /// 出借方登记配对码。`reg_mac` 用配对码派生的密钥签名，Broker 改不了里面的任何字段。
    PairRegister {
        lookup_id: String,
        pubkey: String,
        device_name: String,
        channels: Vec<String>,
        models: Vec<String>,
        expires_at: i64,
        reg_mac: String,
        #[serde(default)]
        max_uses: Option<u32>,
        #[serde(default)]
        ttl_secs: Option<u64>,
    },
    PairRegisterAck {
        lookup_id: String,
        ok: bool,
        error: Option<String>,
    },
    /// 使用方确认配对（由 Broker 转给出借方）。
    PairConfirm {
        req_id: u64,
        lookup_id: String,
        consumer_pubkey: String,
        consumer_name: String,
        confirm_mac: String,
    },
    PairConfirmAck {
        req_id: u64,
        ok: bool,
        error: Option<String>,
        ack_mac: Option<String>,
    },
    /// 端到端加密的数据：请求或回复的密文字节。Broker 只转发，看不懂内容。
    /// `fin` 表示这个方向的数据到此结束。
    Sealed {
        stream_id: StreamId,
        #[serde(with = "base64_payload")]
        data: Bytes,
        fin: bool,
    },
    /// 端到端加密的全双工流式字节（双向流式 RPC，如 Cursor `AgentService/Run`）。
    /// 与 `Sealed`（等整包请求收齐再执行）不同，每一帧到达立即流式解密推进。
    SealedStream {
        stream_id: StreamId,
        #[serde(with = "base64_payload")]
        data: Bytes,
        fin: bool,
    },
    /// 请求通过 Provider 网卡向指定主机和端口建立出站 TCP 连接
    Connect {
        stream_id: StreamId,
        host: String,
        port: u16,
    },
    /// 出站 TCP 建立结果反馈
    Connected {
        stream_id: StreamId,
        success: bool,
        error: Option<String>,
    },
    /// 数据承载帧 (传输原始加密的 TLS 字节流)
    Data {
        stream_id: StreamId,
        #[serde(with = "base64_payload")]
        data: Bytes,
    },
    /// RFC 5.0: 调用特定 Channel（由 Provider 本地锁死目标端点，阻断 SSRF）
    Invoke {
        stream_id: StreamId,
        channel_id: String,
        model: String,
        payload_json: String,
    },
    /// 流式文本 Delta
    Delta {
        stream_id: StreamId,
        text: String,
        is_thinking: bool,
    },
    /// 流式完成
    Finish {
        stream_id: StreamId,
        total_tokens: Option<u32>,
        finish_reason: Option<String>,
        #[serde(default)]
        tool_calls: Option<Vec<ToolCallWire>>,
        #[serde(default)]
        thinking_signature: Option<String>,
    },
    /// 推理错误（如本地抢占、权限不足）
    Error {
        stream_id: StreamId,
        code: String,
        message: String,
    },
    /// 关闭指定虚拟流
    Close {
        stream_id: StreamId,
        reason: Option<String>,
    },
    /// 心跳保活探测
    Ping { timestamp: u64 },
    /// 心跳回执
    Pong { timestamp: u64 },
    /// 本版本不认识的帧。对端可能是更新的版本：跳过它，不要因此断开连接。
    #[serde(other)]
    Unknown,
}

mod base64_payload {
    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine;
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(data: &Bytes, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let encoded = BASE64.encode(data);
        serializer.serialize_str(&encoded)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Bytes, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        let decoded = BASE64.decode(s).map_err(serde::de::Error::custom)?;
        Ok(Bytes::from(decoded))
    }
}

impl TunnelFrame {
    /// 序列化为带有 [NXMS 魔数 (4B)][版本 (1B)][载荷长度 (4B)] 前缀的安全字节流。
    pub fn encode(&self) -> io::Result<Bytes> {
        let json_bytes =
            serde_json::to_vec(self).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let len = json_bytes.len() as u32;
        let mut buf = BytesMut::with_capacity(9 + json_bytes.len());
        buf.put_slice(&MAGIC);
        buf.put_u8(PROTOCOL_VERSION);
        buf.put_u32(len);
        buf.put_slice(&json_bytes);
        Ok(buf.freeze())
    }

    /// 从缓冲区解码一个完整帧。
    /// 内置魔数与版本检查，非协议杂音或恶意探测会在 4 字节内立即报错并熔断。
    pub fn decode(src: &mut BytesMut) -> io::Result<Option<Self>> {
        if src.len() < 9 {
            return Ok(None);
        }

        // 校验 Magic 4 字节
        if src[0..4] != MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("非法协议魔数: {:?}", &src[0..4]),
            ));
        }

        // 校验协议版本
        let version = src[4];
        if version != PROTOCOL_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("协议版本不匹配: 期望 {PROTOCOL_VERSION}, 收到 {version}"),
            ));
        }

        let length = u32::from_be_bytes([src[5], src[6], src[7], src[8]]) as usize;
        if length > 16 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("帧长度 {length} 超过 16MB 安全上限"),
            ));
        }
        if src.len() < 9 + length {
            return Ok(None);
        }

        src.advance(9);
        let frame_bytes = src.split_to(length);
        match serde_json::from_slice::<TunnelFrame>(&frame_bytes) {
            Ok(frame) => Ok(Some(frame)),
            // 帧边界是对的（长度已经消费掉了），只是内容这个版本读不懂：
            // 可能是更新版本新增的帧或字段。跳过它，连接继续。
            Err(e) if serde_json::from_slice::<serde_json::Value>(&frame_bytes).is_ok() => {
                tracing::debug!("跳过无法识别的隧道帧: {e}");
                Ok(Some(TunnelFrame::Unknown))
            }
            Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
        }
    }
}

/// 从异步流读下一帧。`buf` 里可能留有上次多读的字节。干净关闭返回 `Ok(None)`。
pub async fn read_frame<R>(reader: &mut R, buf: &mut BytesMut) -> io::Result<Option<TunnelFrame>>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    loop {
        if let Some(frame) = TunnelFrame::decode(buf)? {
            return Ok(Some(frame));
        }
        if reader.read_buf(buf).await? == 0 {
            return Ok(None);
        }
    }
}

pub async fn write_frame<W>(writer: &mut W, frame: &TunnelFrame) -> io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    writer.write_all(&frame.encode()?).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_frame_encode_decode() {
        let frame = TunnelFrame::Handshake {
            node_id: "node_test_42".to_string(),
            token: Some("secret_token".to_string()),
            role: "provider".to_string(),
            client_version: "0.9.0".to_string(),
            device_name: Some("MacBook-Test".to_string()),
            pubkey: Some("ab".repeat(32)),
        };

        let encoded = frame.encode().unwrap();
        let mut buf = BytesMut::from(encoded.as_ref());

        let decoded = TunnelFrame::decode(&mut buf)
            .unwrap()
            .expect("frame decoded");
        assert_eq!(frame, decoded);
    }

    fn wrap(json: &[u8]) -> BytesMut {
        let mut buf = BytesMut::new();
        buf.put_slice(&MAGIC);
        buf.put_u8(PROTOCOL_VERSION);
        buf.put_u32(json.len() as u32);
        buf.put_slice(json);
        buf
    }

    /// 旧版客户端的握手没有公钥：解得开，由 Broker 决定拒不拒绝，而不是在协议层炸掉。
    #[test]
    fn a_handshake_without_a_pubkey_still_decodes() {
        let mut buf = wrap(
            br#"{"type":"handshake","payload":{"node_id":"node_a","token":null,"role":"provider","client_version":"0.9.2"}}"#,
        );
        match TunnelFrame::decode(&mut buf).unwrap().expect("frame") {
            TunnelFrame::Handshake {
                pubkey, node_id, ..
            } => {
                assert_eq!(node_id, "node_a");
                assert_eq!(pubkey, None);
            }
            other => panic!("{other:?}"),
        }
    }

    /// 旧版 Broker 的握手回执多带一个 `session_secret`：新客户端照样解得开，多余字段忽略。
    #[test]
    fn extra_fields_from_an_older_peer_are_ignored() {
        let mut buf = wrap(
            br#"{"type":"handshake_ack","payload":{"success":true,"node_id":"node_a","error":null,"session_secret":"sess_x"}}"#,
        );
        assert_eq!(
            TunnelFrame::decode(&mut buf).unwrap(),
            Some(TunnelFrame::HandshakeAck {
                success: true,
                node_id: "node_a".to_string(),
                error: None,
            })
        );
    }

    /// 更新版本新增的帧：当成 `Unknown` 跳过，同一个缓冲区里后面的帧不受影响。
    #[test]
    fn an_unknown_frame_is_skipped_without_desyncing_the_stream() {
        let mut buf = wrap(br#"{"type":"from_the_future","payload":{"x":1}}"#);
        buf.extend_from_slice(&TunnelFrame::Ping { timestamp: 7 }.encode().unwrap());
        assert_eq!(
            TunnelFrame::decode(&mut buf).unwrap(),
            Some(TunnelFrame::Unknown)
        );
        assert_eq!(
            TunnelFrame::decode(&mut buf).unwrap(),
            Some(TunnelFrame::Ping { timestamp: 7 })
        );
        assert!(buf.is_empty());
        // 已知类型但内容对不上（字段缺失 / 类型不对）同样跳过。
        let mut bad = wrap(br#"{"type":"ping","payload":{"timestamp":"not-a-number"}}"#);
        assert_eq!(
            TunnelFrame::decode(&mut bad).unwrap(),
            Some(TunnelFrame::Unknown)
        );
        // 但不是 JSON 的帧体意味着对端不是这个协议，必须报错。
        let mut junk = wrap(b"\xff\xfe not json");
        assert!(TunnelFrame::decode(&mut junk).is_err());
    }

    #[test]
    fn the_new_frames_round_trip() {
        let frames = vec![
            TunnelFrame::HandshakeChallenge {
                nonce: "aa".repeat(32),
                broker_key: "bb".repeat(32),
            },
            TunnelFrame::HandshakeProof {
                proof: "cc".repeat(40),
            },
            TunnelFrame::PairRegister {
                lookup_id: "11".repeat(16),
                pubkey: "dd".repeat(32),
                device_name: "家里的台式机".into(),
                channels: vec!["claude".into()],
                models: vec!["claude-sonnet-5".into()],
                expires_at: 1_800_000_600,
                reg_mac: "ee".repeat(32),
                max_uses: Some(10),
                ttl_secs: Some(86_400),
            },
            TunnelFrame::PairRegisterAck {
                lookup_id: "11".repeat(16),
                ok: false,
                error: Some("格式不对".into()),
            },
            TunnelFrame::PairConfirm {
                req_id: 9,
                lookup_id: "11".repeat(16),
                consumer_pubkey: "ff".repeat(32),
                consumer_name: "笔记本".into(),
                confirm_mac: "01".repeat(32),
            },
            TunnelFrame::PairConfirmAck {
                req_id: 9,
                ok: true,
                error: None,
                ack_mac: Some("02".repeat(32)),
            },
            TunnelFrame::Sealed {
                stream_id: 3,
                data: Bytes::from_static(&[0, 1, 2, 250, 251, 252]),
                fin: true,
            },
        ];
        for f in frames {
            let mut buf = BytesMut::from(f.encode().unwrap().as_ref());
            assert_eq!(TunnelFrame::decode(&mut buf).unwrap(), Some(f));
        }

        // 旧版客户端发来的 PairRegister 没有 max_uses / ttl_secs，应无缝反序列化为 None。
        let mut legacy = wrap(
            br#"{"type":"pair_register","payload":{"lookup_id":"11","pubkey":"dd","device_name":"d","channels":[],"models":[],"expires_at":100,"reg_mac":"ee"}}"#,
        );
        match TunnelFrame::decode(&mut legacy).unwrap().expect("decoded") {
            TunnelFrame::PairRegister {
                max_uses, ttl_secs, ..
            } => {
                assert_eq!(max_uses, None);
                assert_eq!(ttl_secs, None);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_frame_reassembles_frames_split_across_reads() {
        let mut wire = TunnelFrame::Ping { timestamp: 1 }
            .encode()
            .unwrap()
            .to_vec();
        wire.extend_from_slice(&TunnelFrame::Pong { timestamp: 2 }.encode().unwrap());
        let (mut a, mut b) = tokio::io::duplex(8);
        let writer = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for chunk in wire.chunks(5) {
                a.write_all(chunk).await.unwrap();
            }
        });
        let mut buf = BytesMut::new();
        assert_eq!(
            read_frame(&mut b, &mut buf).await.unwrap(),
            Some(TunnelFrame::Ping { timestamp: 1 })
        );
        assert_eq!(
            read_frame(&mut b, &mut buf).await.unwrap(),
            Some(TunnelFrame::Pong { timestamp: 2 })
        );
        writer.await.unwrap();
        assert_eq!(
            read_frame(&mut b, &mut buf).await.unwrap(),
            None,
            "干净关闭"
        );
    }

    #[test]
    fn test_invalid_magic_bytes_rejected() {
        let mut buf = BytesMut::from(&b"GET / HTTP/1.1\r\n"[..]);
        let err = TunnelFrame::decode(&mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_data_frame_base64() {
        let data = Bytes::from_static(b"HELLO TLS ENCRYPTED CIPHERTEXT");
        let frame = TunnelFrame::Data {
            stream_id: 101,
            data: data.clone(),
        };

        let encoded = frame.encode().unwrap();
        let mut buf = BytesMut::from(encoded.as_ref());

        let decoded = TunnelFrame::decode(&mut buf)
            .unwrap()
            .expect("frame decoded");
        if let TunnelFrame::Data { stream_id, data: d } = decoded {
            assert_eq!(stream_id, 101);
            assert_eq!(d, data);
        } else {
            panic!("Expected Data frame");
        }
    }
}
