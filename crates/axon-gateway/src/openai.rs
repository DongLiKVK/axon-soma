use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::time::Duration;

use axon_protocol::{
    CanonicalSegment, GatewayRequest, GatewayResponse, SegmentKind, ToolAccessMode,
    ToolCallRequest, ToolSchema,
};
use http::Method;
use http_body_util::BodyExt;
use hyper::body::Bytes;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::hardening::{
    MAX_ERROR_BODY_BYTES, MAX_TOOL_CALL_INDEX, MAX_TOOL_CALLS_PER_RESPONSE, UsageAccum,
    parse_nested_u64, parse_optional_u64, parse_tool_arguments_object, parse_tool_index,
    validate_inline_image_attachments,
};
use crate::{
    CancelToken, GatewayClient, GatewayError, SseDecoder, extract_retry_after, http_status_error,
    is_retryable_error, is_retryable_status, sleep_with_cancel,
};

/// Incremental delta yielded while streaming an OpenAI-compatible, Responses, or Gemini completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenAiStreamDelta<'a> {
    Text(&'a str),
    Reasoning(&'a str),
}

#[derive(Serialize)]
struct OpenAiImageUrl {
    url: String,
}

impl fmt::Debug for OpenAiImageUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiImageUrl")
            .field("url", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum OpenAiContentPart {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: OpenAiImageUrl },
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum OpenAiContent {
    Text(String),
    Parts(Vec<OpenAiContentPart>),
}

#[derive(Debug, Serialize)]
struct OpenAiMessage {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<OpenAiContent>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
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
    usage: UsageAccum,
    tool_calls: BTreeMap<usize, PendingOpenAiToolCall>,
}

#[derive(Debug)]
struct ResponsesAccum {
    model: Option<String>,
    output_text: String,
    reasoning_content: String,
    finish_reason: Option<String>,
    usage: UsageAccum,
    tool_calls: BTreeMap<usize, PendingOpenAiToolCall>,
    item_id_to_index: HashMap<String, usize>,
    next_synthetic_index: usize,
}

impl Default for ResponsesAccum {
    fn default() -> Self {
        Self {
            model: None,
            output_text: String::new(),
            reasoning_content: String::new(),
            finish_reason: None,
            usage: UsageAccum::default(),
            tool_calls: BTreeMap::new(),
            item_id_to_index: HashMap::new(),
            next_synthetic_index: MAX_TOOL_CALL_INDEX.saturating_add(1),
        }
    }
}

#[derive(Debug, Default)]
struct GeminiAccum {
    model: Option<String>,
    output_text: String,
    reasoning_content: String,
    finish_reason: Option<String>,
    usage: UsageAccum,
    tool_calls: Vec<ToolCallRequest>,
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
    /// cooperative cancellation via [`CancelToken`], retry resilience before any delta
    /// is emitted, and typed text/reasoning deltas.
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
        validate_inline_image_attachments(&req.plan)?;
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
            reasoning_effort: req
                .reasoning_effort
                .as_deref()
                .filter(|s| !s.trim().is_empty()),
        };
        let body_bytes =
            Bytes::from(serde_json::to_vec(&payload).map_err(|err| {
                GatewayError::Decode(format!("failed to serialize request: {err}"))
            })?);

        let suffix = openai_chat_suffix(self.base_url.path());
        let url = self.endpoint_url(suffix, None)?;
        let max_attempts = self.retry_policy.max_retries.saturating_add(1);
        let seed = req.request_id.as_u128() as u64;
        let deadline = Duration::from_millis(self.config.timeout_ms);

        for attempt in 0..max_attempts {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(GatewayError::Cancelled);
            }
            let http_req = self.build_http_request(
                Method::POST,
                &url,
                req.protocol_version,
                Some("application/json"),
                Some("text/event-stream"),
                body_bytes.clone(),
            )?;

            let (resp, _conn_guard) = match self.send_http_cancellable(http_req, cancel).await {
                Ok(active) => active.into_parts(),
                Err(err) => {
                    if attempt + 1 < max_attempts && is_retryable_error(&err) {
                        let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                        sleep_with_cancel(delay, cancel).await?;
                        continue;
                    }
                    return Err(err);
                }
            };

            let status = resp.status();
            if !status.is_success() {
                let retry_after = extract_retry_after(&resp);
                let bytes = match self
                    .collect_body_cancellable(resp.into_body(), cancel, MAX_ERROR_BODY_BYTES)
                    .await
                {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        if attempt + 1 < max_attempts && is_retryable_error(&err) {
                            let delay = self.retry_policy.backoff_delay(attempt, seed, retry_after);
                            sleep_with_cancel(delay, cancel).await?;
                            continue;
                        }
                        return Err(err);
                    }
                };
                let err = http_status_error(status, &bytes);
                if attempt + 1 < max_attempts && is_retryable_status(status) {
                    let delay = self.retry_policy.backoff_delay(attempt, seed, retry_after);
                    sleep_with_cancel(delay, cancel).await?;
                    continue;
                }
                return Err(err);
            }

            let mut body_stream = resp.into_body();
            let mut decoder = SseDecoder::with_max_frame_bytes(self.max_sse_frame_bytes);
            let mut acc = OpenAiAccum::default();
            let mut emitted_any_delta = false;
            let mut retry_stream = false;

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
                let frame_res = match next_frame {
                    Ok(Some(res)) => res,
                    Ok(None) => break,
                    Err(_) => {
                        let err =
                            GatewayError::Transport("timed out reading OpenAI SSE frame".into());
                        if !emitted_any_delta && attempt + 1 < max_attempts {
                            let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                            sleep_with_cancel(delay, cancel).await?;
                            retry_stream = true;
                            break;
                        }
                        return Err(err);
                    }
                };
                let frame = match frame_res {
                    Ok(frame) => frame,
                    Err(err) => {
                        let gw_err =
                            GatewayError::Transport(format!("OpenAI SSE read error: {err}"));
                        if !emitted_any_delta && attempt + 1 < max_attempts {
                            let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                            sleep_with_cancel(delay, cancel).await?;
                            retry_stream = true;
                            break;
                        }
                        return Err(gw_err);
                    }
                };
                if let Ok(data) = frame.into_data() {
                    for sse in decoder.feed(&data)? {
                        apply_openai_sse_data(
                            &sse.data,
                            &mut acc,
                            &mut emitted_any_delta,
                            &mut on_event,
                        )?;
                    }
                }
            }

            if retry_stream {
                continue;
            }

            if let Some(sse) = decoder.finish()? {
                apply_openai_sse_data(&sse.data, &mut acc, &mut emitted_any_delta, &mut on_event)?;
            }

            let usage = acc.usage.finalize(
                self.config.expected_provenance,
                "openai_compat",
                &self.config.provider_id,
                false,
            );

            let tool_calls = finalize_openai_tool_calls(acc.tool_calls, &req.plan.active_tools)?;

            return Ok(GatewayResponse {
                protocol_version: req.protocol_version,
                request_id: req.request_id,
                model: acc.model.unwrap_or_else(|| req.model.clone()),
                output_text: acc.output_text,
                reasoning_content: (!acc.reasoning_content.is_empty())
                    .then_some(acc.reasoning_content),
                tool_calls,
                usage,
                finish_reason: acc.finish_reason,
            });
        }

        Err(GatewayError::Transport(
            "OpenAI chat request exhausted retry attempts".to_string(),
        ))
    }

    /// Streams an OpenAI Responses API (`POST .../v1/responses`) SSE response with
    /// cooperative cancellation via [`CancelToken`] and retry resilience before any delta
    /// is emitted.
    pub async fn send_openai_responses_stream_cancellable<F>(
        &self,
        req: &GatewayRequest,
        cancel: Option<&CancelToken>,
        mut on_event: F,
    ) -> Result<GatewayResponse, GatewayError>
    where
        F: FnMut(OpenAiStreamDelta<'_>),
    {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(GatewayError::Cancelled);
        }
        req.plan.validate_tools()?;
        validate_inline_image_attachments(&req.plan)?;

        let payload = build_openai_responses_payload(req);
        let body_bytes = Bytes::from(serde_json::to_vec(&payload).map_err(|err| {
            GatewayError::Decode(format!("failed to serialize Responses request: {err}"))
        })?);

        let suffix = openai_responses_suffix(self.base_url.path());
        let url = self.endpoint_url(suffix, None)?;
        let max_attempts = self.retry_policy.max_retries.saturating_add(1);
        let seed = req.request_id.as_u128() as u64;
        let deadline = Duration::from_millis(self.config.timeout_ms);

        for attempt in 0..max_attempts {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(GatewayError::Cancelled);
            }
            let http_req = self.build_http_request(
                Method::POST,
                &url,
                req.protocol_version,
                Some("application/json"),
                Some("text/event-stream"),
                body_bytes.clone(),
            )?;

            let (resp, _conn_guard) = match self.send_http_cancellable(http_req, cancel).await {
                Ok(active) => active.into_parts(),
                Err(err) => {
                    if attempt + 1 < max_attempts && is_retryable_error(&err) {
                        let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                        sleep_with_cancel(delay, cancel).await?;
                        continue;
                    }
                    return Err(err);
                }
            };

            let status = resp.status();
            if !status.is_success() {
                let retry_after = extract_retry_after(&resp);
                let bytes = match self
                    .collect_body_cancellable(resp.into_body(), cancel, MAX_ERROR_BODY_BYTES)
                    .await
                {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        if attempt + 1 < max_attempts && is_retryable_error(&err) {
                            let delay = self.retry_policy.backoff_delay(attempt, seed, retry_after);
                            sleep_with_cancel(delay, cancel).await?;
                            continue;
                        }
                        return Err(err);
                    }
                };
                let err = http_status_error(status, &bytes);
                if attempt + 1 < max_attempts && is_retryable_status(status) {
                    let delay = self.retry_policy.backoff_delay(attempt, seed, retry_after);
                    sleep_with_cancel(delay, cancel).await?;
                    continue;
                }
                return Err(err);
            }

            let mut body_stream = resp.into_body();
            let mut decoder = SseDecoder::with_max_frame_bytes(self.max_sse_frame_bytes);
            let mut acc = ResponsesAccum::default();
            let mut emitted_any_delta = false;
            let mut retry_stream = false;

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
                let frame_res = match next_frame {
                    Ok(Some(res)) => res,
                    Ok(None) => break,
                    Err(_) => {
                        let err = GatewayError::Transport(
                            "timed out reading OpenAI Responses SSE frame".into(),
                        );
                        if !emitted_any_delta && attempt + 1 < max_attempts {
                            let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                            sleep_with_cancel(delay, cancel).await?;
                            retry_stream = true;
                            break;
                        }
                        return Err(err);
                    }
                };
                let frame = match frame_res {
                    Ok(frame) => frame,
                    Err(err) => {
                        let gw_err = GatewayError::Transport(format!(
                            "OpenAI Responses SSE read error: {err}"
                        ));
                        if !emitted_any_delta && attempt + 1 < max_attempts {
                            let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                            sleep_with_cancel(delay, cancel).await?;
                            retry_stream = true;
                            break;
                        }
                        return Err(gw_err);
                    }
                };
                if let Ok(data) = frame.into_data() {
                    for sse in decoder.feed(&data)? {
                        apply_openai_responses_sse_event(
                            sse.event.as_deref(),
                            &sse.data,
                            &mut acc,
                            &mut emitted_any_delta,
                            &mut on_event,
                        )?;
                    }
                }
            }

            if retry_stream {
                continue;
            }

            if let Some(sse) = decoder.finish()? {
                apply_openai_responses_sse_event(
                    sse.event.as_deref(),
                    &sse.data,
                    &mut acc,
                    &mut emitted_any_delta,
                    &mut on_event,
                )?;
            }

            let usage = acc.usage.finalize(
                self.config.expected_provenance,
                "openai_responses",
                &self.config.provider_id,
                false,
            );

            let tool_calls = finalize_openai_tool_calls(acc.tool_calls, &req.plan.active_tools)?;

            return Ok(GatewayResponse {
                protocol_version: req.protocol_version,
                request_id: req.request_id,
                model: acc.model.unwrap_or_else(|| req.model.clone()),
                output_text: acc.output_text,
                reasoning_content: (!acc.reasoning_content.is_empty())
                    .then_some(acc.reasoning_content),
                tool_calls,
                usage,
                finish_reason: acc.finish_reason,
            });
        }

        Err(GatewayError::Transport(
            "OpenAI Responses request exhausted retry attempts".to_string(),
        ))
    }

    /// Streams a Gemini `POST .../v1beta/models/{model}:streamGenerateContent?alt=sse`
    /// SSE response with cooperative cancellation via [`CancelToken`] and retry resilience
    /// before any delta is emitted.
    pub async fn send_gemini_stream_cancellable<F>(
        &self,
        req: &GatewayRequest,
        cancel: Option<&CancelToken>,
        mut on_event: F,
    ) -> Result<GatewayResponse, GatewayError>
    where
        F: FnMut(OpenAiStreamDelta<'_>),
    {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(GatewayError::Cancelled);
        }
        req.plan.validate_tools()?;
        validate_inline_image_attachments(&req.plan)?;

        let payload = build_gemini_payload(req);
        let body_bytes = Bytes::from(serde_json::to_vec(&payload).map_err(|err| {
            GatewayError::Decode(format!("failed to serialize Gemini request: {err}"))
        })?);

        let suffix = gemini_stream_suffix(self.base_url.path(), &req.model);
        let url = self.endpoint_url(&suffix, Some(("alt", "sse")))?;
        let max_attempts = self.retry_policy.max_retries.saturating_add(1);
        let seed = req.request_id.as_u128() as u64;
        let deadline = Duration::from_millis(self.config.timeout_ms);

        for attempt in 0..max_attempts {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(GatewayError::Cancelled);
            }
            let http_req = self.build_http_request(
                Method::POST,
                &url,
                req.protocol_version,
                Some("application/json"),
                Some("text/event-stream"),
                body_bytes.clone(),
            )?;

            let (resp, _conn_guard) = match self.send_http_cancellable(http_req, cancel).await {
                Ok(active) => active.into_parts(),
                Err(err) => {
                    if attempt + 1 < max_attempts && is_retryable_error(&err) {
                        let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                        sleep_with_cancel(delay, cancel).await?;
                        continue;
                    }
                    return Err(err);
                }
            };

            let status = resp.status();
            if !status.is_success() {
                let retry_after = extract_retry_after(&resp);
                let bytes = match self
                    .collect_body_cancellable(resp.into_body(), cancel, MAX_ERROR_BODY_BYTES)
                    .await
                {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        if attempt + 1 < max_attempts && is_retryable_error(&err) {
                            let delay = self.retry_policy.backoff_delay(attempt, seed, retry_after);
                            sleep_with_cancel(delay, cancel).await?;
                            continue;
                        }
                        return Err(err);
                    }
                };
                let err = http_status_error(status, &bytes);
                if attempt + 1 < max_attempts && is_retryable_status(status) {
                    let delay = self.retry_policy.backoff_delay(attempt, seed, retry_after);
                    sleep_with_cancel(delay, cancel).await?;
                    continue;
                }
                return Err(err);
            }

            let mut body_stream = resp.into_body();
            let mut decoder = SseDecoder::with_max_frame_bytes(self.max_sse_frame_bytes);
            let mut acc = GeminiAccum::default();
            let mut emitted_any_delta = false;
            let mut retry_stream = false;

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
                let frame_res = match next_frame {
                    Ok(Some(res)) => res,
                    Ok(None) => break,
                    Err(_) => {
                        let err =
                            GatewayError::Transport("timed out reading Gemini SSE frame".into());
                        if !emitted_any_delta && attempt + 1 < max_attempts {
                            let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                            sleep_with_cancel(delay, cancel).await?;
                            retry_stream = true;
                            break;
                        }
                        return Err(err);
                    }
                };
                let frame = match frame_res {
                    Ok(frame) => frame,
                    Err(err) => {
                        let gw_err =
                            GatewayError::Transport(format!("Gemini SSE read error: {err}"));
                        if !emitted_any_delta && attempt + 1 < max_attempts {
                            let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                            sleep_with_cancel(delay, cancel).await?;
                            retry_stream = true;
                            break;
                        }
                        return Err(gw_err);
                    }
                };
                if let Ok(data) = frame.into_data() {
                    for sse in decoder.feed(&data)? {
                        apply_gemini_sse_data(
                            &sse.data,
                            &req.plan.active_tools,
                            &mut acc,
                            &mut emitted_any_delta,
                            &mut on_event,
                        )?;
                    }
                }
            }

            if retry_stream {
                continue;
            }

            if let Some(sse) = decoder.finish()? {
                apply_gemini_sse_data(
                    &sse.data,
                    &req.plan.active_tools,
                    &mut acc,
                    &mut emitted_any_delta,
                    &mut on_event,
                )?;
            }

            let usage = acc.usage.finalize(
                self.config.expected_provenance,
                "gemini",
                &self.config.provider_id,
                false,
            );

            return Ok(GatewayResponse {
                protocol_version: req.protocol_version,
                request_id: req.request_id,
                model: acc.model.unwrap_or_else(|| req.model.clone()),
                output_text: acc.output_text,
                reasoning_content: (!acc.reasoning_content.is_empty())
                    .then_some(acc.reasoning_content),
                tool_calls: acc.tool_calls,
                usage,
                finish_reason: acc.finish_reason,
            });
        }

        Err(GatewayError::Transport(
            "Gemini request exhausted retry attempts".to_string(),
        ))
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
            if !tc.id.trim().is_empty() || !tc.arguments_buf.trim().is_empty() {
                return Err(GatewayError::Decode(format!(
                    "incomplete tool call at index {idx}: missing function name"
                )));
            }
            continue;
        }
        let arguments = parse_tool_arguments_object(&tc.arguments_buf, &tc.name)?;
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

fn openai_responses_suffix(base_path: &str) -> &'static str {
    let trimmed = base_path.trim_end_matches('/');
    if trimmed.ends_with("/v1/responses") {
        ""
    } else if trimmed.ends_with("/v1") {
        "/responses"
    } else {
        "/v1/responses"
    }
}

fn gemini_stream_suffix(base_path: &str, model: &str) -> String {
    let trimmed = base_path.trim_end_matches('/');
    let model_clean = model.trim().trim_start_matches("models/");
    if trimmed.ends_with("/v1beta") {
        format!("/models/{model_clean}:streamGenerateContent")
    } else {
        format!("/v1beta/models/{model_clean}:streamGenerateContent")
    }
}

fn build_openai_content_with_attachments(text: String, seg: &CanonicalSegment) -> OpenAiContent {
    let inline_images: Vec<(&str, &str)> = seg
        .attachments
        .iter()
        .filter_map(|att| att.parse_inline_image_base64())
        .collect();
    if inline_images.is_empty() {
        return OpenAiContent::Text(text);
    }

    let mut parts = Vec::with_capacity(inline_images.len() + usize::from(!text.is_empty()));
    if !text.is_empty() {
        parts.push(OpenAiContentPart::Text { text });
    }
    for (mime, b64) in inline_images {
        parts.push(OpenAiContentPart::ImageUrl {
            image_url: OpenAiImageUrl {
                url: format!("data:{mime};base64,{b64}"),
            },
        });
    }
    OpenAiContent::Parts(parts)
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
            content: Some(OpenAiContent::Text(seg.content.clone())),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
        }),
        SegmentKind::UserMessage => Some(OpenAiMessage {
            role: "user",
            content: Some(build_openai_content_with_attachments(
                seg.content.clone(),
                seg,
            )),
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
                    content: (!seg.content.is_empty())
                        .then(|| OpenAiContent::Text(seg.content.clone())),
                    tool_calls: paired_calls,
                    tool_call_id: None,
                    name: None,
                })
            } else if !seg.content.is_empty() {
                Some(OpenAiMessage {
                    role: "assistant",
                    content: Some(OpenAiContent::Text(seg.content.clone())),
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
                    content: Some(OpenAiContent::Text(seg.content.clone())),
                    tool_calls: Vec::new(),
                    tool_call_id: Some(cid.to_string()),
                    name: seg.tool_name.clone(),
                })
            } else {
                let source = seg.segment_id.as_str();
                Some(OpenAiMessage {
                    role: "user",
                    content: Some(OpenAiContent::Text(format!(
                        "[{:?}|{:?}|{source}]\n{}",
                        seg.kind, seg.trust_tier, seg.content
                    ))),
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
            let text = format!(
                "[{:?}|{:?}|{source}]\n{}",
                seg.kind, seg.trust_tier, seg.content
            );
            Some(OpenAiMessage {
                role: "user",
                content: Some(build_openai_content_with_attachments(text, seg)),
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
    emitted_any_delta: &mut bool,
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

    if let Some(err_val) = chunk.get("error").filter(|v| !v.is_null()) {
        let msg = err_val
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| err_val.to_string());
        return Err(GatewayError::Decode(format!("openai stream error: {msg}")));
    }

    if let Some(model) = chunk.get("model").and_then(Value::as_str)
        && !model.trim().is_empty()
    {
        acc.model = Some(model.to_string());
    }

    if let Some(choices_val) = chunk.get("choices").filter(|v| !v.is_null()) {
        let Some(choices) = choices_val.as_array() else {
            return Err(GatewayError::Decode(
                "invalid OpenAI SSE payload: 'choices' must be an array".to_string(),
            ));
        };
        if let Some(choice) = choices.first() {
            if let Some(delta_obj) = choice.get("delta") {
                let reasoning = delta_obj
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .or_else(|| delta_obj.get("reasoning").and_then(Value::as_str));
                if let Some(reasoning) = reasoning
                    && !reasoning.is_empty()
                {
                    *emitted_any_delta = true;
                    acc.reasoning_content.push_str(reasoning);
                    on_event(OpenAiStreamDelta::Reasoning(reasoning));
                }
                if let Some(delta) = delta_obj.get("content").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    *emitted_any_delta = true;
                    acc.output_text.push_str(delta);
                    on_event(OpenAiStreamDelta::Text(delta));
                }
                if let Some(tc_val) = delta_obj.get("tool_calls").filter(|v| !v.is_null()) {
                    let Some(tc_arr) = tc_val.as_array() else {
                        return Err(GatewayError::Decode(
                            "invalid OpenAI SSE payload: 'delta.tool_calls' must be an array"
                                .to_string(),
                        ));
                    };
                    for item in tc_arr {
                        if !item.is_object() {
                            return Err(GatewayError::Decode(
                                "invalid OpenAI SSE payload: tool call delta must be an object"
                                    .to_string(),
                            ));
                        }
                        *emitted_any_delta = true;
                        let index = parse_tool_index(item.get("index"), 0, "index")?;
                        if !acc.tool_calls.contains_key(&index)
                            && acc.tool_calls.len() >= MAX_TOOL_CALLS_PER_RESPONSE
                        {
                            return Err(GatewayError::Decode(format!(
                                "tool call count exceeds maximum allowed {MAX_TOOL_CALLS_PER_RESPONSE}"
                            )));
                        }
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
    }

    if let Some(usage_val) = chunk.get("usage").filter(|v| !v.is_null()) {
        match usage_val.as_object() {
            Some(usage) => {
                if let Some(v) =
                    parse_optional_u64(usage, "prompt_tokens", &mut acc.usage.invalid_observed)
                {
                    acc.usage.total_input_tokens = Some(v);
                }
                if let Some(v) =
                    parse_optional_u64(usage, "completion_tokens", &mut acc.usage.invalid_observed)
                {
                    acc.usage.output_tokens = Some(v);
                }
                let cached_detail = parse_nested_u64(
                    usage,
                    "prompt_tokens_details",
                    "cached_tokens",
                    &mut acc.usage.invalid_observed,
                );
                let cached_fallback = parse_optional_u64(
                    usage,
                    "prompt_cache_hit_tokens",
                    &mut acc.usage.invalid_observed,
                );
                if let Some(v) = cached_detail.or(cached_fallback) {
                    acc.usage.cached_input_tokens = Some(v);
                }
                let reasoning_detail = parse_nested_u64(
                    usage,
                    "completion_tokens_details",
                    "reasoning_tokens",
                    &mut acc.usage.invalid_observed,
                );
                let reasoning_fallback =
                    parse_optional_u64(usage, "reasoning_tokens", &mut acc.usage.invalid_observed);
                if let Some(v) = reasoning_detail.or(reasoning_fallback) {
                    acc.usage.reasoning_tokens = Some(v);
                }
            }
            None => acc.usage.mark_invalid(),
        }
    }

    Ok(())
}

fn build_openai_responses_payload(req: &GatewayRequest) -> Value {
    let all_segments: Vec<&CanonicalSegment> = req
        .plan
        .stable_prefix_segments
        .iter()
        .chain(req.plan.dynamic_suffix_segments.iter())
        .collect();

    let answered_call_ids: HashSet<&str> = all_segments
        .iter()
        .filter(|seg| seg.kind == SegmentKind::ToolOutput)
        .filter_map(|seg| seg.tool_call_id.as_deref())
        .filter(|cid| !cid.is_empty())
        .collect();

    let declared_call_ids: HashSet<&str> = all_segments
        .iter()
        .filter(|seg| seg.kind == SegmentKind::AssistantMessage)
        .flat_map(|seg| seg.tool_calls.iter())
        .map(|tc| tc.call_id.as_str())
        .filter(|cid| answered_call_ids.contains(cid))
        .collect();

    let mut input: Vec<Value> = Vec::new();
    for seg in all_segments {
        match seg.kind {
            SegmentKind::System | SegmentKind::Developer => {
                input.push(json!({
                    "role": "system",
                    "content": seg.content,
                }));
            }
            SegmentKind::UserMessage => {
                input.push(json!({
                    "role": "user",
                    "content": build_responses_user_content(&seg.content, seg),
                }));
            }
            SegmentKind::AssistantMessage => {
                if !seg.content.is_empty() {
                    input.push(json!({
                        "role": "assistant",
                        "content": seg.content,
                    }));
                }
                for tc in &seg.tool_calls {
                    if answered_call_ids.contains(tc.call_id.as_str()) {
                        input.push(json!({
                            "type": "function_call",
                            "call_id": tc.call_id,
                            "name": tc.tool_name,
                            "arguments": tc.arguments_json,
                        }));
                    }
                }
            }
            SegmentKind::ToolOutput => {
                if let Some(cid) = seg.tool_call_id.as_deref()
                    && declared_call_ids.contains(cid)
                {
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": cid,
                        "output": seg.content,
                    }));
                } else {
                    let source = seg.segment_id.as_str();
                    input.push(json!({
                        "role": "user",
                        "content": format!("[{:?}|{:?}|{source}]\n{}", seg.kind, seg.trust_tier, seg.content),
                    }));
                }
            }
            SegmentKind::MemoryRecall
            | SegmentKind::CompactedSummary
            | SegmentKind::AttachmentContext => {
                let source = seg.segment_id.as_str();
                let text = format!(
                    "[{:?}|{:?}|{source}]\n{}",
                    seg.kind, seg.trust_tier, seg.content
                );
                input.push(json!({
                    "role": "user",
                    "content": build_responses_user_content(&text, seg),
                }));
            }
        }
    }

    let mut obj = serde_json::Map::new();
    obj.insert("model".to_string(), json!(req.model));
    obj.insert("input".to_string(), Value::Array(input));
    obj.insert("stream".to_string(), json!(true));
    if !req.plan.active_tools.is_empty() {
        let tools: Vec<Value> = req
            .plan
            .active_tools
            .iter()
            .map(|s| {
                json!({
                    "type": "function",
                    "name": s.name,
                    "description": s.description,
                    "parameters": s.input_schema,
                })
            })
            .collect();
        obj.insert("tools".to_string(), Value::Array(tools));
    }
    if let Some(max_out) = req.max_output_tokens {
        obj.insert("max_output_tokens".to_string(), json!(max_out));
    }
    if let Some(temp) = req.temperature {
        obj.insert("temperature".to_string(), json!(temp));
    }
    if let Some(effort) = req
        .reasoning_effort
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        obj.insert("reasoning".to_string(), json!({ "effort": effort }));
    }

    Value::Object(obj)
}

fn build_responses_user_content(text: &str, seg: &CanonicalSegment) -> Value {
    let inline_images: Vec<(&str, &str)> = seg
        .attachments
        .iter()
        .filter_map(|att| att.parse_inline_image_base64())
        .collect();
    if inline_images.is_empty() {
        return json!(text);
    }

    let mut parts = Vec::with_capacity(inline_images.len() + usize::from(!text.is_empty()));
    if !text.is_empty() {
        parts.push(json!({
            "type": "input_text",
            "text": text,
        }));
    }
    for (mime, b64) in inline_images {
        parts.push(json!({
            "type": "input_image",
            "image_url": format!("data:{mime};base64,{b64}"),
        }));
    }
    Value::Array(parts)
}

fn resolve_responses_tool_index(
    chunk: &Value,
    acc: &mut ResponsesAccum,
) -> Result<usize, GatewayError> {
    if let Some(raw_idx) = chunk.get("output_index").filter(|v| !v.is_null()) {
        return parse_tool_index(Some(raw_idx), 0, "output_index");
    }
    if let Some(item_id) = chunk.get("item_id").and_then(Value::as_str)
        && !item_id.is_empty()
    {
        if let Some(&idx) = acc.item_id_to_index.get(item_id) {
            return Ok(idx);
        }
        if acc.tool_calls.len() >= MAX_TOOL_CALLS_PER_RESPONSE {
            return Err(GatewayError::Decode(format!(
                "tool call count exceeds maximum allowed {MAX_TOOL_CALLS_PER_RESPONSE}"
            )));
        }
        let synthetic = acc.next_synthetic_index;
        acc.next_synthetic_index = acc.next_synthetic_index.saturating_add(1);
        acc.item_id_to_index.insert(item_id.to_string(), synthetic);
        return Ok(synthetic);
    }
    Ok(0)
}

fn ensure_responses_tool_slot(acc: &mut ResponsesAccum, idx: usize) -> Result<(), GatewayError> {
    if !acc.tool_calls.contains_key(&idx) && acc.tool_calls.len() >= MAX_TOOL_CALLS_PER_RESPONSE {
        return Err(GatewayError::Decode(format!(
            "tool call count exceeds maximum allowed {MAX_TOOL_CALLS_PER_RESPONSE}"
        )));
    }
    Ok(())
}

fn migrate_responses_tool_slot(
    acc: &mut ResponsesAccum,
    item_id: Option<&str>,
    explicit_idx: Option<usize>,
) -> Result<usize, GatewayError> {
    let existing = item_id
        .filter(|s| !s.is_empty())
        .and_then(|id| acc.item_id_to_index.get(id).copied());

    let final_idx = match (explicit_idx, existing) {
        (Some(target), Some(prev)) if target != prev => {
            if let Some(prev_entry) = acc.tool_calls.remove(&prev) {
                let dst = acc.tool_calls.entry(target).or_default();
                if dst.id.is_empty() {
                    dst.id = prev_entry.id;
                }
                if dst.name.is_empty() {
                    dst.name = prev_entry.name;
                }
                if dst.arguments_buf.is_empty() {
                    dst.arguments_buf = prev_entry.arguments_buf;
                }
            }
            target
        }
        (Some(target), _) => target,
        (None, Some(prev)) => prev,
        (None, None) => {
            if let Some(id) = item_id.filter(|s| !s.is_empty()) {
                if acc.tool_calls.len() >= MAX_TOOL_CALLS_PER_RESPONSE {
                    return Err(GatewayError::Decode(format!(
                        "tool call count exceeds maximum allowed {MAX_TOOL_CALLS_PER_RESPONSE}"
                    )));
                }
                let synthetic = acc.next_synthetic_index;
                acc.next_synthetic_index = acc.next_synthetic_index.saturating_add(1);
                acc.item_id_to_index.insert(id.to_string(), synthetic);
                synthetic
            } else {
                acc.tool_calls.len()
            }
        }
    };

    if let Some(id) = item_id.filter(|s| !s.is_empty()) {
        acc.item_id_to_index.insert(id.to_string(), final_idx);
    }
    ensure_responses_tool_slot(acc, final_idx)?;
    Ok(final_idx)
}

fn apply_responses_metadata_and_usage(resp_obj: &Value, acc: &mut ResponsesAccum) {
    if let Some(model) = resp_obj.get("model").and_then(Value::as_str)
        && !model.trim().is_empty()
    {
        acc.model = Some(model.to_string());
    }
    if let Some(status) = resp_obj.get("status").and_then(Value::as_str)
        && !status.trim().is_empty()
    {
        acc.finish_reason = Some(status.to_string());
    }
    if let Some(usage_val) = resp_obj.get("usage").filter(|v| !v.is_null()) {
        match usage_val.as_object() {
            Some(usage) => {
                if let Some(v) =
                    parse_optional_u64(usage, "input_tokens", &mut acc.usage.invalid_observed)
                {
                    acc.usage.total_input_tokens = Some(v);
                }
                if let Some(v) = parse_nested_u64(
                    usage,
                    "input_tokens_details",
                    "cached_tokens",
                    &mut acc.usage.invalid_observed,
                ) {
                    acc.usage.cached_input_tokens = Some(v);
                }
                if let Some(v) =
                    parse_optional_u64(usage, "output_tokens", &mut acc.usage.invalid_observed)
                {
                    acc.usage.output_tokens = Some(v);
                }
                if let Some(v) = parse_nested_u64(
                    usage,
                    "output_tokens_details",
                    "reasoning_tokens",
                    &mut acc.usage.invalid_observed,
                ) {
                    acc.usage.reasoning_tokens = Some(v);
                }
            }
            None => acc.usage.mark_invalid(),
        }
    }
}

fn apply_openai_responses_sse_event<F>(
    event_name: Option<&str>,
    raw: &str,
    acc: &mut ResponsesAccum,
    emitted_any_delta: &mut bool,
    on_event: &mut F,
) -> Result<(), GatewayError>
where
    F: FnMut(OpenAiStreamDelta<'_>),
{
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(());
    }

    let chunk: Value = serde_json::from_str(trimmed).map_err(|err| {
        GatewayError::Decode(format!("failed to decode OpenAI Responses SSE JSON: {err}"))
    })?;

    let event_type = chunk
        .get("type")
        .and_then(Value::as_str)
        .or(event_name)
        .unwrap_or("");

    match event_type {
        "response.output_text.delta" => {
            if let Some(delta) = chunk.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                *emitted_any_delta = true;
                acc.output_text.push_str(delta);
                on_event(OpenAiStreamDelta::Text(delta));
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning.delta" => {
            if let Some(delta) = chunk.get("delta").and_then(Value::as_str)
                && !delta.is_empty()
            {
                *emitted_any_delta = true;
                acc.reasoning_content.push_str(delta);
                on_event(OpenAiStreamDelta::Reasoning(delta));
            }
        }
        "response.output_item.added" => {
            if let Some(item) = chunk.get("item")
                && item.get("type").and_then(Value::as_str) == Some("function_call")
            {
                *emitted_any_delta = true;
                let explicit_idx = chunk
                    .get("output_index")
                    .filter(|v| !v.is_null())
                    .map(|v| parse_tool_index(Some(v), 0, "output_index"))
                    .transpose()?;
                let item_id = item.get("id").and_then(Value::as_str);
                let idx = migrate_responses_tool_slot(acc, item_id, explicit_idx)?;
                let entry = acc.tool_calls.entry(idx).or_default();
                if let Some(cid) = item.get("call_id").and_then(Value::as_str).or(item_id)
                    && !cid.is_empty()
                {
                    entry.id = cid.to_string();
                }
                if let Some(name) = item.get("name").and_then(Value::as_str)
                    && !name.is_empty()
                {
                    entry.name = name.to_string();
                }
                if let Some(args) = item.get("arguments").and_then(Value::as_str)
                    && !args.is_empty()
                    && entry.arguments_buf.is_empty()
                {
                    entry.arguments_buf = args.to_string();
                }
            }
        }
        "response.function_call_arguments.delta" => {
            if let Some(delta) = chunk.get("delta").and_then(Value::as_str) {
                *emitted_any_delta = true;
                let idx = resolve_responses_tool_index(&chunk, acc)?;
                ensure_responses_tool_slot(acc, idx)?;
                let entry = acc.tool_calls.entry(idx).or_default();
                entry.arguments_buf.push_str(delta);
                if let Some(cid) = chunk.get("call_id").and_then(Value::as_str)
                    && entry.id.is_empty()
                {
                    entry.id = cid.to_string();
                }
                if let Some(name) = chunk.get("name").and_then(Value::as_str)
                    && entry.name.is_empty()
                {
                    entry.name = name.to_string();
                }
            }
        }
        "response.function_call_arguments.done" => {
            let idx = resolve_responses_tool_index(&chunk, acc)?;
            ensure_responses_tool_slot(acc, idx)?;
            let entry = acc.tool_calls.entry(idx).or_default();
            if let Some(args) = chunk.get("arguments").and_then(Value::as_str)
                && !args.is_empty()
            {
                *emitted_any_delta = true;
                entry.arguments_buf = args.to_string();
            }
            if let Some(cid) = chunk.get("call_id").and_then(Value::as_str)
                && entry.id.is_empty()
            {
                entry.id = cid.to_string();
            }
            if let Some(name) = chunk.get("name").and_then(Value::as_str)
                && entry.name.is_empty()
            {
                entry.name = name.to_string();
            }
        }
        "response.output_item.done" => {
            if let Some(item) = chunk.get("item")
                && item.get("type").and_then(Value::as_str) == Some("function_call")
            {
                *emitted_any_delta = true;
                let explicit_idx = chunk
                    .get("output_index")
                    .filter(|v| !v.is_null())
                    .map(|v| parse_tool_index(Some(v), 0, "output_index"))
                    .transpose()?;
                let item_id = item.get("id").and_then(Value::as_str);
                let idx = migrate_responses_tool_slot(acc, item_id, explicit_idx)?;
                let entry = acc.tool_calls.entry(idx).or_default();
                if let Some(cid) = item.get("call_id").and_then(Value::as_str).or(item_id)
                    && !cid.is_empty()
                {
                    entry.id = cid.to_string();
                }
                if let Some(name) = item.get("name").and_then(Value::as_str)
                    && !name.is_empty()
                {
                    entry.name = name.to_string();
                }
                if let Some(args) = item.get("arguments").and_then(Value::as_str)
                    && !args.is_empty()
                {
                    entry.arguments_buf = args.to_string();
                }
            }
        }
        "response.created"
        | "response.in_progress"
        | "response.completed"
        | "response.incomplete" => {
            let resp_obj = chunk.get("response").unwrap_or(&chunk);
            apply_responses_metadata_and_usage(resp_obj, acc);
        }
        "error" | "response.failed" => {
            let msg = chunk
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .or_else(|| {
                    chunk
                        .get("response")
                        .and_then(|r| r.get("error"))
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("unknown OpenAI Responses stream error");
            return Err(GatewayError::Decode(format!(
                "openai responses stream error: {msg}"
            )));
        }
        _ => {}
    }

    Ok(())
}

fn build_gemini_payload(req: &GatewayRequest) -> Value {
    let all_segments: Vec<&CanonicalSegment> = req
        .plan
        .stable_prefix_segments
        .iter()
        .chain(req.plan.dynamic_suffix_segments.iter())
        .collect();

    let answered_call_ids: HashSet<&str> = all_segments
        .iter()
        .filter(|seg| seg.kind == SegmentKind::ToolOutput)
        .filter_map(|seg| seg.tool_call_id.as_deref())
        .filter(|cid| !cid.is_empty())
        .collect();

    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();

    for seg in all_segments {
        match seg.kind {
            SegmentKind::System | SegmentKind::Developer => {
                if !seg.content.is_empty() {
                    system_parts.push(json!({ "text": seg.content }));
                }
            }
            SegmentKind::AssistantMessage => {
                let mut parts: Vec<Value> = Vec::new();
                if !seg.content.is_empty() {
                    parts.push(json!({ "text": seg.content }));
                }
                for tc in &seg.tool_calls {
                    if answered_call_ids.contains(tc.call_id.as_str()) {
                        let args = serde_json::from_str::<Value>(&tc.arguments_json)
                            .unwrap_or_else(|_| json!({}));
                        parts.push(json!({
                            "functionCall": {
                                "name": tc.tool_name,
                                "args": args,
                            }
                        }));
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({
                        "role": "model",
                        "parts": parts,
                    }));
                }
            }
            SegmentKind::ToolOutput => {
                if let Some(tool_name) = seg.tool_name.as_deref()
                    && seg.tool_call_id.is_some()
                {
                    contents.push(json!({
                        "role": "user",
                        "parts": [{
                            "functionResponse": {
                                "name": tool_name,
                                "response": { "output": seg.content },
                            }
                        }],
                    }));
                } else if !seg.content.is_empty() {
                    contents.push(json!({
                        "role": "user",
                        "parts": [{ "text": seg.content }],
                    }));
                }
            }
            SegmentKind::UserMessage
            | SegmentKind::MemoryRecall
            | SegmentKind::CompactedSummary
            | SegmentKind::AttachmentContext => {
                let mut parts: Vec<Value> = Vec::new();
                if !seg.content.is_empty() {
                    parts.push(json!({ "text": seg.content }));
                }
                for att in &seg.attachments {
                    if let Some((mime, b64)) = att.parse_inline_image_base64() {
                        parts.push(json!({
                            "inlineData": {
                                "mimeType": mime,
                                "data": b64,
                            }
                        }));
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({
                        "role": "user",
                        "parts": parts,
                    }));
                }
            }
        }
    }

    if contents.is_empty() {
        contents.push(json!({
            "role": "user",
            "parts": [{ "text": "." }],
        }));
    }

    let mut obj = serde_json::Map::new();
    if !system_parts.is_empty() {
        obj.insert(
            "systemInstruction".to_string(),
            json!({ "parts": system_parts }),
        );
    }
    obj.insert("contents".to_string(), Value::Array(contents));

    if !req.plan.active_tools.is_empty() {
        let decls: Vec<Value> = req
            .plan
            .active_tools
            .iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "description": s.description,
                    "parameters": s.input_schema,
                })
            })
            .collect();
        obj.insert(
            "tools".to_string(),
            json!([{ "functionDeclarations": decls }]),
        );
    }

    let mut gen_cfg = serde_json::Map::new();
    if let Some(max_out) = req.max_output_tokens {
        gen_cfg.insert("maxOutputTokens".to_string(), json!(max_out));
    }
    if let Some(temp) = req.temperature {
        gen_cfg.insert("temperature".to_string(), json!(temp));
    }
    if let Some(budget) = req.thinking_budget_tokens.filter(|&b| b > 0) {
        gen_cfg.insert(
            "thinkingConfig".to_string(),
            json!({ "thinkingBudget": budget }),
        );
    }
    if !gen_cfg.is_empty() {
        obj.insert("generationConfig".to_string(), Value::Object(gen_cfg));
    }

    Value::Object(obj)
}

fn apply_gemini_sse_data<F>(
    raw: &str,
    active_tools: &[ToolSchema],
    acc: &mut GeminiAccum,
    emitted_any_delta: &mut bool,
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
        .map_err(|err| GatewayError::Decode(format!("failed to decode Gemini SSE JSON: {err}")))?;

    if let Some(err_obj) = chunk.get("error") {
        let msg = err_obj
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| err_obj.to_string());
        return Err(GatewayError::Decode(format!("gemini stream error: {msg}")));
    }

    if let Some(model) = chunk.get("modelVersion").and_then(Value::as_str)
        && !model.trim().is_empty()
    {
        acc.model = Some(model.to_string());
    }

    if let Some(candidates_val) = chunk.get("candidates").filter(|v| !v.is_null()) {
        let Some(candidates) = candidates_val.as_array() else {
            return Err(GatewayError::Decode(
                "invalid Gemini SSE payload: 'candidates' must be an array".to_string(),
            ));
        };
        if let Some(candidate) = candidates.first() {
            if let Some(parts) = candidate
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str)
                        && !text.is_empty()
                    {
                        *emitted_any_delta = true;
                        let is_thought = part
                            .get("thought")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if is_thought {
                            acc.reasoning_content.push_str(text);
                            on_event(OpenAiStreamDelta::Reasoning(text));
                        } else {
                            acc.output_text.push_str(text);
                            on_event(OpenAiStreamDelta::Text(text));
                        }
                    }
                    if let Some(fc_val) = part.get("functionCall").filter(|v| !v.is_null()) {
                        let Some(fc) = fc_val.as_object() else {
                            return Err(GatewayError::Decode(
                                "invalid Gemini SSE payload: 'functionCall' must be an object"
                                    .to_string(),
                            ));
                        };
                        let Some(name) = fc
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        else {
                            return Err(GatewayError::Decode(
                                "invalid Gemini functionCall: missing non-empty name".to_string(),
                            ));
                        };
                        if acc.tool_calls.len() >= MAX_TOOL_CALLS_PER_RESPONSE {
                            return Err(GatewayError::Decode(format!(
                                "tool call count exceeds maximum allowed {MAX_TOOL_CALLS_PER_RESPONSE}"
                            )));
                        }
                        let args = match fc.get("args") {
                            None | Some(Value::Null) => json!({}),
                            Some(Value::Object(_)) => {
                                fc.get("args").cloned().unwrap_or_else(|| json!({}))
                            }
                            Some(Value::String(raw_args)) => {
                                parse_tool_arguments_object(raw_args, name)?
                            }
                            Some(_) => {
                                return Err(GatewayError::Decode(format!(
                                    "malformed Gemini functionCall args for '{name}': expected JSON object"
                                )));
                            }
                        };
                        *emitted_any_delta = true;
                        let access_mode = active_tools
                            .iter()
                            .find(|s| s.name == name)
                            .map_or(ToolAccessMode::Mutating, |s| s.access_mode);
                        let call_id = fc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("gemini_call_{}", acc.tool_calls.len()));
                        let call = ToolCallRequest {
                            call_id,
                            tool_name: name.to_string(),
                            arguments: args,
                            access_mode,
                            timeout_ms: None,
                        };
                        call.validate()?;
                        acc.tool_calls.push(call);
                    }
                }
            }
            if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str)
                && !reason.trim().is_empty()
            {
                acc.finish_reason = Some(reason.to_string());
            }
        }
    }

    if let Some(usage_val) = chunk.get("usageMetadata").filter(|v| !v.is_null()) {
        match usage_val.as_object() {
            Some(usage) => {
                if let Some(v) =
                    parse_optional_u64(usage, "promptTokenCount", &mut acc.usage.invalid_observed)
                {
                    acc.usage.total_input_tokens = Some(v);
                }
                if let Some(v) = parse_optional_u64(
                    usage,
                    "cachedContentTokenCount",
                    &mut acc.usage.invalid_observed,
                ) {
                    acc.usage.cached_input_tokens = Some(v);
                }
                if let Some(v) = parse_optional_u64(
                    usage,
                    "candidatesTokenCount",
                    &mut acc.usage.invalid_observed,
                ) {
                    acc.usage.output_tokens = Some(v);
                }
                if let Some(v) =
                    parse_optional_u64(usage, "thoughtsTokenCount", &mut acc.usage.invalid_observed)
                {
                    acc.usage.reasoning_tokens = Some(v);
                }
            }
            None => acc.usage.mark_invalid(),
        }
    }

    Ok(())
}
