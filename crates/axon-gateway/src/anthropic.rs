use axon_protocol::context_meter::ReasoningEffortLevel;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use axon_cache::{CacheBreakpointPolicy, canonicalize_segment, plan_cache_breakpoints};
use axon_protocol::{
    CanonicalSegment, GatewayRequest, GatewayResponse, SegmentKind, ToolAccessMode,
    ToolCallRequest, ToolSchema,
};
use http::{
    Method, Request,
    header::{ACCEPT, CONTENT_TYPE, HOST, HeaderName, HeaderValue},
};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::timeout;
use url::Url;

use crate::hardening::{
    MAX_TOOL_CALLS_PER_RESPONSE, UsageAccum, canonicalize_json_value, merge_stream_tool_name,
    parse_nested_u64, parse_optional_u64, parse_tool_arguments_object, parse_tool_index,
    sanitize_tool_name, validate_inline_image_attachments,
};
use crate::model_limits::{SseAttempt, adapt_max_tokens_on_400, resolve_max_output_tokens};
use crate::{
    CancelToken, GatewayClient, GatewayError, OpenAiStreamDelta, ProviderAuth, SseDecoder,
    preserve_tools_append_only, sleep_with_cancel,
};

const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_VERSION_HEADER: &str = "anthropic-version";
const ANTHROPIC_API_KEY_HEADER: &str = "x-api-key";
const MAX_CACHE_BREAKPOINTS: usize = 4;

#[derive(Debug, Clone, Copy, Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
}

impl CacheControl {
    const fn ephemeral() -> Self {
        Self { kind: "ephemeral" }
    }
}

#[derive(Debug, Serialize)]
struct AnthropicSystemBlock {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
struct AnthropicImageSource {
    #[serde(rename = "type")]
    kind: &'static str,
    media_type: String,
    data: String,
}

impl std::fmt::Debug for AnthropicImageSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicImageSource")
            .field("kind", &self.kind)
            .field("media_type", &self.media_type)
            .field("data", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
enum AnthropicContentBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "image")]
    Image {
        source: AnthropicImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

impl AnthropicContentBlock {
    fn set_cache_control(&mut self, cc: CacheControl) {
        match self {
            Self::Text { cache_control, .. }
            | Self::Image { cache_control, .. }
            | Self::ToolUse { cache_control, .. }
            | Self::ToolResult { cache_control, .. } => {
                *cache_control = Some(cc);
            }
        }
    }
}

#[derive(Debug, Serialize)]
struct AnthropicMessage {
    role: &'static str,
    content: Vec<AnthropicContentBlock>,
}

#[derive(Debug, Serialize)]
struct AnthropicToolDef<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Debug, Serialize)]
struct AnthropicThinkingConfig {
    #[serde(rename = "type")]
    kind: &'static str,
    budget_tokens: u64,
}

#[derive(Debug, Serialize)]
struct AnthropicMessagesRequest<'a> {
    model: &'a str,
    max_tokens: u64,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<AnthropicThinkingConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<AnthropicSystemBlock>,
    messages: Vec<AnthropicMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicToolDef<'a>>,
}

#[derive(Debug, Default)]
struct PendingAnthropicToolCall {
    id: String,
    name: String,
    input_buf: String,
    initial_input: Option<Value>,
}

#[derive(Debug, Default)]
struct AnthropicAccum {
    model: Option<String>,
    output_text: String,
    reasoning_content: String,
    stop_reason: Option<String>,
    usage: UsageAccum,
    tool_calls: BTreeMap<usize, PendingAnthropicToolCall>,
    message_stopped: bool,
}

impl GatewayClient {
    pub async fn send_anthropic_messages_stream<F>(
        &self,
        req: &GatewayRequest,
        on_event: F,
    ) -> Result<GatewayResponse, GatewayError>
    where
        F: FnMut(OpenAiStreamDelta<'_>),
    {
        self.send_anthropic_messages_stream_cancellable(req, None, on_event)
            .await
    }

    /// Streams Anthropic Messages SSE deltas with cooperative cancellation.
    pub async fn send_anthropic_messages_stream_cancellable<F>(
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
        let serialize = |max_tok: u64, clamp: bool| -> Result<(Bytes, u64), GatewayError> {
            let p = build_anthropic_messages_payload(req, max_tok, clamp)?;
            let effective_max = p.max_tokens;
            let bytes = serde_json::to_vec(&p)
                .map(Bytes::from)
                .map_err(|e| GatewayError::Decode(format!("failed to serialize request: {e}")))?;
            Ok((bytes, effective_max))
        };
        let (mut body_bytes, mut sent_max) = serialize(current_max, false)?;
        let url = self.endpoint_url(anthropic_messages_suffix(self.base_url.path()), None)?;
        let max_attempts = self.retry_policy.max_retries.saturating_add(1);
        let seed = req.request_id.as_u128() as u64;
        let deadline = Duration::from_millis(self.config.timeout_ms);
        let (mut attempt, mut adapt_retries) = (0usize, 0usize);

        while attempt < max_attempts {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(GatewayError::Cancelled);
            }
            let http_req = self.build_anthropic_http_request(&url, body_bytes.clone())?;
            let (resp, _conn_guard) = match self
                .send_sse_attempt_with_adapt(http_req, cancel, attempt, max_attempts, seed, |b| {
                    if let Some(cap) = adapt_max_tokens_on_400(
                        &self.config.endpoint_url,
                        &req.model,
                        http::StatusCode::BAD_REQUEST,
                        b,
                        sent_max,
                        &mut adapt_retries,
                    ) {
                        current_max = cap;
                        let (new_body, new_sent) = serialize(current_max, true)?;
                        sent_max = new_sent;
                        return Ok(Some(new_body));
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
            let mut acc = AnthropicAccum::default();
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
                            GatewayError::Transport("timed out reading Anthropic SSE frame".into());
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
                            GatewayError::Transport(format!("Anthropic SSE read error: {err}"));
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
                        apply_anthropic_sse_event(
                            sse.event.as_deref(),
                            &sse.data,
                            &mut acc,
                            &mut emitted_any_delta,
                            &mut on_event,
                        )?;
                        if acc.message_stopped {
                            break;
                        }
                    }
                    if acc.message_stopped {
                        break;
                    }
                }
            }

            if retry_stream {
                attempt += 1;
                continue;
            }

            if !acc.message_stopped
                && let Some(sse) = decoder.finish()?
            {
                apply_anthropic_sse_event(
                    sse.event.as_deref(),
                    &sse.data,
                    &mut acc,
                    &mut emitted_any_delta,
                    &mut on_event,
                )?;
            }
            if !acc.message_stopped {
                return Err(GatewayError::Transport(
                    "Anthropic SSE stream ended prematurely without message_stop".into(),
                ));
            }

            let usage = acc.usage.finalize(
                self.config.expected_provenance,
                "anthropic_messages",
                &self.config.provider_id,
                true,
            );

            let tool_calls = finalize_anthropic_tool_calls(acc.tool_calls, &req.plan.active_tools)?;

            return Ok(GatewayResponse {
                protocol_version: req.protocol_version,
                request_id: req.request_id,
                model: acc.model.unwrap_or_else(|| req.model.clone()),
                output_text: acc.output_text,
                reasoning_content: (!acc.reasoning_content.is_empty())
                    .then_some(acc.reasoning_content),
                tool_calls,
                usage,
                finish_reason: acc.stop_reason,
            });
        }

        Err(GatewayError::Transport(
            "Anthropic request exhausted retry attempts".to_string(),
        ))
    }

    fn build_anthropic_http_request(
        &self,
        url: &Url,
        body: Bytes,
    ) -> Result<Request<Full<Bytes>>, GatewayError> {
        let path_and_query = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        };
        let host_header = format_host_header(url)?;

        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(path_and_query)
            .header(HOST, host_header)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "text/event-stream")
            .header(
                HeaderName::from_static(ANTHROPIC_VERSION_HEADER),
                HeaderValue::from_static(ANTHROPIC_VERSION),
            );

        if let ProviderAuth::Bearer(token) = &self.config.auth {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                let value = HeaderValue::from_str(trimmed).map_err(|err| {
                    GatewayError::InvalidConfig(format!("invalid x-api-key header: {err}"))
                })?;
                builder = builder.header(HeaderName::from_static(ANTHROPIC_API_KEY_HEADER), value);
            }
        }

        builder
            .body(Full::new(body))
            .map_err(|err| GatewayError::Transport(format!("failed to build HTTP request: {err}")))
    }
}

fn format_host_header(url: &Url) -> Result<String, GatewayError> {
    let host = url
        .host_str()
        .ok_or_else(|| GatewayError::InvalidConfig("endpoint_url missing host".to_string()))?;
    Ok(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

fn anthropic_messages_suffix(base_path: &str) -> &'static str {
    let trimmed = base_path.trim_end_matches('/');
    if trimmed.ends_with("/v1/messages") {
        ""
    } else if trimmed.ends_with("/v1") {
        "/messages"
    } else {
        "/v1/messages"
    }
}

fn build_anthropic_messages_payload(
    req: &GatewayRequest,
    max_tokens_override: u64,
    clamp_thinking: bool,
) -> Result<AnthropicMessagesRequest<'_>, GatewayError> {
    let canonical_all: Vec<CanonicalSegment> = req
        .plan
        .stable_prefix_segments
        .iter()
        .chain(req.plan.dynamic_suffix_segments.iter())
        .map(canonicalize_segment)
        .collect();

    let policy = CacheBreakpointPolicy {
        max_breakpoints: MAX_CACHE_BREAKPOINTS,
        min_prefix_bytes: 0,
        chars_per_token_estimate: 4,
    };
    let breakpoint_plan = plan_cache_breakpoints(&canonical_all, &policy, None).map_err(|err| {
        GatewayError::InvalidConfig(format!("cache breakpoint plan failed: {err}"))
    })?;
    let stable_count = breakpoint_plan.stable_prefix_segments;

    let tool_output_ids: HashSet<&str> = canonical_all
        .iter()
        .filter(|seg| seg.kind == SegmentKind::ToolOutput)
        .filter_map(|seg| seg.tool_call_id.as_deref())
        .filter(|cid| !cid.is_empty())
        .collect();

    let mut emitted_tool_use_ids: HashSet<String> = HashSet::new();
    let mut system: Vec<AnthropicSystemBlock> = Vec::new();
    let mut messages: Vec<AnthropicMessage> = Vec::new();
    let mut last_cacheable_system_idx: Option<usize> = None;
    let mut cacheable_msg_targets: Vec<(usize, usize)> = Vec::new();
    let mut push_cacheable = |is_stable: bool, msgs: &[AnthropicMessage]| {
        if is_stable
            && let Some(last) = msgs.last()
            && !last.content.is_empty()
        {
            cacheable_msg_targets.push((msgs.len() - 1, last.content.len() - 1));
        }
    };

    for (idx, seg) in canonical_all.iter().enumerate() {
        let is_stable = idx < stable_count;

        match seg.kind {
            SegmentKind::System | SegmentKind::Developer => {
                if !seg.content.is_empty() {
                    let sys_idx = system.len();
                    system.push(AnthropicSystemBlock {
                        kind: "text",
                        text: seg.content.clone(),
                        cache_control: None,
                    });
                    if is_stable {
                        last_cacheable_system_idx = Some(sys_idx);
                    }
                }
            }
            SegmentKind::AssistantMessage => {
                let mut blocks: Vec<AnthropicContentBlock> = Vec::new();
                if !seg.content.is_empty() {
                    blocks.push(AnthropicContentBlock::Text {
                        text: seg.content.clone(),
                        cache_control: None,
                    });
                }
                for tc in &seg.tool_calls {
                    if tool_output_ids.contains(tc.call_id.as_str()) {
                        let input = serde_json::from_str::<Value>(&tc.arguments_json)
                            .ok()
                            .filter(Value::is_object)
                            .map(|v| canonicalize_json_value(&v))
                            .unwrap_or_else(|| json!({}));
                        emitted_tool_use_ids.insert(tc.call_id.clone());
                        blocks.push(AnthropicContentBlock::ToolUse {
                            id: tc.call_id.clone(),
                            name: tc.tool_name.clone(),
                            input,
                            cache_control: None,
                        });
                    }
                }
                if !blocks.is_empty() {
                    push_or_merge_message(&mut messages, "assistant", blocks);
                    push_cacheable(is_stable, &messages);
                }
            }
            SegmentKind::ToolOutput => {
                if let Some(cid) = seg.tool_call_id.as_deref()
                    && emitted_tool_use_ids.contains(cid)
                {
                    push_or_merge_message(
                        &mut messages,
                        "user",
                        vec![AnthropicContentBlock::ToolResult {
                            tool_use_id: cid.to_string(),
                            content: seg.content.clone(),
                            cache_control: None,
                        }],
                    );
                    push_cacheable(is_stable, &messages);
                } else if !seg.content.is_empty() {
                    push_or_merge_message(
                        &mut messages,
                        "user",
                        vec![AnthropicContentBlock::Text {
                            text: seg.content.clone(),
                            cache_control: None,
                        }],
                    );
                    push_cacheable(is_stable, &messages);
                }
            }
            SegmentKind::UserMessage
            | SegmentKind::MemoryRecall
            | SegmentKind::CompactedSummary
            | SegmentKind::AttachmentContext => {
                let mut blocks: Vec<AnthropicContentBlock> = Vec::new();
                if !seg.content.is_empty() {
                    blocks.push(AnthropicContentBlock::Text {
                        text: seg.content.clone(),
                        cache_control: None,
                    });
                }
                for att in &seg.attachments {
                    if let Some((mime, b64)) = att.parse_inline_image_base64() {
                        blocks.push(AnthropicContentBlock::Image {
                            source: AnthropicImageSource {
                                kind: "base64",
                                media_type: mime.to_string(),
                                data: b64.to_string(),
                            },
                            cache_control: None,
                        });
                    }
                }
                if !blocks.is_empty() {
                    push_or_merge_message(&mut messages, "user", blocks);
                    push_cacheable(is_stable, &messages);
                }
            }
        }
    }

    if messages.is_empty() {
        messages.push(AnthropicMessage {
            role: "user",
            content: vec![AnthropicContentBlock::Text {
                text: ".".to_string(),
                cache_control: None,
            }],
        });
    }

    let mut tools: Vec<AnthropicToolDef<'_>> = preserve_tools_append_only(&req.plan.active_tools)
        .into_iter()
        .map(|s| AnthropicToolDef {
            name: &s.name,
            description: &s.description,
            input_schema: canonicalize_json_value(&s.input_schema),
            cache_control: None,
        })
        .collect();

    // Strengthened 3-tier Anthropic breakpoint strategy (strictly <= 4 markers total):
    // 1. Progressive core tools tail (`load_tools`) when extended tools are appended, plus tools tail
    // 2. System prompt tail
    // 3. Most recent stable message history blocks (remaining budget)
    let mut placed_markers: usize = 0;
    let tools_prefix_len = tools.len().saturating_sub(1);
    if placed_markers < MAX_CACHE_BREAKPOINTS
        && let Some(core_tail) = tools
            .iter_mut()
            .take(tools_prefix_len)
            .find(|t| t.name == "load_tools")
    {
        core_tail.cache_control = Some(CacheControl::ephemeral());
        placed_markers += 1;
    }
    if placed_markers < MAX_CACHE_BREAKPOINTS
        && let Some(last_tool) = tools.last_mut()
    {
        last_tool.cache_control = Some(CacheControl::ephemeral());
        placed_markers += 1;
    }
    if placed_markers < MAX_CACHE_BREAKPOINTS
        && let Some(sys_idx) = last_cacheable_system_idx
        && let Some(sys_block) = system.get_mut(sys_idx)
    {
        sys_block.cache_control = Some(CacheControl::ephemeral());
        placed_markers += 1;
    }
    let remaining = MAX_CACHE_BREAKPOINTS.saturating_sub(placed_markers);
    if remaining > 0 {
        let mut unique_targets: Vec<(usize, usize)> = Vec::new();
        for target in cacheable_msg_targets.into_iter().rev() {
            if !unique_targets.contains(&target) {
                unique_targets.push(target);
                if unique_targets.len() == remaining {
                    break;
                }
            }
        }
        unique_targets.reverse();
        for (msg_idx, block_idx) in unique_targets {
            if let Some(msg) = messages.get_mut(msg_idx)
                && let Some(block) = msg.content.get_mut(block_idx)
            {
                block.set_cache_control(CacheControl::ephemeral());
                placed_markers += 1;
            }
        }
    }

    if !req.plan.stable_prefix_segments.is_empty()
        && placed_markers == 0
        && let Some(last_sys) = system.last_mut()
    {
        last_sys.cache_control = Some(CacheControl::ephemeral());
    }

    let mut max_tokens = max_tokens_override;
    let thinking = req
        .thinking_budget_tokens
        .filter(|&budget| budget > 0)
        .or_else(|| ReasoningEffortLevel::budget_for_effort(req.reasoning_effort.as_deref()))
        .and_then(|budget| {
            if clamp_thinking && budget >= max_tokens {
                (max_tokens > 1024).then_some(AnthropicThinkingConfig {
                    kind: "enabled",
                    budget_tokens: max_tokens - 1024,
                })
            } else {
                if max_tokens <= budget {
                    max_tokens = budget.saturating_add(1024);
                }
                Some(AnthropicThinkingConfig {
                    kind: "enabled",
                    budget_tokens: budget,
                })
            }
        });

    Ok(AnthropicMessagesRequest {
        model: &req.model,
        max_tokens,
        stream: true,
        temperature: req.temperature,
        thinking,
        system,
        messages,
        tools,
    })
}

fn push_or_merge_message(
    messages: &mut Vec<AnthropicMessage>,
    role: &'static str,
    mut blocks: Vec<AnthropicContentBlock>,
) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = messages.last_mut()
        && last.role == role
    {
        last.content.append(&mut blocks);
    } else {
        messages.push(AnthropicMessage {
            role,
            content: blocks,
        });
    }
}

fn apply_anthropic_sse_event<F>(
    event_name: Option<&str>,
    raw: &str,
    acc: &mut AnthropicAccum,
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

    let chunk: Value = serde_json::from_str(trimmed).map_err(|err| {
        GatewayError::Decode(format!("failed to decode Anthropic SSE JSON: {err}"))
    })?;

    let event_type = chunk
        .get("type")
        .and_then(Value::as_str)
        .or(event_name)
        .unwrap_or("");

    match event_type {
        "message_start" => {
            if let Some(message) = chunk.get("message") {
                if let Some(model) = message.get("model").and_then(Value::as_str)
                    && !model.trim().is_empty()
                {
                    acc.model = Some(model.to_string());
                }
                if let Some(usage_val) = message.get("usage").filter(|v| !v.is_null()) {
                    apply_anthropic_usage_value(usage_val, acc);
                }
            }
        }
        "content_block_start" => {
            let index = parse_tool_index(chunk.get("index"), 0, "index")?;
            if let Some(block) = chunk.get("content_block")
                && block.get("type").and_then(Value::as_str) == Some("tool_use")
            {
                if !acc.tool_calls.contains_key(&index)
                    && acc.tool_calls.len() >= MAX_TOOL_CALLS_PER_RESPONSE
                {
                    return Err(GatewayError::Decode(format!(
                        "tool call count exceeds maximum allowed {MAX_TOOL_CALLS_PER_RESPONSE}"
                    )));
                }
                let entry = acc.tool_calls.entry(index).or_default();
                if let Some(id) = block.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    entry.id = id.to_string();
                }
                if let Some(name) = block.get("name").and_then(Value::as_str) {
                    merge_stream_tool_name(&mut entry.name, name);
                }
                if let Some(input_val) = block.get("input").filter(|v| !v.is_null()) {
                    let Some(input_obj) = input_val.as_object() else {
                        return Err(GatewayError::Decode(format!(
                            "malformed Anthropic tool_use input for '{}': expected JSON object",
                            entry.name
                        )));
                    };
                    if !input_obj.is_empty() {
                        entry.initial_input = Some(input_val.clone());
                    }
                }
            }
        }
        "content_block_delta" => {
            let index = parse_tool_index(chunk.get("index"), 0, "index")?;
            if let Some(delta) = chunk.get("delta") {
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            *emitted_any_delta = true;
                            acc.output_text.push_str(text);
                            on_event(OpenAiStreamDelta::Text(text));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(thinking) = delta.get("thinking").and_then(Value::as_str)
                            && !thinking.is_empty()
                        {
                            *emitted_any_delta = true;
                            acc.reasoning_content.push_str(thinking);
                            on_event(OpenAiStreamDelta::Reasoning(thinking));
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                            if !acc.tool_calls.contains_key(&index)
                                && acc.tool_calls.len() >= MAX_TOOL_CALLS_PER_RESPONSE
                            {
                                return Err(GatewayError::Decode(format!(
                                    "tool call count exceeds maximum allowed {MAX_TOOL_CALLS_PER_RESPONSE}"
                                )));
                            }
                            let pending = acc.tool_calls.entry(index).or_default();
                            pending.input_buf.push_str(partial);
                        }
                    }
                    _ => {}
                }
            }
        }
        "message_delta" => {
            if let Some(stop_reason) = chunk
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                acc.stop_reason = Some(stop_reason.to_string());
            }
            if let Some(usage_val) = chunk.get("usage").filter(|v| !v.is_null()) {
                apply_anthropic_usage_value(usage_val, acc);
            }
        }
        "error" => {
            let msg = chunk
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .or_else(|| chunk.get("error").map(ToString::to_string))
                .unwrap_or_else(|| trimmed.to_string());
            return Err(GatewayError::Decode(format!(
                "anthropic stream error: {msg}"
            )));
        }
        "message_stop" => acc.message_stopped = true,
        "ping" | "content_block_stop" => {}
        _ => {}
    }

    Ok(())
}

fn apply_anthropic_usage_value(usage_val: &Value, acc: &mut AnthropicAccum) {
    let Some(usage) = usage_val.as_object() else {
        acc.usage.mark_invalid();
        return;
    };
    if let Some(v) = parse_optional_u64(usage, "input_tokens", &mut acc.usage.invalid_observed) {
        acc.usage.uncached_input_tokens = Some(v);
    }
    if let Some(v) = parse_optional_u64(
        usage,
        "cache_read_input_tokens",
        &mut acc.usage.invalid_observed,
    ) {
        acc.usage.cached_input_tokens = Some(v);
    }
    if let Some(v) = parse_optional_u64(
        usage,
        "cache_creation_input_tokens",
        &mut acc.usage.invalid_observed,
    ) {
        acc.usage.cache_creation_input_tokens = Some(v);
    }
    if let Some(v) = parse_optional_u64(usage, "output_tokens", &mut acc.usage.invalid_observed) {
        acc.usage.output_tokens = Some(v);
    }
    let thinking = parse_optional_u64(usage, "thinking_tokens", &mut acc.usage.invalid_observed);
    let reasoning = parse_optional_u64(usage, "reasoning_tokens", &mut acc.usage.invalid_observed);
    let reasoning_detail = parse_nested_u64(
        usage,
        "output_tokens_details",
        "reasoning_tokens",
        &mut acc.usage.invalid_observed,
    );
    if let Some(v) = thinking.or(reasoning).or(reasoning_detail) {
        acc.usage.reasoning_tokens = Some(v);
    }
}

fn finalize_anthropic_tool_calls(
    pending: BTreeMap<usize, PendingAnthropicToolCall>,
    active_tools: &[ToolSchema],
) -> Result<Vec<ToolCallRequest>, GatewayError> {
    let mut out = Vec::with_capacity(pending.len());
    for (idx, tc) in pending {
        let name = sanitize_tool_name(&tc.name);
        if name.is_empty() {
            if !tc.id.trim().is_empty()
                || !tc.input_buf.trim().is_empty()
                || tc.initial_input.is_some()
                || !tc.name.is_empty()
            {
                return Err(GatewayError::Decode(format!(
                    "incomplete Anthropic tool_use block at index {idx}: missing or invalid tool name"
                )));
            }
            continue;
        }
        let arguments = if tc.input_buf.trim().is_empty() {
            tc.initial_input.unwrap_or_else(|| json!({}))
        } else {
            parse_tool_arguments_object(&tc.input_buf, &name)?
        };
        let access_mode = active_tools
            .iter()
            .find(|s| s.name == name)
            .map_or(ToolAccessMode::Mutating, |s| s.access_mode);
        let call_id = if tc.id.trim().is_empty() {
            format!("toolu_{idx}")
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

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axon_protocol::{
        CanonicalSegment, GatewayRequest, PromptPlan, ProtocolVersion, SegmentKind, SessionMode,
        TrustTier, UsageProvenance, sha256_hex,
    };
    use http::{Request, Response, StatusCode};
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    use crate::{GatewayClient, GatewayConfig, GatewayError, ProviderAuth, RetryPolicy};

    fn sample_req(model: &str) -> GatewayRequest {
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
            model: model.to_string(),
            plan: PromptPlan {
                plan_id: Uuid::new_v4(),
                session_id: "sess-anth-reg".to_string(),
                session_mode: SessionMode::ColdStart,
                model_id: model.to_string(),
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
            max_output_tokens: Some(1024),
            temperature: Some(0.0),
            reasoning_effort: None,
            thinking_budget_tokens: None,
        }
    }

    #[tokio::test]
    async fn anthropic_premature_eof_without_message_stop_fails_without_recycling_conn() {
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
                                "event: message_start\n",
                                "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-test\"}}\n\n",
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"half\"}}\n\n"
                            )
                        } else {
                            concat!(
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                                "event: message_stop\n",
                                "data: {\"type\":\"message_stop\"}\n\n"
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
            endpoint_url: format!("http://{addr}"),
            default_model: "claude-test".to_string(),
            auth: ProviderAuth::None,
            timeout_ms: 2_000,
            expected_provenance: UsageProvenance::SimulatedMockServer,
        })
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());

        let err = client
            .send_anthropic_messages_stream_cancellable(&sample_req("claude-test"), None, |_| {})
            .await
            .expect_err("premature EOF without message_stop must fail");
        assert!(matches!(err, GatewayError::Transport(_)), "got {err:?}");

        let ok = client
            .send_anthropic_messages_stream_cancellable(&sample_req("claude-test"), None, |_| {})
            .await
            .expect("second request with message_stop must succeed");
        assert_eq!(ok.output_text, "ok");
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "truncated keep-alive connection must not be recycled"
        );
        server.abort();
    }

    #[tokio::test]
    async fn anthropic_thinking_bump_passes_effective_max_tokens_to_400_adapt() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<(u64, u64)>::new()));
        let seen_srv = Arc::clone(&seen);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let seen_conn = Arc::clone(&seen_srv);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let s = Arc::clone(&seen_conn);
                        async move {
                            let bytes = req.into_body().collect().await.expect("body").to_bytes();
                            let val: Value = serde_json::from_slice(&bytes).expect("json");
                            let max_tok = val["max_tokens"].as_u64().unwrap_or(0);
                            let budget = val["thinking"]["budget_tokens"].as_u64().unwrap_or(0);
                            s.lock().expect("lock").push((max_tok, budget));
                            let resp = if max_tok > 8_192 {
                                Response::builder()
                                    .status(StatusCode::BAD_REQUEST)
                                    .body(Full::new(Bytes::from(
                                        r#"{"error":{"message":"Invalid max_tokens value, valid range is [1, 8192]"}}"#,
                                    )))
                                    .expect("400")
                            } else {
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(Full::new(Bytes::from(
                                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"adapted\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                                    )))
                                    .expect("ok")
                            };
                            Ok::<_, Infallible>(resp)
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let client = GatewayClient::new(GatewayConfig {
            provider_id: "p".to_string(),
            endpoint_url: format!("http://{addr}"),
            default_model: "claude-sonnet-4-thinking-adapt-regression".to_string(),
            auth: ProviderAuth::None,
            timeout_ms: 2_000,
            expected_provenance: UsageProvenance::SimulatedMockServer,
        })
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());

        let mut req = sample_req("claude-sonnet-4-thinking-adapt-regression");
        req.max_output_tokens = Some(1024);
        req.thinking_budget_tokens = Some(16_384);

        let resp = client
            .send_anthropic_messages_stream_cancellable(&req, None, |_| {})
            .await
            .expect("must adapt using bumped max_tokens");
        assert_eq!(resp.output_text, "adapted");
        assert_eq!(
            *seen.lock().expect("lock"),
            vec![(17_408, 16_384), (8_192, 7_168)]
        );
        server.abort();
    }
}
