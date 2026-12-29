use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::time::Duration;

use axon_cache::canonicalize_segment;
use axon_protocol::{
    CanonicalSegment, GatewayRequest, GatewayResponse, PromptPlan, SegmentKind, ToolAccessMode,
    ToolCallRequest, ToolSchema, sha256_hex,
};
use http::Method;
use http_body_util::BodyExt;
use hyper::body::Bytes;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::hardening::{
    MAX_TOOL_CALL_INDEX, MAX_TOOL_CALLS_PER_RESPONSE, UsageAccum, canonicalize_json_value,
    merge_stream_tool_name, parse_nested_u64, parse_optional_u64, parse_tool_arguments_object,
    parse_tool_index, sanitize_tool_name, validate_inline_image_attachments,
};
use crate::model_limits::{
    SseAttempt, adapt_max_tokens_on_400, is_max_tokens_param_unsupported,
    resolve_max_output_tokens, uses_max_completion_tokens,
};
use crate::{
    CancelToken, GatewayClient, GatewayError, SseDecoder, preserve_tools_append_only,
    sleep_with_cancel,
};

/// Derives a deterministic OpenAI `prompt_cache_key` from `plan.session_id` and the first
/// 32 lowercase hex characters of `plan.prefix_sha256`.
///
/// The returned key is always 54 ASCII bytes (`axon-<sess16>-<prefix32>`), well within
/// OpenAI's 64-character limit. Returns `None` when `plan.prefix_sha256` is empty.
#[must_use]
pub fn derive_prompt_cache_key(plan: &PromptPlan) -> Option<String> {
    let prefix_clean = plan.prefix_sha256.trim().to_ascii_lowercase();
    if prefix_clean.is_empty() {
        return None;
    }
    let prefix32: String = prefix_clean.chars().take(32).collect();
    let sess_digest = sha256_hex(plan.session_id.trim().as_bytes());
    let sess16 = &sess_digest[..16];
    Some(format!("axon-{sess16}-{prefix32}"))
}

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
    parameters: Value,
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
    max_completion_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_key: Option<String>,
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
    saw_done: bool,
    usage: UsageAccum,
    tool_calls: BTreeMap<usize, PendingOpenAiToolCall>,
}

#[derive(Debug)]
struct ResponsesAccum {
    model: Option<String>,
    output_text: String,
    reasoning_content: String,
    finish_reason: Option<String>,
    saw_terminal: bool,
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
            saw_terminal: false,
            usage: UsageAccum::default(),
            tool_calls: BTreeMap::new(),
            item_id_to_index: HashMap::new(),
            next_synthetic_index: MAX_TOOL_CALL_INDEX.saturating_add(1),
        }
    }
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
        let mut current_max =
            resolve_max_output_tokens(&self.config.endpoint_url, &req.model, req.max_output_tokens);
        let mut use_completion_field = uses_max_completion_tokens(&req.model);
        let mut flipped_completion_field = false;
        let serialize = |max_tok: u64, completion: bool| -> Result<Bytes, GatewayError> {
            let p = OpenAiChatRequest {
                model: &req.model,
                messages: build_openai_messages(
                    &req.plan.stable_prefix_segments,
                    &req.plan.dynamic_suffix_segments,
                ),
                tools: build_openai_tools(&req.plan.active_tools),
                stream: true,
                stream_options: OpenAiStreamOptions {
                    include_usage: true,
                },
                max_tokens: (!completion).then_some(max_tok),
                max_completion_tokens: completion.then_some(max_tok),
                temperature: req.temperature,
                reasoning_effort: req
                    .reasoning_effort
                    .as_deref()
                    .filter(|s| !s.trim().is_empty()),
                prompt_cache_key: self
                    .prompt_cache_key_enabled
                    .then(|| derive_prompt_cache_key(&req.plan))
                    .flatten(),
            };
            serde_json::to_vec(&p)
                .map(Bytes::from)
                .map_err(|e| GatewayError::Decode(format!("failed to serialize request: {e}")))
        };
        let mut body_bytes = serialize(current_max, use_completion_field)?;
        let url = self.endpoint_url(openai_chat_suffix(self.base_url.path()), None)?;
        let max_attempts = self.retry_policy.max_retries.saturating_add(1);
        let seed = req.request_id.as_u128() as u64;
        let deadline = Duration::from_millis(self.config.timeout_ms);
        let (mut attempt, mut adapt_retries) = (0usize, 0usize);

        while attempt < max_attempts {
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
            let (resp, conn_guard) = match self
                .send_sse_attempt_with_adapt(http_req, cancel, attempt, max_attempts, seed, |b| {
                    if !use_completion_field
                        && !flipped_completion_field
                        && is_max_tokens_param_unsupported(b)
                    {
                        use_completion_field = true;
                        flipped_completion_field = true;
                        return serialize(current_max, true).map(Some);
                    }
                    if let Some(cap) = adapt_max_tokens_on_400(
                        &self.config.endpoint_url,
                        &req.model,
                        http::StatusCode::BAD_REQUEST,
                        b,
                        current_max,
                        &mut adapt_retries,
                    ) {
                        current_max = cap;
                        return serialize(current_max, use_completion_field).map(Some);
                    }
                    Ok(None)
                })
                .await?
            {
                SseAttempt::Ok(active) => active.into_parts(),
                SseAttempt::RetryNow(new_body) => {
                    body_bytes = new_body;
                    continue;
                }
                SseAttempt::RetryNextAttempt => {
                    attempt += 1;
                    continue;
                }
            };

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
                let frame_err = match next_frame {
                    Ok(Some(Ok(frame))) => {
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
                        continue;
                    }
                    Ok(None) => break,
                    Ok(Some(Err(err))) => {
                        GatewayError::Transport(format!("OpenAI SSE read error: {err}"))
                    }
                    Err(_) => GatewayError::Transport("timed out reading OpenAI SSE frame".into()),
                };
                if !emitted_any_delta && attempt + 1 < max_attempts {
                    let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                    sleep_with_cancel(delay, cancel).await?;
                    retry_stream = true;
                    break;
                }
                return Err(frame_err);
            }

            if retry_stream {
                attempt += 1;
                continue;
            }

            if let Some(sse) = decoder.finish()? {
                apply_openai_sse_data(&sse.data, &mut acc, &mut emitted_any_delta, &mut on_event)?;
            }
            drop(body_stream);
            if !acc.saw_done && acc.finish_reason.is_none() {
                return Err(GatewayError::Transport(
                    "OpenAI SSE stream ended prematurely without [DONE] or finish_reason".into(),
                ));
            }
            conn_guard.release_if_reusable();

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

        let mut current_max =
            resolve_max_output_tokens(&self.config.endpoint_url, &req.model, req.max_output_tokens);
        let serialize = |max_tok: u64| -> Result<Bytes, GatewayError> {
            let p = build_openai_responses_payload(req, self.prompt_cache_key_enabled, max_tok);
            serde_json::to_vec(&p).map(Bytes::from).map_err(|e| {
                GatewayError::Decode(format!("failed to serialize Responses request: {e}"))
            })
        };
        let mut body_bytes = serialize(current_max)?;
        let url = self.endpoint_url(openai_responses_suffix(self.base_url.path()), None)?;
        let max_attempts = self.retry_policy.max_retries.saturating_add(1);
        let seed = req.request_id.as_u128() as u64;
        let deadline = Duration::from_millis(self.config.timeout_ms);
        let (mut attempt, mut adapt_retries) = (0usize, 0usize);

        while attempt < max_attempts {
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
            let (resp, conn_guard) = match self
                .send_sse_attempt_with_adapt(http_req, cancel, attempt, max_attempts, seed, |b| {
                    if let Some(cap) = adapt_max_tokens_on_400(
                        &self.config.endpoint_url,
                        &req.model,
                        http::StatusCode::BAD_REQUEST,
                        b,
                        current_max,
                        &mut adapt_retries,
                    ) {
                        current_max = cap;
                        return serialize(current_max).map(Some);
                    }
                    Ok(None)
                })
                .await?
            {
                SseAttempt::Ok(active) => active.into_parts(),
                SseAttempt::RetryNow(new_body) => {
                    body_bytes = new_body;
                    continue;
                }
                SseAttempt::RetryNextAttempt => {
                    attempt += 1;
                    continue;
                }
            };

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
                let frame_err = match next_frame {
                    Ok(Some(Ok(frame))) => {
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
                        continue;
                    }
                    Ok(None) => break,
                    Ok(Some(Err(err))) => {
                        GatewayError::Transport(format!("OpenAI Responses SSE read error: {err}"))
                    }
                    Err(_) => GatewayError::Transport(
                        "timed out reading OpenAI Responses SSE frame".into(),
                    ),
                };
                if !emitted_any_delta && attempt + 1 < max_attempts {
                    let delay = self.retry_policy.backoff_delay(attempt, seed, None);
                    sleep_with_cancel(delay, cancel).await?;
                    retry_stream = true;
                    break;
                }
                return Err(frame_err);
            }

            if retry_stream {
                attempt += 1;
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
            drop(body_stream);
            if !acc.saw_terminal && acc.finish_reason.is_none() {
                return Err(GatewayError::Transport(
                    "OpenAI Responses SSE stream ended prematurely without terminal event".into(),
                ));
            }
            conn_guard.release_if_reusable();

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
}

fn build_openai_tools(schemas: &[ToolSchema]) -> Vec<OpenAiToolDef<'_>> {
    preserve_tools_append_only(schemas)
        .into_iter()
        .map(|s| OpenAiToolDef {
            kind: "function",
            function: OpenAiToolFunction {
                name: &s.name,
                description: &s.description,
                parameters: canonicalize_json_value(&s.input_schema),
            },
        })
        .collect()
}

fn resolve_missing_tool_index(
    pending: &BTreeMap<usize, PendingOpenAiToolCall>,
    id: Option<&str>,
) -> Result<usize, GatewayError> {
    if let Some(cid) = id.filter(|s| !s.is_empty()) {
        if let Some((&idx, _)) = pending.iter().find(|(_, e)| e.id == cid) {
            return Ok(idx);
        }
        if let Some((&idx, _)) = pending.iter().find(|(_, e)| e.id.is_empty()) {
            return Ok(idx);
        }
        if !pending.is_empty() {
            let next = pending
                .keys()
                .next_back()
                .map_or(0, |k| k.saturating_add(1));
            if next > MAX_TOOL_CALL_INDEX {
                return Err(GatewayError::Decode(format!(
                    "tool call index {next} exceeds maximum allowed index {MAX_TOOL_CALL_INDEX}"
                )));
            }
            return Ok(next);
        }
    }
    Ok(pending.keys().next_back().copied().unwrap_or(0))
}

fn finalize_openai_tool_calls(
    pending: BTreeMap<usize, PendingOpenAiToolCall>,
    active_tools: &[ToolSchema],
) -> Result<Vec<ToolCallRequest>, GatewayError> {
    let mut out = Vec::with_capacity(pending.len());
    for (idx, tc) in pending {
        let name = sanitize_tool_name(&tc.name);
        if name.is_empty() {
            if !tc.id.trim().is_empty()
                || !tc.arguments_buf.trim().is_empty()
                || !tc.name.is_empty()
            {
                return Err(GatewayError::Decode(format!(
                    "incomplete tool call at index {idx}: missing or invalid function name"
                )));
            }
            continue;
        }
        let arguments = parse_tool_arguments_object(&tc.arguments_buf, &name)?;
        let access_mode = active_tools
            .iter()
            .find(|s| s.name == name)
            .map_or(ToolAccessMode::Mutating, |s| s.access_mode);
        let call_id = if tc.id.trim().is_empty() {
            format!("call_{idx}")
        } else {
            tc.id
        };
        let call = ToolCallRequest {
            call_id,
            tool_name: name,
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
    let canonical_all: Vec<CanonicalSegment> = stable_prefix
        .iter()
        .chain(dynamic_suffix.iter())
        .map(canonicalize_segment)
        .collect();

    let answered_call_ids: HashSet<&str> = canonical_all
        .iter()
        .filter(|seg| seg.kind == SegmentKind::ToolOutput)
        .filter_map(|seg| seg.tool_call_id.as_deref())
        .filter(|cid| !cid.is_empty())
        .collect();

    let declared_call_ids: HashSet<&str> = canonical_all
        .iter()
        .filter(|seg| seg.kind == SegmentKind::AssistantMessage)
        .flat_map(|seg| seg.tool_calls.iter())
        .map(|tc| tc.call_id.as_str())
        .filter(|cid| answered_call_ids.contains(cid))
        .collect();

    canonical_all
        .iter()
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
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed == "[DONE]" {
        acc.saw_done = true;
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
                    .filter(|s| !s.is_empty())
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
                        let index = match item.get("index").filter(|v| !v.is_null()) {
                            Some(v) => parse_tool_index(Some(v), 0, "index")?,
                            None => resolve_missing_tool_index(
                                &acc.tool_calls,
                                item.get("id").and_then(Value::as_str),
                            )?,
                        };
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
                            if let Some(name) = func.get("name").and_then(Value::as_str) {
                                merge_stream_tool_name(&mut entry.name, name);
                            }
                            if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                                entry.arguments_buf.push_str(args);
                            }
                        }
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
                && !reason.trim().is_empty()
            {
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

fn build_openai_responses_payload(
    req: &GatewayRequest,
    prompt_cache_key_enabled: bool,
    max_output_tokens: u64,
) -> Value {
    let all_segments: Vec<CanonicalSegment> = req
        .plan
        .stable_prefix_segments
        .iter()
        .chain(req.plan.dynamic_suffix_segments.iter())
        .map(canonicalize_segment)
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
    for seg in &all_segments {
        match seg.kind {
            SegmentKind::System | SegmentKind::Developer => {
                input.push(json!({ "role": "system", "content": seg.content }));
            }
            SegmentKind::UserMessage => {
                input.push(json!({ "role": "user", "content": build_responses_user_content(&seg.content, seg) }));
            }
            SegmentKind::AssistantMessage => {
                if !seg.content.is_empty() {
                    input.push(json!({ "role": "assistant", "content": seg.content }));
                }
                for tc in &seg.tool_calls {
                    if answered_call_ids.contains(tc.call_id.as_str()) {
                        input.push(json!({ "type": "function_call", "call_id": tc.call_id, "name": tc.tool_name, "arguments": tc.arguments_json }));
                    }
                }
            }
            SegmentKind::ToolOutput => {
                if let Some(cid) = seg.tool_call_id.as_deref()
                    && declared_call_ids.contains(cid)
                {
                    input.push(json!({ "type": "function_call_output", "call_id": cid, "output": seg.content }));
                } else {
                    let source = seg.segment_id.as_str();
                    input.push(json!({ "role": "user", "content": format!("[{:?}|{:?}|{source}]\n{}", seg.kind, seg.trust_tier, seg.content) }));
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
        let tools: Vec<Value> = preserve_tools_append_only(&req.plan.active_tools)
            .into_iter()
            .map(|s| {
                json!({
                    "type": "function",
                    "name": s.name,
                    "description": s.description,
                    "parameters": canonicalize_json_value(&s.input_schema),
                })
            })
            .collect();
        obj.insert("tools".to_string(), Value::Array(tools));
    }
    obj.insert("max_output_tokens".to_string(), json!(max_output_tokens));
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
    if prompt_cache_key_enabled && let Some(key) = derive_prompt_cache_key(&req.plan) {
        obj.insert("prompt_cache_key".to_string(), json!(key));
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

fn is_terminal_responses_status(status: &str) -> bool {
    matches!(status, "completed" | "incomplete" | "failed" | "cancelled")
}

fn apply_responses_metadata_and_usage(resp_obj: &Value, acc: &mut ResponsesAccum) {
    if let Some(model) = resp_obj.get("model").and_then(Value::as_str)
        && !model.trim().is_empty()
    {
        acc.model = Some(model.to_string());
    }
    if let Some(status) = resp_obj
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        && is_terminal_responses_status(status)
    {
        acc.finish_reason = Some(status.to_string());
        acc.saw_terminal = true;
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

fn apply_responses_fc_item(
    acc: &mut ResponsesAccum,
    chunk: &Value,
    overwrite_args: bool,
) -> Result<(), GatewayError> {
    let Some(item) = chunk.get("item") else {
        return Ok(());
    };
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return Ok(());
    }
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
    if let Some(name) = item.get("name").and_then(Value::as_str) {
        merge_stream_tool_name(&mut entry.name, name);
    }
    if let Some(args) = item.get("arguments").and_then(Value::as_str)
        && !args.is_empty()
        && (overwrite_args || entry.arguments_buf.is_empty())
    {
        entry.arguments_buf = args.to_string();
    }
    Ok(())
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
        "response.output_item.added" => apply_responses_fc_item(acc, &chunk, false)?,
        "response.function_call_arguments.delta" => {
            if let Some(delta) = chunk.get("delta").and_then(Value::as_str) {
                let idx = resolve_responses_tool_index(&chunk, acc)?;
                ensure_responses_tool_slot(acc, idx)?;
                let entry = acc.tool_calls.entry(idx).or_default();
                entry.arguments_buf.push_str(delta);
                if let Some(cid) = chunk.get("call_id").and_then(Value::as_str)
                    && entry.id.is_empty()
                {
                    entry.id = cid.to_string();
                }
                if let Some(name) = chunk.get("name").and_then(Value::as_str) {
                    merge_stream_tool_name(&mut entry.name, name);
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
                entry.arguments_buf = args.to_string();
            }
            if let Some(cid) = chunk.get("call_id").and_then(Value::as_str)
                && entry.id.is_empty()
            {
                entry.id = cid.to_string();
            }
            if let Some(name) = chunk.get("name").and_then(Value::as_str) {
                merge_stream_tool_name(&mut entry.name, name);
            }
        }
        "response.output_item.done" => apply_responses_fc_item(acc, &chunk, true)?,
        "response.created" | "response.in_progress" => {
            let resp_obj = chunk.get("response").unwrap_or(&chunk);
            apply_responses_metadata_and_usage(resp_obj, acc);
        }
        "response.completed" | "response.incomplete" => {
            acc.saw_terminal = true;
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axon_protocol::{
        CanonicalSegment, GatewayRequest, PromptPlan, ProtocolVersion, SegmentKind, SessionMode,
        TrustTier, UsageProvenance, sha256_hex,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    use super::{ResponsesAccum, apply_openai_responses_sse_event};
    use crate::{GatewayClient, GatewayConfig, GatewayError, ProviderAuth, RetryPolicy};

    fn sample_req() -> GatewayRequest {
        let seg = CanonicalSegment::new(
            "s1",
            SegmentKind::System,
            TrustTier::User,
            true,
            "sys",
            vec![],
        );
        let digest = sha256_hex(seg.content.as_bytes());
        GatewayRequest {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: Uuid::new_v4(),
            model: "gpt-5".to_string(),
            plan: PromptPlan {
                plan_id: Uuid::new_v4(),
                session_id: "sess-eof".to_string(),
                session_mode: SessionMode::ColdStart,
                model_id: "gpt-5".to_string(),
                provider_id: "p".to_string(),
                stable_prefix_segments: vec![seg],
                dynamic_suffix_segments: vec![],
                active_tools: vec![],
                prefix_bytes: 3,
                prefix_sha256: digest.clone(),
                plan_fingerprint: digest,
                compile_duration_us: 0,
                reused_from_plan_id: None,
            },
            stream: true,
            max_output_tokens: Some(128),
            temperature: Some(0.0),
            reasoning_effort: None,
            thinking_budget_tokens: None,
        }
    }

    #[test]
    fn responses_ignores_non_terminal_statuses_in_finish_reason() {
        let mut acc = ResponsesAccum::default();
        let mut emitted = false;
        apply_openai_responses_sse_event(
            Some("response.created"),
            r#"{"type":"response.created","response":{"model":"gpt-5","status":"created"}}"#,
            &mut acc,
            &mut emitted,
            &mut |_| {},
        )
        .expect("created ok");
        apply_openai_responses_sse_event(
            Some("response.in_progress"),
            r#"{"type":"response.in_progress","response":{"status":"in_progress"}}"#,
            &mut acc,
            &mut emitted,
            &mut |_| {},
        )
        .expect("in_progress ok");
        assert_eq!(acc.model.as_deref(), Some("gpt-5"));
        assert_eq!(acc.finish_reason, None);
        assert!(!acc.saw_terminal);

        apply_openai_responses_sse_event(
            Some("response.incomplete"),
            r#"{"type":"response.incomplete","response":{"status":"incomplete"}}"#,
            &mut acc,
            &mut emitted,
            &mut |_| {},
        )
        .expect("incomplete ok");
        assert_eq!(acc.finish_reason.as_deref(), Some("incomplete"));
        assert!(acc.saw_terminal);
    }

    #[tokio::test]
    async fn responses_premature_eof_errors_without_recycling_keepalive_conn() {
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let conn_idx = accepts_srv.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let sse = if conn_idx == 0 {
                            concat!(
                                "event: response.created\n",
                                "data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-5\",\"status\":\"created\"}}\n\n",
                                "event: response.in_progress\n",
                                "data: {\"type\":\"response.in_progress\",\"response\":{\"status\":\"in_progress\"}}\n\n",
                                "event: response.output_text.delta\n",
                                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n"
                            )
                        } else {
                            concat!(
                                "event: response.output_text.delta\n",
                                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                                "event: response.completed\n",
                                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
                            )
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{sse}",
                            sse.len()
                        );
                        if stream.write_all(resp.as_bytes()).await.is_err() {
                            break;
                        }
                        let _ = stream.flush().await;
                    }
                });
            }
        });

        let client = GatewayClient::new(GatewayConfig {
            provider_id: "p".to_string(),
            endpoint_url: format!("http://{addr}/v1"),
            default_model: "gpt-5".to_string(),
            auth: ProviderAuth::None,
            timeout_ms: 2_000,
            expected_provenance: UsageProvenance::SimulatedMockServer,
        })
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());

        let err = client
            .send_openai_responses_stream_cancellable(&sample_req(), None, |_| {})
            .await
            .expect_err("premature EOF must fail");
        assert!(matches!(err, GatewayError::Transport(_)), "got {err:?}");

        let ok = client
            .send_openai_responses_stream_cancellable(&sample_req(), None, |_| {})
            .await
            .expect("second request with terminal event must succeed");
        assert_eq!(ok.output_text, "ok");
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "truncated keep-alive connection must not be recycled"
        );
        server.abort();
    }
}
