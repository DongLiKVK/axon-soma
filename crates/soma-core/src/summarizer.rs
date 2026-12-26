//! LLM-backed semantic compaction summarizer with local fallback for Harness v3.

use std::time::Duration;

use axon_gateway::{CancelToken, GatewayClient, GatewayError, OpenAiStreamDelta};
use axon_live_cut::{
    CancelSignal, DeterministicLocalSummarizer, FoldSummarizer, FoldSummaryRequest,
    FoldSummaryResult, LiveCutError,
};
use axon_protocol::{
    CanonicalSegment, GatewayRequest, GatewayResponse, PromptPlan, ProtocolVersion,
    ProviderUsageReceipt, SegmentKind, SessionMode, TrustTier, sha256_hex,
};
use uuid::Uuid;

use crate::GatewayApiFormat;

/// Default wall-clock timeout (in milliseconds) for LLM-backed semantic compaction.
pub const DEFAULT_SUMMARY_TIMEOUT_MS: u64 = 15_000;

const MIN_SUMMARY_BYTES: usize = 128;
const MAX_KEY_POINTS: usize = 12;
const MAX_KEY_POINT_CHARS: usize = 160;

const COMPACTION_SYSTEM_PROMPT: &str = "\
You are a technical context compaction summarizer. \
Produce a concise, structured semantic summary of the conversation segments below. \
Preserve exact file paths, symbol names, error messages, and constraints without inventing facts. \
Use the following sections with concise bullet points (`- ...`):
## Goal
## Modified Files
## Open Errors
## Hard Constraints
## Next Steps";

/// LLM-backed semantic fold summarizer that delegates to a configured [`GatewayClient`]
/// and transparently falls back to [`DeterministicLocalSummarizer`] on timeout, cancellation,
/// transport/HTTP error, or empty output.
#[derive(Debug, Clone)]
pub struct GatewayFoldSummarizer {
    client: GatewayClient,
    api_format: GatewayApiFormat,
    model_id: String,
    timeout_ms: u64,
}

impl GatewayFoldSummarizer {
    /// Creates a new [`GatewayFoldSummarizer`] with [`DEFAULT_SUMMARY_TIMEOUT_MS`].
    #[must_use]
    pub fn new(
        client: GatewayClient,
        api_format: GatewayApiFormat,
        model_id: impl Into<String>,
    ) -> Self {
        Self {
            client,
            api_format,
            model_id: model_id.into(),
            timeout_ms: DEFAULT_SUMMARY_TIMEOUT_MS,
        }
    }

    /// Overrides the wall-clock timeout in milliseconds for LLM summarization calls.
    #[must_use]
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// Summarizes the fold request via the configured LLM gateway, falling back cleanly
    /// to [`DeterministicLocalSummarizer`] on cancellation, timeout, gateway failure, or
    /// empty/whitespace-only model output.
    ///
    /// Returns `(result, usage_receipt, used_fallback)`.
    pub async fn summarize_with_fallback(
        &self,
        req: &FoldSummaryRequest,
        cancel: Option<&CancelToken>,
    ) -> (FoldSummaryResult, Option<ProviderUsageReceipt>, bool) {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return (local_fallback(req), None, true);
        }

        let gateway_req = self.build_gateway_request(req);
        let timeout_dur = Duration::from_millis(self.timeout_ms);

        let call_result =
            tokio::time::timeout(timeout_dur, self.dispatch_request(&gateway_req, cancel)).await;

        let Ok(Ok(resp)) = call_result else {
            return (local_fallback(req), None, true);
        };

        let trimmed_output = resp.output_text.trim();
        if trimmed_output.is_empty() {
            return (local_fallback(req), None, true);
        }

        let max_bytes = if req.max_summary_bytes == 0 {
            MIN_SUMMARY_BYTES
        } else {
            req.max_summary_bytes
        };
        let summary = truncate_utf8_bytes(trimmed_output, max_bytes);
        if summary.trim().is_empty() {
            return (local_fallback(req), None, true);
        }

        let title = resolve_title(req);
        let key_points = extract_key_points(&summary);

        (
            FoldSummaryResult {
                title,
                summary,
                key_points,
            },
            Some(resp.usage),
            false,
        )
    }

    async fn dispatch_request(
        &self,
        gateway_req: &GatewayRequest,
        cancel: Option<&CancelToken>,
    ) -> Result<GatewayResponse, GatewayError> {
        match self.api_format {
            GatewayApiFormat::OpenaiCompat => {
                self.client
                    .send_openai_chat_stream_cancellable(
                        gateway_req,
                        cancel,
                        |_: OpenAiStreamDelta<'_>| {},
                    )
                    .await
            }
            GatewayApiFormat::AnthropicMessages => {
                self.client
                    .send_anthropic_messages_stream_cancellable(
                        gateway_req,
                        cancel,
                        |_: OpenAiStreamDelta<'_>| {},
                    )
                    .await
            }
            GatewayApiFormat::OpenaiResponses => {
                self.client
                    .send_openai_responses_stream_cancellable(
                        gateway_req,
                        cancel,
                        |_: OpenAiStreamDelta<'_>| {},
                    )
                    .await
            }
            GatewayApiFormat::GeminiNative => {
                self.client
                    .send_gemini_stream_cancellable(
                        gateway_req,
                        cancel,
                        |_: OpenAiStreamDelta<'_>| {},
                    )
                    .await
            }
            GatewayApiFormat::AxonProtocol => {
                #[allow(deprecated)]
                let fut = self.client.send_request(gateway_req);
                match cancel {
                    Some(token) => {
                        tokio::select! {
                            biased;
                            () = token.cancelled() => Err(GatewayError::Cancelled),
                            res = fut => res,
                        }
                    }
                    None => fut.await,
                }
            }
        }
    }

    fn build_gateway_request(&self, req: &FoldSummaryRequest) -> GatewayRequest {
        let system_seg = CanonicalSegment::new(
            "compaction-system",
            SegmentKind::System,
            TrustTier::User,
            true,
            COMPACTION_SYSTEM_PROMPT,
            Vec::new(),
        );

        let user_payload = serialize_segments_for_prompt(req);
        let user_seg = CanonicalSegment::new(
            format!("compaction-input-turn-{}", req.turn_index),
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            user_payload,
            Vec::new(),
        );

        let prefix_bytes = system_seg.content.len() as u64;
        let prefix_sha256 = system_seg.content_sha256.clone();
        let plan_fingerprint =
            sha256_hex(format!("{}:{}", prefix_sha256, user_seg.content_sha256).as_bytes());

        let plan = PromptPlan {
            plan_id: Uuid::new_v4(),
            session_id: req.session_id.clone(),
            session_mode: SessionMode::WarmSession,
            model_id: self.model_id.clone(),
            provider_id: self.client.config().provider_id.clone(),
            stable_prefix_segments: vec![system_seg],
            dynamic_suffix_segments: vec![user_seg],
            active_tools: Vec::new(),
            prefix_bytes,
            prefix_sha256,
            plan_fingerprint,
            compile_duration_us: 0,
            reused_from_plan_id: None,
        };

        let max_output_tokens = (req.max_summary_bytes as u64 / 2).clamp(256, 2048);

        GatewayRequest {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: Uuid::new_v4(),
            model: self.model_id.clone(),
            plan,
            stream: !matches!(self.api_format, GatewayApiFormat::AxonProtocol),
            max_output_tokens: Some(max_output_tokens),
            temperature: Some(0.0),
            reasoning_effort: None,
            thinking_budget_tokens: None,
        }
    }
}

impl FoldSummarizer for GatewayFoldSummarizer {
    fn summarize_fold_cancellable(
        &self,
        req: &FoldSummaryRequest,
        cancel: Option<&dyn CancelSignal>,
    ) -> Result<FoldSummaryResult, LiveCutError> {
        DeterministicLocalSummarizer.summarize_fold_cancellable(req, cancel)
    }

    fn summarize_fold(&self, req: &FoldSummaryRequest) -> Result<FoldSummaryResult, LiveCutError> {
        DeterministicLocalSummarizer.summarize_fold(req)
    }
}

/// Routes a compaction fold summary through [`axon_gateway::ModelTierRouter`], falling back
/// cleanly to [`DeterministicLocalSummarizer`] on timeout, error, or empty output.
pub async fn summarize_fold_with_router(
    router: &axon_gateway::ModelTierRouter,
    tier: axon_gateway::ModelTier,
    req: &FoldSummaryRequest,
    cancel: Option<&CancelToken>,
    timeout_ms: u64,
) -> (
    FoldSummaryResult,
    Option<(ProviderUsageReceipt, axon_gateway::RouteExecutionReceipt)>,
    bool,
) {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return (local_fallback(req), None, true);
    }

    let system_seg = CanonicalSegment::new(
        "compaction-system",
        SegmentKind::System,
        TrustTier::User,
        true,
        COMPACTION_SYSTEM_PROMPT,
        Vec::new(),
    );
    let user_payload = serialize_segments_for_prompt(req);
    let user_seg = CanonicalSegment::new(
        format!("compaction-input-turn-{}", req.turn_index),
        SegmentKind::UserMessage,
        TrustTier::User,
        false,
        user_payload,
        Vec::new(),
    );
    let prefix_bytes = system_seg.content.len() as u64;
    let prefix_sha256 = system_seg.content_sha256.clone();
    let plan_fingerprint =
        sha256_hex(format!("{}:{}", prefix_sha256, user_seg.content_sha256).as_bytes());
    let plan = PromptPlan {
        plan_id: Uuid::new_v4(),
        session_id: req.session_id.clone(),
        session_mode: SessionMode::WarmSession,
        model_id: "routed".to_string(),
        provider_id: "routed".to_string(),
        stable_prefix_segments: vec![system_seg],
        dynamic_suffix_segments: vec![user_seg],
        active_tools: Vec::new(),
        prefix_bytes,
        prefix_sha256,
        plan_fingerprint,
        compile_duration_us: 0,
        reused_from_plan_id: None,
    };
    let max_output_tokens = (req.max_summary_bytes as u64 / 2).clamp(256, 2048);
    let gateway_req = GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: Uuid::new_v4(),
        model: "routed".to_string(),
        plan,
        stream: true,
        max_output_tokens: Some(max_output_tokens),
        temperature: Some(0.0),
        reasoning_effort: None,
        thinking_budget_tokens: None,
    };

    let call_result = tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        router.send_routed_stream(tier, &gateway_req, cancel, |_: OpenAiStreamDelta<'_>| {}),
    )
    .await;

    let Ok(Ok(routed)) = call_result else {
        return (local_fallback(req), None, true);
    };

    let trimmed = routed.response.output_text.trim();
    if trimmed.is_empty() {
        return (local_fallback(req), None, true);
    }
    let max_bytes = if req.max_summary_bytes == 0 {
        MIN_SUMMARY_BYTES
    } else {
        req.max_summary_bytes
    };
    let summary = truncate_utf8_bytes(trimmed, max_bytes);
    if summary.trim().is_empty() {
        return (local_fallback(req), None, true);
    }
    let title = resolve_title(req);
    let key_points = extract_key_points(&summary);
    (
        FoldSummaryResult {
            title,
            summary,
            key_points,
        },
        Some((routed.response.usage, routed.receipt)),
        false,
    )
}

fn local_fallback(req: &FoldSummaryRequest) -> FoldSummaryResult {
    DeterministicLocalSummarizer
        .summarize_fold(req)
        .unwrap_or_else(|_| FoldSummaryResult {
            title: resolve_title(req),
            summary: format!(
                "[fold-summary title={} turn={} segments={}]",
                resolve_title(req),
                req.turn_index,
                req.segments.len()
            ),
            key_points: Vec::new(),
        })
}

fn resolve_title(req: &FoldSummaryRequest) -> String {
    req.title_hint
        .as_deref()
        .map(normalize_single_line)
        .filter(|hint| !hint.is_empty())
        .unwrap_or_else(|| format!("folded-turn-{}", req.turn_index))
}

fn serialize_segments_for_prompt(req: &FoldSummaryRequest) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Session: {}\nTurn: {}\nMax Summary Bytes: {}\nSegments ({}):\n",
        req.session_id,
        req.turn_index,
        req.max_summary_bytes,
        req.segments.len()
    ));
    if let Some(hint) = req
        .title_hint
        .as_deref()
        .map(normalize_single_line)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!("Title Hint: {hint}\n"));
    }

    for (idx, seg) in req.segments.iter().enumerate() {
        out.push_str(&format!(
            "\n--- Segment {} [{:?}] id={} ---\n",
            idx + 1,
            seg.kind,
            seg.segment_id
        ));
        if let Some(tool_name) = seg.tool_name.as_deref() {
            out.push_str(&format!("Tool: {tool_name}\n"));
        }
        if !seg.tool_calls.is_empty() {
            let names: Vec<&str> = seg
                .tool_calls
                .iter()
                .map(|tc| tc.tool_name.as_str())
                .collect();
            out.push_str(&format!("Tool Calls: {}\n", names.join(", ")));
        }
        out.push_str(seg.content.trim());
        out.push('\n');
    }

    out
}

fn extract_key_points(summary: &str) -> Vec<String> {
    let mut bullets = Vec::new();
    for raw_line in summary.lines() {
        let trimmed = raw_line.trim();
        if let Some(item) = strip_bullet_prefix(trimmed) {
            let normalized = normalize_single_line(item);
            if !normalized.is_empty() {
                bullets.push(truncate_chars(&normalized, MAX_KEY_POINT_CHARS));
                if bullets.len() >= MAX_KEY_POINTS {
                    break;
                }
            }
        }
    }

    if !bullets.is_empty() {
        return bullets;
    }

    let mut fallback_lines = Vec::new();
    for raw_line in summary.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let normalized = normalize_single_line(trimmed);
        if !normalized.is_empty() {
            fallback_lines.push(truncate_chars(&normalized, MAX_KEY_POINT_CHARS));
            if fallback_lines.len() >= MAX_KEY_POINTS {
                break;
            }
        }
    }
    fallback_lines
}

fn strip_bullet_prefix(line: &str) -> Option<&str> {
    for prefix in ["- ", "* ", "• "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return Some(rest);
        }
    }
    let digits_len = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len > 0 {
        let rest = &line[digits_len..];
        if let Some(after) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some(after);
        }
    }
    None
}

fn normalize_single_line(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    match input.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => input[..byte_idx].to_string(),
        None => input.to_string(),
    }
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_string()
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axon_gateway::{CancelToken, GatewayClient, GatewayConfig, ProviderAuth};
    use axon_live_cut::{DeterministicLocalSummarizer, FoldSummarizer, FoldSummaryRequest};
    use axon_protocol::{CanonicalSegment, SegmentKind, TrustTier, UsageProvenance};
    use http::header::CONTENT_TYPE;
    use http::{Request, Response, StatusCode};
    use http_body_util::{BodyExt, Full};
    use hyper::body::{Bytes, Incoming};
    use hyper::server::conn::http1 as server_http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use super::{DEFAULT_SUMMARY_TIMEOUT_MS, GatewayFoldSummarizer};
    use crate::GatewayApiFormat;

    #[derive(Clone)]
    enum MockBehavior {
        OkSse(String),
        Error500,
        Slow(Duration),
        EmptySse,
    }

    struct MockSummaryServer {
        addr: SocketAddr,
        hits: Arc<AtomicUsize>,
        task: JoinHandle<()>,
    }

    impl MockSummaryServer {
        async fn start(behavior: MockBehavior) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback mock server");
            let addr = listener.local_addr().expect("mock local_addr");
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_bg = Arc::clone(&hits);

            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let hits_req = Arc::clone(&hits_bg);
                    let behavior_req = behavior.clone();
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let hits_inner = Arc::clone(&hits_req);
                            let behavior_inner = behavior_req.clone();
                            async move {
                                hits_inner.fetch_add(1, Ordering::SeqCst);
                                let _body = req.into_body().collect().await.unwrap().to_bytes();

                                match behavior_inner {
                                    MockBehavior::OkSse(content) => {
                                        let delta_json = serde_json::json!({
                                            "model": "mock-summarizer",
                                            "choices": [{
                                                "delta": { "content": content },
                                                "finish_reason": "stop"
                                            }]
                                        });
                                        let usage_json = serde_json::json!({
                                            "model": "mock-summarizer",
                                            "choices": [],
                                            "usage": {
                                                "prompt_tokens": 120,
                                                "completion_tokens": 45,
                                                "prompt_tokens_details": { "cached_tokens": 30 }
                                            }
                                        });
                                        let sse = format!(
                                            "data: {delta_json}\n\ndata: {usage_json}\n\ndata: [DONE]\n\n"
                                        );
                                        Ok::<_, Infallible>(
                                            Response::builder()
                                                .status(StatusCode::OK)
                                                .header(CONTENT_TYPE, "text/event-stream")
                                                .body(Full::new(Bytes::from(sse)))
                                                .unwrap(),
                                        )
                                    }
                                    MockBehavior::Error500 => Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::INTERNAL_SERVER_ERROR)
                                            .header(CONTENT_TYPE, "application/json")
                                            .body(Full::new(Bytes::from(
                                                r#"{"error":"upstream failure"}"#,
                                            )))
                                            .unwrap(),
                                    ),
                                    MockBehavior::Slow(delay) => {
                                        tokio::time::sleep(delay).await;
                                        Ok::<_, Infallible>(
                                            Response::builder()
                                                .status(StatusCode::OK)
                                                .header(CONTENT_TYPE, "text/event-stream")
                                                .body(Full::new(Bytes::from("data: [DONE]\n\n")))
                                                .unwrap(),
                                        )
                                    }
                                    MockBehavior::EmptySse => Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(StatusCode::OK)
                                            .header(CONTENT_TYPE, "text/event-stream")
                                            .body(Full::new(Bytes::from("data: [DONE]\n\n")))
                                            .unwrap(),
                                    ),
                                }
                            }
                        });
                        let _ = server_http1::Builder::new().serve_connection(io, svc).await;
                    });
                }
            });

            Self { addr, hits, task }
        }

        fn build_client(&self) -> GatewayClient {
            GatewayClient::new(GatewayConfig {
                provider_id: "mock-provider".to_string(),
                endpoint_url: format!("http://{}", self.addr),
                default_model: "mock-summarizer".to_string(),
                auth: ProviderAuth::None,
                timeout_ms: 5_000,
                expected_provenance: UsageProvenance::SimulatedMockServer,
            })
            .expect("build mock GatewayClient")
        }
    }

    impl Drop for MockSummaryServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn sample_request(max_summary_bytes: usize) -> FoldSummaryRequest {
        FoldSummaryRequest {
            session_id: "sess-s9".to_string(),
            turn_index: 4,
            title_hint: Some("compaction-slice-s9".to_string()),
            segments: vec![
                CanonicalSegment::new(
                    "seg-1",
                    SegmentKind::UserMessage,
                    TrustTier::User,
                    false,
                    "Implement GatewayFoldSummarizer in crates/soma-core/src/summarizer.rs",
                    Vec::new(),
                ),
                CanonicalSegment::new(
                    "seg-2",
                    SegmentKind::AssistantMessage,
                    TrustTier::Agent,
                    false,
                    "Added structured semantic compaction with local fallback and offline tests.",
                    Vec::new(),
                ),
            ],
            max_summary_bytes,
        }
    }

    #[tokio::test]
    async fn normal_openai_sse_returns_semantic_summary_and_usage_receipt() {
        let semantic_body = "\
## Goal
- Implement GatewayFoldSummarizer for semantic compaction
## Modified Files
- crates/soma-core/src/summarizer.rs
## Open Errors
- None
## Hard Constraints
- Zero unsafe code and no new external dependencies
## Next Steps
- Run cargo test -p soma-core --lib summarizer --locked --offline";

        let server = MockSummaryServer::start(MockBehavior::OkSse(semantic_body.to_string())).await;
        let summarizer = GatewayFoldSummarizer::new(
            server.build_client(),
            GatewayApiFormat::OpenaiCompat,
            "mock-summarizer",
        );
        assert_eq!(summarizer.timeout_ms, DEFAULT_SUMMARY_TIMEOUT_MS);

        let req = sample_request(4096);
        let (result, usage, used_fallback) = summarizer.summarize_with_fallback(&req, None).await;

        assert!(!used_fallback);
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        assert_eq!(result.title, "compaction-slice-s9");
        assert!(result.summary.contains("## Goal"));
        assert!(
            result
                .summary
                .contains("crates/soma-core/src/summarizer.rs")
        );
        assert_eq!(result.key_points.len(), 5);
        assert_eq!(
            result.key_points[0],
            "Implement GatewayFoldSummarizer for semantic compaction"
        );

        let receipt = usage.expect("usage receipt should be preserved");
        assert_eq!(receipt.total_input_tokens, Some(120));
        assert_eq!(receipt.output_tokens, Some(45));
        assert_eq!(receipt.cached_input_tokens, Some(30));
        assert_eq!(receipt.provenance, UsageProvenance::SimulatedMockServer);
    }

    #[tokio::test]
    async fn server_500_falls_back_to_deterministic_local_summarizer() {
        let server = MockSummaryServer::start(MockBehavior::Error500).await;
        let summarizer = GatewayFoldSummarizer::new(
            server.build_client(),
            GatewayApiFormat::OpenaiCompat,
            "mock-summarizer",
        );

        let req = sample_request(4096);
        let expected_local = DeterministicLocalSummarizer
            .summarize_fold(&req)
            .expect("local fallback");

        let (result, usage, used_fallback) = summarizer.summarize_with_fallback(&req, None).await;

        assert!(used_fallback);
        assert!(usage.is_none());
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        assert_eq!(result, expected_local);
    }

    #[tokio::test]
    async fn slow_server_exceeding_timeout_falls_back_cleanly() {
        let server = MockSummaryServer::start(MockBehavior::Slow(Duration::from_millis(500))).await;
        let summarizer = GatewayFoldSummarizer::new(
            server.build_client(),
            GatewayApiFormat::OpenaiCompat,
            "mock-summarizer",
        )
        .with_timeout_ms(50);

        let req = sample_request(4096);
        let expected_local = DeterministicLocalSummarizer
            .summarize_fold(&req)
            .expect("local fallback");

        let (result, usage, used_fallback) = summarizer.summarize_with_fallback(&req, None).await;

        assert!(used_fallback);
        assert!(usage.is_none());
        assert_eq!(result, expected_local);
    }

    #[tokio::test]
    async fn empty_response_body_falls_back_cleanly() {
        let server = MockSummaryServer::start(MockBehavior::EmptySse).await;
        let summarizer = GatewayFoldSummarizer::new(
            server.build_client(),
            GatewayApiFormat::OpenaiCompat,
            "mock-summarizer",
        );

        let req = sample_request(4096);
        let expected_local = DeterministicLocalSummarizer
            .summarize_fold(&req)
            .expect("local fallback");

        let (result, usage, used_fallback) = summarizer.summarize_with_fallback(&req, None).await;

        assert!(used_fallback);
        assert!(usage.is_none());
        assert_eq!(server.hits.load(Ordering::SeqCst), 1);
        assert_eq!(result, expected_local);
    }

    #[tokio::test]
    async fn pre_cancelled_token_falls_back_without_hitting_server() {
        let server =
            MockSummaryServer::start(MockBehavior::OkSse("- should not be called".to_string()))
                .await;
        let summarizer = GatewayFoldSummarizer::new(
            server.build_client(),
            GatewayApiFormat::OpenaiCompat,
            "mock-summarizer",
        );

        let cancel = CancelToken::new();
        cancel.cancel();

        let req = sample_request(4096);
        let expected_local = DeterministicLocalSummarizer
            .summarize_fold(&req)
            .expect("local fallback");

        let (result, usage, used_fallback) = summarizer
            .summarize_with_fallback(&req, Some(&cancel))
            .await;

        assert!(used_fallback);
        assert!(usage.is_none());
        assert_eq!(server.hits.load(Ordering::SeqCst), 0);
        assert_eq!(result, expected_local);
    }

    #[tokio::test]
    async fn utf8_safe_truncation_respects_max_summary_bytes_and_trait_delegates() {
        let multibyte = format!("## Goal\n- {}", "中文语义摘要🚀".repeat(30));
        let server = MockSummaryServer::start(MockBehavior::OkSse(multibyte)).await;
        let summarizer = GatewayFoldSummarizer::new(
            server.build_client(),
            GatewayApiFormat::OpenaiCompat,
            "mock-summarizer",
        );

        let req = sample_request(64);
        let (result, usage, used_fallback) = summarizer.summarize_with_fallback(&req, None).await;

        assert!(!used_fallback);
        assert!(usage.is_some());
        assert!(result.summary.len() <= 64);
        assert!(!result.summary.is_empty());

        let sync_result = summarizer.summarize_fold(&req).expect("sync delegate");
        let local_result = DeterministicLocalSummarizer
            .summarize_fold(&req)
            .expect("local");
        assert_eq!(sync_result, local_result);
    }
}
