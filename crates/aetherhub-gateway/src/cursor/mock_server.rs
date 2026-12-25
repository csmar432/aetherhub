//! Cursor Connect-RPC 推理服务（将 Cursor 原生请求转译为 Claude / OpenAI / Provider 渠道）。
//!
//! 监听端点：
//! - `POST /cursor/mock/aiserver.v1.InferenceService/Stream`
//! - `POST /cursor/mock/agent.v1.AgentService/Run`
//!
//! 核心机制：
//! 1. 接收并解密 Cursor Connect-RPC 信封与 `InferenceStreamRequest` Protobuf 载荷；
//! 2. 映射为规范化 `ChatRequest`，并按客户端路由配置分发到目标通道（如 Claude Messages / OpenAI）；
//! 3. 逐帧监听上游产生的 `Delta`（文本、思考增量、Thinking 签名），转化为 `InferenceStreamResponse`；
//! 4. 结尾发送携带元数据与 Tool Calls 的信封，并以 `FLAG_END_STREAM` 正常关闭连接。

use super::proto_bridge::{
    encode_end_stream, encode_stream_error, encode_text_part, encode_thinking_part,
    encode_tool_call_part, encode_usage_parts, from_inference_request,
};
use super::{settle_cursor_turn, CursorTurnSettlement};
use crate::channel::Capability;
use crate::connect::EnvelopeDecoder;
use crate::lane::Outcome;
use crate::normalized::{estimate_tokens, Delta, Usage};
use crate::proto::InferenceStreamRequest;
use crate::server::Gateway;
use crate::sub_keys::AuthPrincipal;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use prost::Message as _;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

const CONNECT_CONTENT_TYPE: &str = "application/connect+proto";
const CONNECT_VERSION_HEADER: &str = "connect-protocol-version";

/// 处理来自 Cursor IDE 的 Connect-RPC 推理流请求。
pub async fn handle_inference_stream(
    State(gw): State<Arc<Gateway>>,
    principal_ext: Option<Extension<AuthPrincipal>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal = principal_ext
        .map(|Extension(p)| p)
        .unwrap_or(AuthPrincipal::Anonymous);
    handle_inference_stream_for(State(gw), principal, headers, body).await
}

pub async fn handle_inference_stream_for(
    State(gw): State<Arc<Gateway>>,
    principal: AuthPrincipal,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    // 1. 拆解 Connect 信封
    let mut decoder = EnvelopeDecoder::default();
    decoder.push(&body);

    let envelope = match decoder.next_envelope() {
        Ok(Some(env)) => env,
        Ok(None) => {
            return bad_request_response("请求体缺少有效的 Connect-RPC 信封");
        }
        Err(err) => {
            return bad_request_response(&format!("信封解析失败: {err}"));
        }
    };

    // 2. 解码 InferenceStreamRequest Protobuf
    let stream_req = match InferenceStreamRequest::decode(&envelope.data[..]) {
        Ok(req) => req,
        Err(err) => {
            return bad_request_response(&format!("Protobuf 解码失败: {err}"));
        }
    };

    // 3. 转换为规范化请求并按客户端路由（含子密钥覆盖）解析目标模型
    let mut chat_req = from_inference_request(&stream_req);
    let requested_model = chat_req.model.clone();
    chat_req.model = super::resolve_cursor_custom_model_for(&gw, &principal, &chat_req.model);

    // 4. 选路与门禁检查（含子密钥通道授权门禁）
    let reg = gw.registry();
    let route = reg.resolve(&chat_req.model, Capability::Chat);
    if let Some(sk) = principal.sub_key() {
        if !sk.allows_channel(route.channel.id) {
            return connect_error_response(
                "permission_denied",
                &format!(
                    "sub-key is not allowed to access channel `{}`",
                    route.channel.id
                ),
            );
        }
        let resolved_qualified = crate::channel::qualify(route.channel.id, &route.base_model);
        let bare_model = route
            .base_model
            .rsplit_once('/')
            .map(|(_, r)| r)
            .unwrap_or(route.base_model.as_str())
            .trim();
        let allowed = sk.allows_model(bare_model)
            || sk.allows_scoped_model(&resolved_qualified)
            || sk.allows_scoped_model(&route.base_model)
            || sk.allows_scoped_model(&chat_req.model)
            || sk.allows_scoped_model(&requested_model);
        if !allowed {
            return connect_error_response(
                "permission_denied",
                &format!(
                    "sub-key is not allowed to access model `{}`",
                    chat_req.model
                ),
            );
        }
    }
    if let Some(reason) = route.channel.gate.unavailable_reason() {
        return connect_error_response("unavailable", reason);
    }
    if !route.channel.gate.ready() {
        return connect_error_response("resource_exhausted", "所选通道当前没有可用号源");
    }

    // 5. 管道化流式驱动（带首增量前最多 4 账号自动故障切换，对齐 server::relay）
    let (tx, rx) = mpsc::unbounded_channel::<Result<Bytes, std::io::Error>>();

    let channel_id = route.channel.id;
    let lane = Arc::clone(&route.channel.lane);
    let upstream = Arc::clone(&route.channel.upstream);
    let target_model = chat_req.model.clone();
    let gw_for_task = Arc::clone(&gw);

    tokio::spawn(async move {
        const MAX_FAILOVER_ATTEMPTS: usize = 4;
        let mut last_err_msg: Option<String> = None;

        for attempt in 0..MAX_FAILOVER_ATTEMPTS {
            let started = Instant::now();
            let credential = match lane.acquire(&target_model).await {
                Ok(cred) => cred,
                Err(err) => {
                    let msg = last_err_msg
                        .as_deref()
                        .map(str::to_string)
                        .unwrap_or_else(|| err.to_string());
                    let err_chunk = encode_stream_error("resource_exhausted", &msg);
                    let _ = tx.send(Ok(Bytes::from(err_chunk)));
                    return;
                }
            };

            let emitted_delta = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let emitted_delta_flag = Arc::clone(&emitted_delta);
            let emitted_chars = Arc::new(std::sync::Mutex::new(String::new()));
            let emitted_chars_clone = Arc::clone(&emitted_chars);
            let tx_delta = tx.clone();

            // 增量回调：转换为 Connect-RPC 二进制信封并推入下行通道
            let mut on_delta = move |delta: Delta| {
                let chunk_opt = match delta {
                    Delta::Text(text) if !text.is_empty() => {
                        if let Ok(mut buf) = emitted_chars_clone.lock() {
                            if buf.len() < 256 * 1024 {
                                buf.push_str(&text);
                            }
                        }
                        Some(encode_text_part(&text))
                    }
                    Delta::Thinking(th) if !th.is_empty() => {
                        if let Ok(mut buf) = emitted_chars_clone.lock() {
                            if buf.len() < 256 * 1024 {
                                buf.push_str(&th);
                            }
                        }
                        Some(encode_thinking_part(&th, None, false))
                    }
                    Delta::ThinkingSignature(sig) if !sig.is_empty() => {
                        Some(encode_thinking_part("", Some(&sig), true))
                    }
                    Delta::RedactedThinking(data) if !data.is_empty() => {
                        Some(encode_thinking_part(&data, None, true))
                    }
                    _ => None,
                };

                if let Some(chunk) = chunk_opt {
                    emitted_delta_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                    let _ = tx_delta.send(Ok(Bytes::from(chunk)));
                }
            };

            let stream_res = tokio::select! {
                r = upstream.stream(&credential, &chat_req, &mut on_delta) => r,
                // Cursor 那头停了：丢掉上游这一轮，但若已吐字则按已吐字数补记消耗防逃单。
                _ = tx.closed() => {
                    if emitted_delta.load(std::sync::atomic::Ordering::Relaxed) {
                        let partial = emitted_chars.lock().map(|g| g.clone()).unwrap_or_default();
                        let est_usage = Usage {
                            input_tokens: estimate_tokens(&requested_model).max(1),
                            output_tokens: estimate_tokens(&partial).max(1),
                            ..Default::default()
                        };
                        lane.report(&credential, &target_model, Outcome::Ok(&est_usage));
                        settle_cursor_turn(
                            &gw_for_task,
                            &principal,
                            CursorTurnSettlement {
                                dialect: "cursor-connect",
                                channel_id,
                                account: &credential.label,
                                requested: &requested_model,
                                model: &target_model,
                                routed: None,
                                ok: true,
                                status: 499,
                                error_kind: Some("cancelled"),
                                error_msg: Some("client disconnected mid-stream"),
                                usage: est_usage,
                                usage_measured: false,
                                ttft_ms: None,
                                duration_ms: started.elapsed().as_millis() as u64,
                                attempt: (attempt + 1) as u8,
                            },
                        );
                    }
                    return;
                }
            };

            match stream_res {
                Ok(completion) => {
                    // 如果产生 Tool Calls，以 ToolCallPart 逐个下发给 Cursor
                    for (idx, tc) in completion.tool_calls.iter().enumerate() {
                        let tool_chunk = encode_tool_call_part(tc, true, Some(idx as i32));
                        let _ = tx.send(Ok(Bytes::from(tool_chunk)));
                    }

                    // 若有未派发的思考签名，补充一帧以保全下一轮上下文
                    if let Some(sig) = completion.thinking_signature.as_deref() {
                        let sig_chunk = encode_thinking_part("", Some(sig), true);
                        let _ = tx.send(Ok(Bytes::from(sig_chunk)));
                    }

                    // 下发 Usage 与 ExtendedUsage 元数据帧
                    for u_chunk in encode_usage_parts(&completion.usage) {
                        let _ = tx.send(Ok(Bytes::from(u_chunk)));
                    }

                    // 汇报用量、扣减子密钥配额并记入请求账本
                    lane.report(&credential, &target_model, Outcome::Ok(&completion.usage));
                    let elapsed = if completion.turn_ms > 0 {
                        completion.turn_ms
                    } else {
                        started.elapsed().as_millis() as u64
                    };
                    settle_cursor_turn(
                        &gw_for_task,
                        &principal,
                        CursorTurnSettlement {
                            dialect: "cursor-connect",
                            channel_id,
                            account: &credential.label,
                            requested: &requested_model,
                            model: &target_model,
                            routed: completion.routed_model.as_deref(),
                            ok: true,
                            status: 200,
                            error_kind: None,
                            error_msg: None,
                            usage: completion.usage,
                            usage_measured: completion.usage_measured,
                            ttft_ms: completion.ttft_ms,
                            duration_ms: elapsed,
                            attempt: (attempt + 1) as u8,
                        },
                    );

                    // 正常终止帧
                    let end_chunk = encode_end_stream();
                    let _ = tx.send(Ok(Bytes::from(end_chunk)));
                    return;
                }
                Err(err) => {
                    lane.report(&credential, &target_model, Outcome::Err(&err));
                    last_err_msg = Some(err.message.clone());
                    if !emitted_delta.load(std::sync::atomic::Ordering::Relaxed)
                        && attempt + 1 < MAX_FAILOVER_ATTEMPTS
                    {
                        tracing::warn!(
                            attempt = attempt + 1,
                            account = %credential.label,
                            error = %err.message,
                            "Cursor InferenceStream 上游首增量前出错，自动切换下一号源重试"
                        );
                        continue;
                    }
                    settle_cursor_turn(
                        &gw_for_task,
                        &principal,
                        CursorTurnSettlement {
                            dialect: "cursor-connect",
                            channel_id,
                            account: &credential.label,
                            requested: &requested_model,
                            model: &target_model,
                            routed: None,
                            ok: false,
                            status: err.status,
                            error_kind: Some(err.kind.as_str()),
                            error_msg: Some(&err.message),
                            usage: Usage::default(),
                            usage_measured: false,
                            ttft_ms: None,
                            duration_ms: started.elapsed().as_millis() as u64,
                            attempt: (attempt + 1) as u8,
                        },
                    );
                    let err_chunk = encode_stream_error("internal", &err.message);
                    let _ = tx.send(Ok(Bytes::from(err_chunk)));
                    return;
                }
            }
        }
    });

    let body_stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", CONNECT_CONTENT_TYPE)
        .header(CONNECT_VERSION_HEADER, "1")
        .header("access-control-allow-origin", "*")
        .header(
            "access-control-expose-headers",
            "connect-protocol-version, content-type",
        )
        .body(Body::from_stream(body_stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn bad_request_response(msg: &str) -> Response {
    let err_bytes = encode_stream_error("invalid_argument", msg);
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .header("content-type", CONNECT_CONTENT_TYPE)
        .header(CONNECT_VERSION_HEADER, "1")
        .body(Body::from(err_bytes))
        .unwrap_or_else(|_| StatusCode::BAD_REQUEST.into_response())
}

pub fn connect_error_response(code: &str, msg: &str) -> Response {
    let err_bytes = encode_stream_error(code, msg);
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", CONNECT_CONTENT_TYPE)
        .header(CONNECT_VERSION_HEADER, "1")
        .body(Body::from(err_bytes))
        .unwrap_or_else(|_| StatusCode::OK.into_response())
}
