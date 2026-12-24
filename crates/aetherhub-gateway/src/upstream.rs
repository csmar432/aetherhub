//! 推理后端的抽象。
//!
//! server 只认这个 trait：给凭证和统一请求，要回增量与结局。真实现是 Cursor 的
//! `InferenceService/Stream`（聊天）与 `AiService/RunGenerateImage`（生图）；测试用一个照本
//! 宣科的假后端，这样 server 的 SSE 管道、错误路径、非流式收尾都能不联网跑通。

use crate::error::{UpstreamError, UpstreamKind};
use crate::images::{self, GeneratedImage, ImageRequest};
use crate::inference::{self, StreamConfig};
use crate::lane::{BoxFuture, Credential};
use crate::media::{VideoJob, VideoRequest, VideoStatus};
use crate::normalized::{ChatRequest, Completion, Delta};

/// 增量回调。`Send` 是因为流跑在独立任务里。
pub type DeltaSink<'a> = &'a mut (dyn FnMut(Delta) + Send);

/// `/v1/responses/compact` 远程压缩返回值：`(响应 JSON, 透传响应头)`。
pub type CompactResponse = (serde_json::Value, Vec<(String, String)>);

pub trait Upstream: Send + Sync {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>>;

    /// Anthropic `count_tokens`。默认不支持，server 就在本地估算。
    /// Claude 订阅通道覆写：按即将发出去的请求体问 `api.anthropic.com`，
    /// 本地估算和上游分词器对不上时，Claude Code 的上下文预算会算错。
    fn count_tokens<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
    ) -> BoxFuture<'a, Result<u64, UpstreamError>> {
        let _ = (credential, request);
        Box::pin(async {
            Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                "这个后端不支持 count_tokens",
            ))
        })
    }

    /// 出**一张**图（协议一次一张，`n` 张由 server 串行调 `n` 次）。
    ///
    /// 默认实现是「这个后端不出图」而不是让每个实现都写一遍：聊天是所有后端都得有的能力，
    /// 生图不是。归 `bad_request` 是因为换号也没用——同一个模型只会派到同一类后端。
    fn image<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ImageRequest,
    ) -> BoxFuture<'a, Result<GeneratedImage, UpstreamError>> {
        let _ = (credential, request);
        Box::pin(async {
            Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                "这个后端不支持生图",
            ))
        })
    }

    /// 提交一个视频任务，拿回 `request_id`。默认「不支持」，同上。
    fn video_start<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a VideoRequest,
    ) -> BoxFuture<'a, Result<VideoJob, UpstreamError>> {
        let _ = (credential, request);
        Box::pin(async {
            Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                "这个后端不支持生视频",
            ))
        })
    }

    /// 查一个视频任务。
    fn video_status<'a>(
        &'a self,
        credential: &'a Credential,
        request_id: &'a str,
    ) -> BoxFuture<'a, Result<VideoStatus, UpstreamError>> {
        let _ = (credential, request_id);
        Box::pin(async {
            Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                "这个后端不支持生视频",
            ))
        })
    }

    /// OpenAI Codex `/v1/responses/compact` 远程上下文压缩（非流式 JSON）。
    /// 默认返回 404，仅支持远程压缩的上游（如 `CodexUpstream`）覆写。
    fn compact_responses<'a>(
        &'a self,
        credential: &'a Credential,
        raw_body: &'a serde_json::Value,
        client_headers: &'a std::collections::HashMap<String, String>,
    ) -> BoxFuture<'a, Result<CompactResponse, UpstreamError>> {
        let _ = (credential, raw_body, client_headers);
        Box::pin(async {
            Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                404,
                "unknown route: POST /v1/responses/compact",
            ))
        })
    }
}

/// Cursor `aiserver.v1.InferenceService/Stream`。
pub struct CursorUpstream {
    client: reqwest::Client,
    cfg: StreamConfig,
}

impl CursorUpstream {
    pub fn new(cfg: StreamConfig) -> Self {
        Self {
            client: inference::http_client(),
            cfg,
        }
    }

    pub fn config(&self) -> &StreamConfig {
        &self.cfg
    }

    /// 按当前 Cursor 账号邮箱命中专属固定代理（本地测试 mock 端点保持走 self.client）。
    fn client_for(&self, credential: &Credential) -> reqwest::Client {
        let label = credential.label.trim();
        if !label.is_empty() && self.cfg.base_url.starts_with("https://") {
            return crate::outbound::http_client_for_account(&format!(
                "cursor:{}",
                label.to_ascii_lowercase()
            ));
        }
        self.client.clone()
    }
}

impl Upstream for CursorUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(async move {
            let client = self.client_for(credential);
            inference::stream(
                &client,
                &self.cfg,
                &credential.access_token,
                &credential.identity,
                request,
                on_delta,
            )
            .await
        })
    }

    fn image<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ImageRequest,
    ) -> BoxFuture<'a, Result<GeneratedImage, UpstreamError>> {
        Box::pin(async move {
            let client = self.client_for(credential);
            images::generate(
                &client,
                &self.cfg,
                &credential.access_token,
                &credential.identity,
                request,
            )
            .await
        })
    }
}
