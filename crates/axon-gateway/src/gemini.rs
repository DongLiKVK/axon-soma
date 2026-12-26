use std::collections::HashSet;
use std::time::Duration;

use axon_cache::canonicalize_segment;
use axon_protocol::{
    CanonicalSegment, GatewayRequest, GatewayResponse, SegmentKind, ToolAccessMode,
    ToolCallRequest, ToolSchema,
};
use http::Method;
use http_body_util::BodyExt;
use hyper::body::Bytes;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::hardening::{
    MAX_ERROR_BODY_BYTES, MAX_TOOL_CALLS_PER_RESPONSE, UsageAccum, canonicalize_json_value,
    parse_optional_u64, parse_tool_arguments_object, sort_tools_deterministically,
    validate_inline_image_attachments,
};
use crate::{
    CancelToken, GatewayClient, GatewayError, OpenAiStreamDelta, SseDecoder, extract_retry_after,
    http_status_error, is_retryable_error, is_retryable_status, sleep_with_cancel,
};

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

fn gemini_stream_suffix(base_path: &str, model: &str) -> String {
    let trimmed = base_path.trim_end_matches('/');
    let model_clean = model.trim().trim_start_matches("models/");
    if trimmed.ends_with("/v1beta") {
        format!("/models/{model_clean}:streamGenerateContent")
    } else {
        format!("/v1beta/models/{model_clean}:streamGenerateContent")
    }
}

pub(crate) fn build_gemini_payload(req: &GatewayRequest) -> Value {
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

    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();

    for seg in &all_segments {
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
                            .map(|v| canonicalize_json_value(&v))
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
        let decls: Vec<Value> = sort_tools_deterministically(&req.plan.active_tools)
            .into_iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "description": s.description,
                    "parameters": canonicalize_json_value(&s.input_schema),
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

    canonicalize_json_value(&Value::Object(obj))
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
