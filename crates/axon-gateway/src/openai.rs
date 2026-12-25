use std::collections::{BTreeMap, HashSet};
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

use crate::{CancelToken, GatewayClient, GatewayError, SseDecoder, http_status_error};

/// Incremental delta yielded while streaming an OpenAI-compatible chat completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAiStreamDelta<'a> {
    Text(&'a str),
    Reasoning(&'a str),
}

#[derive(Debug, Serialize)]
struct OpenAiMessage {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<OpenAiMsgToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

#[derive(Debug, Serialize)]
struct OpenAiMsgToolCall {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    function: OpenAiMsgToolCallFunction,
}

#[derive(Debug, Serialize)]
struct OpenAiMsgToolCallFunction {
    name: String,
    arguments: String,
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
    reasoning_content: String,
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
        self.send_openai_chat_stream_cancellable(req, None, |ev| {
            if let OpenAiStreamDelta::Text(t) = ev {
                on_delta(t);
            }
        })
        .await
    }

    /// Streams an OpenAI-compatible `POST .../chat/completions` SSE response with
    /// cooperative cancellation via [`CancelToken`] and typed text/reasoning deltas.
    pub async fn send_openai_chat_stream_cancellable<F>(
        &self,
        req: &GatewayRequest,
        cancel: Option<&CancelToken>,
        mut on_event: F,
    ) -> Result<GatewayResponse, GatewayError>
    where
        F: FnMut(OpenAiStreamDelta<'_>) + Send,
    {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(GatewayError::Cancelled);
        }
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

        let resp = match cancel {
            Some(c) => {
                tokio::select! {
                    biased;
                    () = c.cancelled() => return Err(GatewayError::Cancelled),
                    res = self.execute_http(http_req) => res?,
                }
            }
            None => self.execute_http(http_req).await?,
        };
        let status = resp.status();
        if !status.is_success() {
            let bytes = self.collect_body(resp.into_body()).await?;
            return Err(http_status_error(status, &bytes));
        }

        let mut body_stream = resp.into_body();
        let mut decoder = SseDecoder::new();
        let mut acc = OpenAiAccum::default();
        let deadline = Duration::from_millis(self.config.timeout_ms);

        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(GatewayError::Cancelled);
            }
            let next_frame = match cancel {
                Some(c) => {
                    tokio::select! {
                        biased;
                        () = c.cancelled() => return Err(GatewayError::Cancelled),
                        res = timeout(deadline, body_stream.frame()) => res,
                    }
                }
                None => timeout(deadline, body_stream.frame()).await,
            };
            let Some(frame_res) = next_frame.map_err(|_| {
                GatewayError::Transport("timed out reading OpenAI SSE frame".into())
            })?
            else {
                break;
            };
            let frame = frame_res
                .map_err(|err| GatewayError::Transport(format!("OpenAI SSE read error: {err}")))?;
            if let Ok(data) = frame.into_data() {
                for sse in decoder.feed(&data)? {
                    apply_openai_sse_data(&sse.data, &mut acc, &mut on_event)?;
                }
            }
        }
        if let Some(sse) = decoder.finish()? {
            apply_openai_sse_data(&sse.data, &mut acc, &mut on_event)?;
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
            reasoning_content: (!acc.reasoning_content.is_empty()).then_some(acc.reasoning_content),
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
    let answered_call_ids: HashSet<&str> = stable_prefix
        .iter()
        .chain(dynamic_suffix.iter())
        .filter(|seg| seg.kind == SegmentKind::ToolOutput)
        .filter_map(|seg| seg.tool_call_id.as_deref())
        .filter(|cid| !cid.is_empty())
        .collect();

    let declared_call_ids: HashSet<&str> = stable_prefix
        .iter()
        .chain(dynamic_suffix.iter())
        .filter(|seg| seg.kind == SegmentKind::AssistantMessage)
        .flat_map(|seg| seg.tool_calls.iter())
        .map(|tc| tc.call_id.as_str())
        .filter(|cid| answered_call_ids.contains(cid))
        .collect();

    stable_prefix
        .iter()
        .chain(dynamic_suffix.iter())
        .filter_map(|seg| segment_to_openai_message(seg, &answered_call_ids, &declared_call_ids))
        .collect()
}

fn segment_to_openai_message(
    seg: &CanonicalSegment,
    answered_call_ids: &HashSet<&str>,
    declared_call_ids: &HashSet<&str>,
) -> Option<OpenAiMessage> {
    match seg.kind {
        SegmentKind::System | SegmentKind::Developer => Some(OpenAiMessage {
            role: "system",
            content: Some(seg.content.clone()),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }),
        SegmentKind::UserMessage => Some(OpenAiMessage {
            role: "user",
            content: Some(seg.content.clone()),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }),
        SegmentKind::AssistantMessage => {
            let paired_calls: Vec<OpenAiMsgToolCall> = seg
                .tool_calls
                .iter()
                .filter(|tc| answered_call_ids.contains(tc.call_id.as_str()))
                .map(|tc| OpenAiMsgToolCall {
                    id: tc.call_id.clone(),
                    kind: "function",
                    function: OpenAiMsgToolCallFunction {
                        name: tc.tool_name.clone(),
                        arguments: tc.arguments_json.clone(),
                    },
                })
                .collect();

            if !paired_calls.is_empty() {
                Some(OpenAiMessage {
                    role: "assistant",
                    content: (!seg.content.is_empty()).then(|| seg.content.clone()),
                    tool_calls: paired_calls,
                    tool_call_id: None,
                    name: None,
                })
            } else if !seg.content.is_empty() {
                Some(OpenAiMessage {
                    role: "assistant",
                    content: Some(seg.content.clone()),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    name: None,
                })
            } else {
                None
            }
        }
        SegmentKind::ToolOutput => {
            if let Some(cid) = seg.tool_call_id.as_deref()
                && declared_call_ids.contains(cid)
            {
                Some(OpenAiMessage {
                    role: "tool",
                    content: Some(seg.content.clone()),
                    tool_calls: Vec::new(),
                    tool_call_id: Some(cid.to_string()),
                    name: seg.tool_name.clone(),
                })
            } else {
                let source = seg.segment_id.as_str();
                Some(OpenAiMessage {
                    role: "user",
                    content: Some(format!(
                        "[{:?}|{:?}|{source}]\n{}",
                        seg.kind, seg.trust_tier, seg.content
                    )),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    name: None,
                })
            }
        }
        SegmentKind::MemoryRecall
        | SegmentKind::CompactedSummary
        | SegmentKind::AttachmentContext => {
            let source = seg.segment_id.as_str();
            Some(OpenAiMessage {
                role: "user",
                content: Some(format!(
                    "[{:?}|{:?}|{source}]\n{}",
                    seg.kind, seg.trust_tier, seg.content
                )),
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
            })
        }
    }
}

fn apply_openai_sse_data<F>(
    raw: &str,
    acc: &mut OpenAiAccum,
    on_event: &mut F,
) -> Result<(), GatewayError>
where
    F: FnMut(OpenAiStreamDelta<'_>),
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
            let reasoning = delta_obj
                .get("reasoning_content")
                .and_then(Value::as_str)
                .or_else(|| delta_obj.get("reasoning").and_then(Value::as_str));
            if let Some(reasoning) = reasoning
                && !reasoning.is_empty()
            {
                acc.reasoning_content.push_str(reasoning);
                on_event(OpenAiStreamDelta::Reasoning(reasoning));
            }
            if let Some(delta) = delta_obj.get("content").and_then(Value::as_str)
                && !delta.is_empty()
            {
                acc.output_text.push_str(delta);
                on_event(OpenAiStreamDelta::Text(delta));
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
