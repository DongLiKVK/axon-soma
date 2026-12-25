use std::time::Duration;

use axon_protocol::{
    CanonicalSegment, GatewayRequest, GatewayResponse, ProviderUsageReceipt, SegmentKind,
};
use http::Method;
use http_body_util::BodyExt;
use hyper::body::Bytes;
use serde::Serialize;
use serde_json::Value;
use tokio::time::timeout;

use crate::{GatewayClient, GatewayError, SseDecoder, http_status_error};

#[derive(Debug, Serialize)]
struct OpenAiMessage {
    role: &'static str,
    content: String,
}

#[derive(Debug, Serialize)]
struct OpenAiStreamOptions {
    include_usage: bool,
}

#[derive(Debug, Serialize)]
struct OpenAiChatRequest<'a> {
    model: &'a str,
    messages: Vec<OpenAiMessage>,
    stream: bool,
    stream_options: OpenAiStreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

#[derive(Debug, Default)]
struct OpenAiAccum {
    model: Option<String>,
    output_text: String,
    finish_reason: Option<String>,
    total_input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

impl GatewayClient {
    /// Streams an OpenAI-compatible `POST .../chat/completions` SSE response,
    /// invoking `on_delta` for each text fragment while preserving trust attribution
    /// and honest provenance accounting.
    pub async fn send_openai_chat_stream<F>(
        &self,
        req: &GatewayRequest,
        mut on_delta: F,
    ) -> Result<GatewayResponse, GatewayError>
    where
        F: FnMut(&str) + Send,
    {
        req.plan.validate_tools()?;
        let messages = build_openai_messages(
            &req.plan.stable_prefix_segments,
            &req.plan.dynamic_suffix_segments,
        );
        let payload = OpenAiChatRequest {
            model: &req.model,
            messages,
            stream: true,
            stream_options: OpenAiStreamOptions {
                include_usage: true,
            },
            max_tokens: req.max_output_tokens,
            temperature: req.temperature,
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|err| GatewayError::Decode(format!("failed to serialize request: {err}")))?;

        let suffix = openai_chat_suffix(self.base_url.path());
        let url = self.endpoint_url(suffix, None)?;
        let http_req = self.build_http_request(
            Method::POST,
            &url,
            req.protocol_version,
            Some("application/json"),
            Some("text/event-stream"),
            Bytes::from(body),
        )?;

        let resp = self.execute_http(http_req).await?;
        let status = resp.status();
        if !status.is_success() {
            let bytes = self.collect_body(resp.into_body()).await?;
            return Err(http_status_error(status, &bytes));
        }

        let mut body_stream = resp.into_body();
        let mut decoder = SseDecoder::new();
        let mut acc = OpenAiAccum::default();
        let deadline = Duration::from_millis(self.config.timeout_ms);

        while let Some(frame_res) = timeout(deadline, body_stream.frame())
            .await
            .map_err(|_| GatewayError::Transport("timed out reading OpenAI SSE frame".into()))?
        {
            let frame = frame_res
                .map_err(|err| GatewayError::Transport(format!("OpenAI SSE read error: {err}")))?;
            if let Ok(data) = frame.into_data() {
                for sse in decoder.feed(&data)? {
                    apply_openai_sse_data(&sse.data, &mut acc, &mut on_delta)?;
                }
            }
        }
        if let Some(sse) = decoder.finish()? {
            apply_openai_sse_data(&sse.data, &mut acc, &mut on_delta)?;
        }

        let uncached_input_tokens = acc
            .total_input_tokens
            .zip(acc.cached_input_tokens)
            .and_then(|(total, cached)| total.checked_sub(cached));

        let usage = ProviderUsageReceipt {
            total_input_tokens: acc.total_input_tokens,
            cached_input_tokens: acc.cached_input_tokens,
            uncached_input_tokens,
            cache_creation_input_tokens: None,
            output_tokens: acc.output_tokens,
            provenance: self.config.expected_provenance,
            raw_source: Some(format!("openai_compat:{}", self.config.provider_id)),
        };

        Ok(GatewayResponse {
            protocol_version: req.protocol_version,
            request_id: req.request_id,
            model: acc.model.unwrap_or_else(|| req.model.clone()),
            output_text: acc.output_text,
            tool_calls: Vec::new(),
            usage,
            finish_reason: acc.finish_reason,
        })
    }
}

fn openai_chat_suffix(base_path: &str) -> &'static str {
    let trimmed = base_path.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        "/chat/completions"
    } else {
        "/v1/chat/completions"
    }
}

fn build_openai_messages(
    stable_prefix: &[CanonicalSegment],
    dynamic_suffix: &[CanonicalSegment],
) -> Vec<OpenAiMessage> {
    stable_prefix
        .iter()
        .chain(dynamic_suffix.iter())
        .map(segment_to_openai_message)
        .collect()
}

fn segment_to_openai_message(seg: &CanonicalSegment) -> OpenAiMessage {
    match seg.kind {
        SegmentKind::System | SegmentKind::Developer => OpenAiMessage {
            role: "system",
            content: seg.content.clone(),
        },
        SegmentKind::AssistantMessage => OpenAiMessage {
            role: "assistant",
            content: seg.content.clone(),
        },
        SegmentKind::UserMessage => OpenAiMessage {
            role: "user",
            content: seg.content.clone(),
        },
        SegmentKind::MemoryRecall
        | SegmentKind::ToolOutput
        | SegmentKind::CompactedSummary
        | SegmentKind::AttachmentContext => {
            let source = seg.segment_id.as_str();
            OpenAiMessage {
                role: "user",
                content: format!(
                    "[{:?}|{:?}|{source}]\n{}",
                    seg.kind, seg.trust_tier, seg.content
                ),
            }
        }
    }
}

fn apply_openai_sse_data<F>(
    raw: &str,
    acc: &mut OpenAiAccum,
    on_delta: &mut F,
) -> Result<(), GatewayError>
where
    F: FnMut(&str),
{
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(());
    }
    let chunk: Value = serde_json::from_str(trimmed)
        .map_err(|err| GatewayError::Decode(format!("failed to decode OpenAI SSE JSON: {err}")))?;

    if let Some(model) = chunk.get("model").and_then(Value::as_str)
        && !model.trim().is_empty()
    {
        acc.model = Some(model.to_string());
    }

    if let Some(choice) = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    {
        if let Some(delta) = choice
            .get("delta")
            .and_then(|d| d.get("content"))
            .and_then(Value::as_str)
            && !delta.is_empty()
        {
            acc.output_text.push_str(delta);
            on_delta(delta);
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            acc.finish_reason = Some(reason.to_string());
        }
    }

    if let Some(usage) = chunk.get("usage").and_then(Value::as_object) {
        if let Some(v) = usage.get("prompt_tokens").and_then(Value::as_u64) {
            acc.total_input_tokens = Some(v);
        }
        if let Some(v) = usage.get("completion_tokens").and_then(Value::as_u64) {
            acc.output_tokens = Some(v);
        }
        if let Some(v) = usage
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
        {
            acc.cached_input_tokens = Some(v);
        }
    }

    Ok(())
}
