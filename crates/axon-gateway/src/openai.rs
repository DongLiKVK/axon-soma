use std::collections::BTreeMap;
use std::time::Duration;

use axon_protocol::{
    CanonicalSegment, GatewayRequest, GatewayResponse, ProviderUsageReceipt, SegmentKind,
    ToolAccessMode, ToolCallRequest, ToolSchema,
};
use http::Method;
use http_body_util::BodyExt;
use hyper::body::Bytes;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::{GatewayClient, GatewayError, SseDecoder, http_status_error};

#[derive(Debug, Serialize)]
struct OpenAiMessage {
    role: &'static str,
    content: String,
}

#[derive(Debug, Serialize)]
struct OpenAiToolDef<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: OpenAiToolFunction<'a>,
}

#[derive(Debug, Serialize)]
struct OpenAiToolFunction<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a Value,
}

#[derive(Debug, Serialize)]
struct OpenAiStreamOptions {
    include_usage: bool,
}

#[derive(Debug, Serialize)]
struct OpenAiChatRequest<'a> {
    model: &'a str,
    messages: Vec<OpenAiMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<OpenAiToolDef<'a>>,
    stream: bool,
    stream_options: OpenAiStreamOptions,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

#[derive(Debug, Default)]
struct PendingOpenAiToolCall {
    id: String,
    name: String,
    arguments_buf: String,
}

#[derive(Debug, Default)]
struct OpenAiAccum {
    model: Option<String>,
    output_text: String,
    finish_reason: Option<String>,
    total_input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    tool_calls: BTreeMap<usize, PendingOpenAiToolCall>,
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
        let tools = build_openai_tools(&req.plan.active_tools);
        let payload = OpenAiChatRequest {
            model: &req.model,
            messages,
            tools,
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

        let tool_calls = finalize_openai_tool_calls(acc.tool_calls, &req.plan.active_tools)?;

        Ok(GatewayResponse {
            protocol_version: req.protocol_version,
            request_id: req.request_id,
            model: acc.model.unwrap_or_else(|| req.model.clone()),
            output_text: acc.output_text,
            tool_calls,
            usage,
            finish_reason: acc.finish_reason,
        })
    }
}

fn build_openai_tools(schemas: &[ToolSchema]) -> Vec<OpenAiToolDef<'_>> {
    schemas
        .iter()
        .map(|s| OpenAiToolDef {
            kind: "function",
            function: OpenAiToolFunction {
                name: &s.name,
                description: &s.description,
                parameters: &s.input_schema,
            },
        })
        .collect()
}

fn finalize_openai_tool_calls(
    pending: BTreeMap<usize, PendingOpenAiToolCall>,
    active_tools: &[ToolSchema],
) -> Result<Vec<ToolCallRequest>, GatewayError> {
    let mut out = Vec::with_capacity(pending.len());
    for (idx, tc) in pending {
        if tc.name.trim().is_empty() {
            continue;
        }
        let arguments = if tc.arguments_buf.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str::<Value>(&tc.arguments_buf).map_err(|err| {
                GatewayError::Decode(format!(
                    "malformed tool call arguments for '{}': {err}",
                    tc.name
                ))
            })?
        };
        let access_mode = active_tools
            .iter()
            .find(|s| s.name == tc.name)
            .map_or(ToolAccessMode::Mutating, |s| s.access_mode);
        let call_id = if tc.id.trim().is_empty() {
            format!("call_{idx}")
        } else {
            tc.id
        };
        let call = ToolCallRequest {
            call_id,
            tool_name: tc.name,
            arguments,
            access_mode,
            timeout_ms: None,
        };
        call.validate()?;
        out.push(call);
    }
    Ok(out)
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
        if let Some(delta_obj) = choice.get("delta") {
            if let Some(delta) = delta_obj.get("content").and_then(Value::as_str)
                && !delta.is_empty()
            {
                acc.output_text.push_str(delta);
                on_delta(delta);
            }
            if let Some(tc_arr) = delta_obj.get("tool_calls").and_then(Value::as_array) {
                for item in tc_arr {
                    let index = item.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let entry = acc.tool_calls.entry(index).or_default();
                    if let Some(id) = item.get("id").and_then(Value::as_str)
                        && !id.is_empty()
                    {
                        entry.id = id.to_string();
                    }
                    if let Some(func) = item.get("function") {
                        if let Some(name) = func.get("name").and_then(Value::as_str)
                            && !name.is_empty()
                        {
                            entry.name.push_str(name);
                        }
                        if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                            entry.arguments_buf.push_str(args);
                        }
                    }
                }
            }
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
