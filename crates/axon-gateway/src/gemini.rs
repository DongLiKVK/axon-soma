use axon_cache::canonicalize_segment;
use axon_protocol::{
    CanonicalSegment, GatewayRequest, GatewayResponse, SegmentKind, ToolAccessMode,
    ToolCallRequest, ToolSchema,
};
use http::Method;
use http_body_util::BodyExt;
use hyper::body::Bytes;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;
use tokio::time::timeout;

use crate::hardening::{
    MAX_TOOL_CALLS_PER_RESPONSE, UsageAccum, canonicalize_json_value, parse_optional_u64,
    parse_tool_arguments_object, sanitize_tool_name, validate_inline_image_attachments,
};
use crate::model_limits::{SseAttempt, adapt_max_tokens_on_400, resolve_max_output_tokens};
use crate::{
    CancelToken, GatewayClient, GatewayError, OpenAiStreamDelta, SseDecoder,
    preserve_tools_append_only, sleep_with_cancel,
};

#[derive(Debug, Default)]
struct GeminiAccum {
    model: Option<String>,
    output_text: String,
    reasoning_content: String,
    finish_reason: Option<String>,
    saw_done: bool,
    usage: UsageAccum,
    tool_calls: Vec<ToolCallRequest>,
}

impl GatewayClient {
    /// Streams a Gemini SSE response with cooperative cancellation and retry resilience before deltas.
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

        let mut current_max =
            resolve_max_output_tokens(&self.config.endpoint_url, &req.model, req.max_output_tokens);
        let serialize = |max_tok: u64| -> Result<Bytes, GatewayError> {
            let p = build_gemini_payload(req, max_tok);
            serde_json::to_vec(&p).map(Bytes::from).map_err(|e| {
                GatewayError::Decode(format!("failed to serialize Gemini request: {e}"))
            })
        };
        let mut body_bytes = serialize(current_max)?;
        let url = self.endpoint_url(
            &gemini_stream_suffix(self.base_url.path(), &req.model),
            Some(("alt", "sse")),
        )?;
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
                attempt += 1;
                continue;
            }
            drop(body_stream);

            if let Some(sse) = decoder.finish()? {
                apply_gemini_sse_data(
                    &sse.data,
                    &req.plan.active_tools,
                    &mut acc,
                    &mut emitted_any_delta,
                    &mut on_event,
                )?;
            }

            if acc.finish_reason.is_none() && !acc.saw_done {
                return Err(GatewayError::Transport(
                    "Gemini SSE stream ended prematurely without finishReason or [DONE]".into(),
                ));
            }
            conn_guard.release_if_reusable();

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

pub(crate) fn build_gemini_payload(req: &GatewayRequest, max_output_tokens: u64) -> Value {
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
        let decls: Vec<Value> = preserve_tools_append_only(&req.plan.active_tools)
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
    gen_cfg.insert("maxOutputTokens".to_string(), json!(max_output_tokens));
    if let Some(temp) = req.temperature {
        gen_cfg.insert("temperature".to_string(), json!(temp));
    }
    if let Some(b) = req.thinking_budget_tokens.filter(|&v| v > 0).or_else(|| {
        axon_protocol::context_meter::ReasoningEffortLevel::budget_for_effort(
            req.reasoning_effort.as_deref(),
        )
    }) {
        gen_cfg.insert("thinkingConfig".into(), json!({ "thinkingBudget": b }));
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
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed == "[DONE]" {
        acc.saw_done = true;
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
                        let name = fc
                            .get("name")
                            .and_then(Value::as_str)
                            .map(sanitize_tool_name)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                GatewayError::Decode(
                                    "invalid Gemini functionCall: missing non-empty name"
                                        .to_string(),
                                )
                            })?;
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
                                parse_tool_arguments_object(raw_args, &name)?
                            }
                            Some(_) => {
                                return Err(GatewayError::Decode(format!(
                                    "malformed Gemini functionCall args for '{name}': expected JSON object"
                                )));
                            }
                        };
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
                            tool_name: name,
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
            model: "gemini-2.5-pro".to_string(),
            plan: PromptPlan {
                plan_id: Uuid::new_v4(),
                session_id: "sess-gem-eof".to_string(),
                session_mode: SessionMode::ColdStart,
                model_id: "gemini-2.5-pro".to_string(),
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

    #[tokio::test]
    async fn gemini_premature_eof_fails_without_recycling_and_done_succeeds() {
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
                            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"half\"}]}}]}\n\n"
                        } else {
                            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]}}]}\n\ndata: [DONE]\n\n"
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
            endpoint_url: format!("http://{addr}/v1beta"),
            default_model: "gemini-2.5-pro".to_string(),
            auth: ProviderAuth::None,
            timeout_ms: 2_000,
            expected_provenance: UsageProvenance::SimulatedMockServer,
        })
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());

        let err = client
            .send_gemini_stream_cancellable(&sample_req(), None, |_| {})
            .await
            .expect_err("premature EOF without finishReason or [DONE] must fail");
        assert!(matches!(err, GatewayError::Transport(_)), "got {err:?}");

        let ok = client
            .send_gemini_stream_cancellable(&sample_req(), None, |_| {})
            .await
            .expect("[DONE] terminator must succeed");
        assert_eq!(ok.output_text, "ok");
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "truncated keep-alive connection must not be recycled"
        );
        server.abort();
    }
}
