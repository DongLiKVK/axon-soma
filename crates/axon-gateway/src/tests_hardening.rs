use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use axon_protocol::{
    AttachmentRef, CanonicalSegment, GatewayRequest, MAX_INLINE_IMAGE_BYTES, PromptPlan,
    ProtocolVersion, SegmentKind, SessionMode, ToolAccessMode, ToolSchema, TrustTier,
    UsageProvenance, base64_encode, sha256_hex,
};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::{
    CancelToken, GatewayClient, GatewayConfig, GatewayError, OpenAiStreamDelta, ProviderAuth,
    RetryPolicy, SseDecoder, SseEvent, extract_reasoning_tokens, parse_retry_after_at,
};

fn cfg(endpoint_url: String, expected_provenance: UsageProvenance) -> GatewayConfig {
    GatewayConfig {
        provider_id: "hardening-test".to_string(),
        endpoint_url,
        default_model: "model-h".to_string(),
        auth: ProviderAuth::Bearer("token-redaction-sample".to_string()),
        timeout_ms: 3_000,
        expected_provenance,
    }
}

fn fast_retry(max_retries: usize) -> RetryPolicy {
    RetryPolicy {
        max_retries,
        initial_backoff_ms: 5,
        max_backoff_ms: 30,
        jitter_ms: 0,
    }
}

fn mk_req(tool_names: &[&str]) -> GatewayRequest {
    let seg = CanonicalSegment::new(
        "sys-h",
        SegmentKind::System,
        TrustTier::User,
        true,
        "You are a concise test assistant.",
        vec![],
    );
    let digest = sha256_hex(seg.content.as_bytes());
    let active_tools = tool_names
        .iter()
        .map(|name| ToolSchema {
            name: (*name).to_string(),
            description: "test tool".to_string(),
            access_mode: ToolAccessMode::ReadOnly,
            input_schema: json!({"type": "object"}),
            idempotent: true,
        })
        .collect();
    GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: Uuid::new_v4(),
        model: "model-h".to_string(),
        plan: PromptPlan {
            plan_id: Uuid::new_v4(),
            session_id: "sess-h".to_string(),
            session_mode: SessionMode::ColdStart,
            model_id: "model-h".to_string(),
            provider_id: "hardening-test".to_string(),
            stable_prefix_segments: vec![seg],
            dynamic_suffix_segments: vec![],
            active_tools,
            prefix_bytes: 33,
            prefix_sha256: digest.clone(),
            plan_fingerprint: digest,
            compile_duration_us: 1,
            reused_from_plan_id: None,
        },
        stream: true,
        max_output_tokens: Some(128),
        temperature: Some(0.0),
        reasoning_effort: None,
        thinking_budget_tokens: None,
    }
}

async fn spawn_http_mock<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(Request<Incoming>) -> Response<Full<Bytes>> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req| {
                    let resp = h(req);
                    async move { Ok::<_, Infallible>(resp) }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}"), task)
}

async fn spawn_raw_sse_drip(
    body: Vec<u8>,
    chunk_size: usize,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf).await;
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(hdr.as_bytes()).await;
            for piece in body.chunks(chunk_size.max(1)) {
                let _ = stream.write_all(piece).await;
                let _ = stream.flush().await;
            }
            let _ = stream.shutdown().await;
        }
    });
    (format!("http://{addr}"), task)
}

async fn spawn_chunked_drop_server(
    first_chunk: &'static str,
    hits: Arc<AtomicUsize>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            hits.fetch_add(1, Ordering::SeqCst);
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf).await;
            let payload = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                first_chunk.len(),
                first_chunk
            );
            let _ = stream.write_all(payload.as_bytes()).await;
            let _ = stream.flush().await;
            drop(stream);
        }
    });
    (format!("http://{addr}"), task)
}

// ---------------------------------------------------------------------------
// 1. SSE & framing limits
// ---------------------------------------------------------------------------

#[test]
fn sse_decoder_rejects_oversized_single_line_and_clears_state() {
    let mut decoder = SseDecoder::with_max_frame_bytes(16);
    assert_eq!(decoder.max_frame_bytes(), 16);

    // Trailing segment without newline exceeding cap fails immediately before buffering.
    let err = decoder
        .feed(b"data: 123456789012345")
        .expect_err("must reject oversized unterminated line");
    assert!(matches!(err, GatewayError::Decode(_)));

    // Decoder remains usable after state reset.
    let events = decoder.feed(b"data: ok\n\n").expect("recovery ok");
    assert_eq!(
        events,
        vec![SseEvent {
            event: None,
            data: "ok".to_string(),
        }]
    );

    // Complete line exceeding cap also fails cleanly.
    let err2 = decoder
        .feed(b"data: 1234567890123\n\n")
        .expect_err("must reject oversized completed line");
    assert!(matches!(err2, GatewayError::Decode(_)));
}

#[test]
fn sse_decoder_rejects_oversized_multiline_frame_and_oversized_comment() {
    let mut decoder = SseDecoder::with_max_frame_bytes(10);
    // "abcd" (4) + '\n' (1) + "efghij" (6) == 11 > 10.
    let err = decoder
        .feed(b"data: abcd\ndata: efghij\n\n")
        .expect_err("must reject oversized multiline frame");
    assert!(matches!(err, GatewayError::Decode(_)));

    let mut decoder2 = SseDecoder::with_max_frame_bytes(8);
    let err2 = decoder2
        .feed(b": 12345678\n")
        .expect_err("must reject oversized comment line");
    assert!(matches!(err2, GatewayError::Decode(_)));
}

#[test]
fn sse_decoder_allows_multi_frame_chunk_exceeding_per_frame_cap() {
    let mut decoder = SseDecoder::with_max_frame_bytes(12);
    let chunk = b"data: one\n\ndata: two\n\ndata: three\n\n";
    assert!(chunk.len() > decoder.max_frame_bytes());
    let events = decoder.feed(chunk).expect("small frames must pass");
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].data, "one");
    assert_eq!(events[1].data, "two");
    assert_eq!(events[2].data, "three");
}

#[test]
fn sse_decoder_handles_mixed_crlf_lf_split_cr_lf_comments_and_bom() {
    let mut decoder = SseDecoder::with_max_frame_bytes(32);
    let mut out = Vec::new();
    // UTF-8 BOM on very first line + split \r and \n across chunks + : ping mid-frame.
    out.extend(decoder.feed("\u{FEFF}event: msg\r".as_bytes()).expect("p1"));
    out.extend(decoder.feed(b"\n: ping\n").expect("p2"));
    out.extend(decoder.feed("data: 你好".as_bytes()).expect("p3"));
    out.extend(decoder.feed(b"\r\n: keepalive\r\n").expect("p4"));
    out.extend(decoder.feed("data: 🌍\n\r".as_bytes()).expect("p5"));
    out.extend(decoder.feed(b"\n").expect("p6"));
    if let Some(last) = decoder.finish().expect("finish") {
        out.push(last);
    }

    assert_eq!(
        out,
        vec![SseEvent {
            event: Some("msg".to_string()),
            data: "你好\n🌍".to_string(),
        }]
    );
}

#[test]
fn sse_decoder_rejects_incomplete_trailing_utf8_at_eof() {
    let mut decoder = SseDecoder::new();
    let partial = b"data: \xE4\xBD"; // incomplete UTF-8 sequence for '你'
    assert!(decoder.feed(partial).expect("buffered").is_empty());
    let err = decoder.finish().expect_err("must reject incomplete UTF-8");
    assert!(matches!(err, GatewayError::Decode(_)));
}

#[tokio::test]
async fn gateway_client_enforces_max_sse_frame_bytes_over_loopback() {
    let (base_url, server) = spawn_http_mock(|_req| {
        let huge = format!(
            "data: {{\"model\":\"m\",\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
            "x".repeat(256)
        );
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(huge)))
            .expect("resp")
    })
    .await;

    let client = GatewayClient::new(cfg(base_url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled())
        .with_max_sse_frame_bytes(64);
    assert_eq!(client.max_sse_frame_bytes(), 64);

    let err = client
        .send_openai_chat_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect_err("must reject oversized SSE frame");
    assert!(matches!(err, GatewayError::Decode(_)));
    server.abort();
}

// ---------------------------------------------------------------------------
// 2. Retry-After HTTP-date & backoff cap
// ---------------------------------------------------------------------------

#[test]
fn retry_after_parses_seconds_imf_fixdate_rfc850_and_asctime() {
    // Anchor: Sun, 06 Nov 1994 08:49:37 GMT (Unix 784_111_777)
    let now = UNIX_EPOCH + Duration::from_secs(784_111_767); // 10s earlier

    assert_eq!(
        parse_retry_after_at("42", now),
        Some(Duration::from_secs(42))
    );
    assert_eq!(
        parse_retry_after_at("Sun, 06 Nov 1994 08:49:37 GMT", now),
        Some(Duration::from_secs(10))
    );
    // Past date clamps to 0s.
    let later = UNIX_EPOCH + Duration::from_secs(784_111_900);
    assert_eq!(
        parse_retry_after_at("Sun, 06 Nov 1994 08:49:37 GMT", later),
        Some(Duration::ZERO)
    );
    // RFC 850 (2-digit year 1970..2069).
    assert_eq!(
        parse_retry_after_at("Sunday, 06-Nov-94 08:49:37 GMT", now),
        Some(Duration::from_secs(10))
    );
    // ANSI C asctime() with double space before single-digit day.
    assert_eq!(
        parse_retry_after_at("Sun Nov  6 08:49:37 1994", now),
        Some(Duration::from_secs(10))
    );
}

#[test]
fn retry_after_validates_leap_years_and_rejects_invalid_dates() {
    let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    // 2024 is leap year; Feb 29 valid.
    assert!(parse_retry_after_at("Thu, 29 Feb 2024 00:00:00 GMT", base).is_some());
    // 2023 is not leap year; Feb 29 invalid.
    assert_eq!(
        parse_retry_after_at("Wed, 29 Feb 2023 00:00:00 GMT", base),
        None
    );
    // Missing GMT, bad month, bad time, negative seconds, pre-1970.
    assert_eq!(
        parse_retry_after_at("Sun, 06 Nov 1994 08:49:37 UTC", base),
        None
    );
    assert_eq!(
        parse_retry_after_at("Sun, 06 Foo 1994 08:49:37 GMT", base),
        None
    );
    assert_eq!(
        parse_retry_after_at("Sun, 06 Nov 1994 24:00:00 GMT", base),
        None
    );
    assert_eq!(parse_retry_after_at("-5", base), None);
    assert_eq!(
        parse_retry_after_at("Thu, 01 Jan 1969 00:00:00 GMT", base),
        None
    );
}

#[test]
fn retry_policy_caps_retry_after_and_exponential_jitter_at_max_backoff() {
    let policy = RetryPolicy {
        max_retries: 5,
        initial_backoff_ms: 200,
        max_backoff_ms: 500,
        jitter_ms: 300,
    };
    assert_eq!(
        policy.backoff_delay(0, 123, Some(Duration::from_secs(60))),
        Duration::from_millis(500)
    );
    assert_eq!(
        policy.backoff_delay(0, 123, Some(Duration::from_millis(120))),
        Duration::from_millis(120)
    );
    for attempt in 0..10 {
        let d = policy.backoff_delay(attempt, attempt as u64 + 7, None);
        assert!(d <= Duration::from_millis(500), "attempt {attempt}: {d:?}");
    }
}

// ---------------------------------------------------------------------------
// 3. 4 protocols × cross-chunk UTF-8 + mixed \r\n/\n + : ping comments
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_chat_handles_cross_chunk_utf8_mixed_newlines_and_pings() {
    let sse = concat!(
        ": ping\r\n",
        "data: {\"model\":\"gpt-utf8\",\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}\n\n",
        ": keepalive\n",
        "data: {\"model\":\"gpt-utf8\",\"choices\":[{\"delta\":{\"content\":\"世界🚀\"},\"finish_reason\":\"stop\"}]}\r\n\r\n",
        "data: [DONE]\n\n"
    );
    let (url, server) = spawn_raw_sse_drip(sse.as_bytes().to_vec(), 2).await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let mut deltas = String::new();
    let resp = client
        .send_openai_chat_stream_cancellable(&mk_req(&[]), None, |ev| {
            if let OpenAiStreamDelta::Text(t) = ev {
                deltas.push_str(t);
            }
        })
        .await
        .expect("ok");
    assert_eq!(deltas, "你好世界🚀");
    assert_eq!(resp.output_text, "你好世界🚀");
    assert_eq!(resp.usage.provenance, UsageProvenance::EstimatedUnavailable);
    server.abort();
}

#[tokio::test]
async fn openai_responses_handles_cross_chunk_utf8_mixed_newlines_and_pings() {
    let sse = concat!(
        ": ping\r\n",
        "event: response.output_text.delta\r\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"こんにちは\"}\n\n",
        ": ping\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"🌸\"}\r\n\r\n",
        "event: response.completed\r\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-5\",\"status\":\"completed\"}}\n\n"
    );
    let (url, server) = spawn_raw_sse_drip(sse.as_bytes().to_vec(), 2).await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let resp = client
        .send_openai_responses_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("ok");
    assert_eq!(resp.output_text, "こんにちは🌸");
    assert_eq!(resp.finish_reason.as_deref(), Some("completed"));
    server.abort();
}

#[tokio::test]
async fn anthropic_handles_cross_chunk_utf8_mixed_newlines_and_pings() {
    let sse = concat!(
        ": ping\r\n",
        "event: content_block_delta\r\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"测试中文\"}}\n\n",
        ": keepalive\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"✨\"}}\r\n\r\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let (url, server) = spawn_raw_sse_drip(sse.as_bytes().to_vec(), 2).await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let resp = client
        .send_anthropic_messages_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("ok");
    assert_eq!(resp.output_text, "测试中文✨");
    server.abort();
}

#[tokio::test]
async fn gemini_handles_cross_chunk_utf8_mixed_newlines_and_pings() {
    let sse = concat!(
        ": ping\r\n",
        "data: {\"modelVersion\":\"gemini-2.5\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"안녕하세\"}]}}]}\n\n",
        ": ping\n",
        "data: {\"modelVersion\":\"gemini-2.5\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"요🎯\"}]},\"finishReason\":\"STOP\"}]}\r\n\r\n"
    );
    let (url, server) = spawn_raw_sse_drip(sse.as_bytes().to_vec(), 2).await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let resp = client
        .send_gemini_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("ok");
    assert_eq!(resp.output_text, "안녕하세요🎯");
    server.abort();
}

// ---------------------------------------------------------------------------
// 4. 4 protocols × mid-stream drop never retries
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_chat_mid_stream_drop_never_retries() {
    let hits = Arc::new(AtomicUsize::new(0));
    let (url, server) = spawn_chunked_drop_server(
        "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n",
        Arc::clone(&hits),
    )
    .await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(fast_retry(3));
    let err = client
        .send_openai_chat_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect_err("must fail");
    assert!(matches!(err, GatewayError::Transport(_)));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn openai_responses_mid_stream_drop_never_retries() {
    let hits = Arc::new(AtomicUsize::new(0));
    let (url, server) = spawn_chunked_drop_server(
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"half\"}\n\n",
        Arc::clone(&hits),
    )
    .await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(fast_retry(3));
    let err = client
        .send_openai_responses_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect_err("must fail");
    assert!(matches!(err, GatewayError::Transport(_)));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn anthropic_mid_stream_drop_never_retries() {
    let hits = Arc::new(AtomicUsize::new(0));
    let (url, server) = spawn_chunked_drop_server(
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"half\"}}\n\n",
        Arc::clone(&hits),
    )
    .await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(fast_retry(3));
    let err = client
        .send_anthropic_messages_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect_err("must fail");
    assert!(matches!(err, GatewayError::Transport(_)));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn gemini_mid_stream_drop_never_retries() {
    let hits = Arc::new(AtomicUsize::new(0));
    let (url, server) = spawn_chunked_drop_server(
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"half\"}]}}]}\n\n",
        Arc::clone(&hits),
    )
    .await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(fast_retry(3));
    let err = client
        .send_gemini_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect_err("must fail");
    assert!(matches!(err, GatewayError::Transport(_)));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.abort();
}

// ---------------------------------------------------------------------------
// 5. 4 protocols × pre-delta retry (429/502/503/504 + HTTP-date + non-retry 400)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_chat_pre_delta_retries_502_503_504_and_never_retries_400() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (url, server) = spawn_http_mock(move |_req| match hits_srv.fetch_add(1, Ordering::SeqCst) {
        0 => Response::builder()
            .status(StatusCode::BAD_GATEWAY)
            .header(http::header::RETRY_AFTER, "0")
            .body(Full::new(Bytes::from("502")))
            .expect("resp"),
        1 => Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header(http::header::RETRY_AFTER, "0")
            .body(Full::new(Bytes::from("503")))
            .expect("resp"),
        2 => Response::builder()
            .status(StatusCode::GATEWAY_TIMEOUT)
            .header(http::header::RETRY_AFTER, "0")
            .body(Full::new(Bytes::from("504")))
            .expect("resp"),
        _ => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(
                "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )))
            .expect("resp"),
    })
    .await;

    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(fast_retry(3));
    let resp = client
        .send_openai_chat_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("must recover after 502/503/504");
    assert_eq!(resp.output_text, "ok");
    assert_eq!(hits.load(Ordering::SeqCst), 4);
    server.abort();

    let bad_hits = Arc::new(AtomicUsize::new(0));
    let bad_hits_srv = Arc::clone(&bad_hits);
    let (bad_url, bad_server) = spawn_http_mock(move |_req| {
        bad_hits_srv.fetch_add(1, Ordering::SeqCst);
        Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .body(Full::new(Bytes::from("bad request")))
            .expect("resp")
    })
    .await;
    let bad_client = GatewayClient::new(cfg(bad_url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(fast_retry(3));
    let err = bad_client
        .send_openai_chat_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect_err("400 must fail");
    assert!(matches!(err, GatewayError::HttpStatus { status: 400, .. }));
    assert_eq!(bad_hits.load(Ordering::SeqCst), 1);
    bad_server.abort();
}

#[tokio::test]
async fn openai_responses_pre_delta_retries_429_with_http_date_and_recovers() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (url, server) = spawn_http_mock(move |_req| {
        if hits_srv.fetch_add(1, Ordering::SeqCst) == 0 {
            Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                // Past HTTP-date parses to Duration::ZERO.
                .header(http::header::RETRY_AFTER, "Sun, 06 Nov 1994 08:49:37 GMT")
                .body(Full::new(Bytes::from("rate limited")))
                .expect("resp")
        } else {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"recovered\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
                )))
                .expect("resp")
        }
    })
    .await;

    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy {
            max_retries: 2,
            initial_backoff_ms: 500,
            max_backoff_ms: 1_000,
            jitter_ms: 0,
        });
    let started = Instant::now();
    let resp = client
        .send_openai_responses_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("recovered");
    assert_eq!(resp.output_text, "recovered");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(started.elapsed() < Duration::from_millis(400));
    server.abort();
}

#[tokio::test]
async fn anthropic_pre_delta_retries_503_with_retry_after_and_recovers() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (url, server) = spawn_http_mock(move |_req| {
        if hits_srv.fetch_add(1, Ordering::SeqCst) == 0 {
            Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(http::header::RETRY_AFTER, "0")
                .body(Full::new(Bytes::from("overloaded")))
                .expect("resp")
        } else {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )))
                .expect("resp")
        }
    })
    .await;

    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(fast_retry(2));
    let resp = client
        .send_anthropic_messages_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("recovered");
    assert_eq!(resp.output_text, "ok");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn gemini_pre_delta_retries_on_drop_and_429_then_succeeds() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let attempt = hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            if attempt == 0 {
                // Pre-delta connection drop before headers.
                drop(stream);
            } else if attempt == 1 {
                let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwait";
                let _ = stream.write_all(resp.as_bytes()).await;
            } else {
                let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"gemini-ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        }
    });

    let client = GatewayClient::new(cfg(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client")
    .with_retry_policy(fast_retry(3));
    let resp = client
        .send_gemini_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("recovered");
    assert_eq!(resp.output_text, "gemini-ok");
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    server.abort();
}

// ---------------------------------------------------------------------------
// 6. CancelToken across phases & zero-zombie socket closure
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancel_during_response_headers_closes_socket_without_zombie() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let connected = Arc::new(Notify::new());
    let connected_srv = Arc::clone(&connected);
    let closed_cleanly = Arc::new(AtomicUsize::new(0));
    let closed_srv = Arc::clone(&closed_cleanly);

    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf).await;
            connected_srv.notify_one();
            // Hold headers open; expect peer close promptly after cancel.
            let mut probe = [0u8; 16];
            if tokio::time::timeout(Duration::from_millis(800), stream.read(&mut probe))
                .await
                .is_ok_and(|res| matches!(res, Ok(0) | Err(_)))
            {
                closed_srv.store(1, Ordering::SeqCst);
            }
        }
    });

    let client = GatewayClient::new(cfg(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client")
    .with_retry_policy(fast_retry(2));
    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        connected.notified().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_trigger.cancel();
    });

    let err = client
        .send_openai_chat_stream_cancellable(&mk_req(&[]), Some(&cancel), |_| {})
        .await
        .expect_err("must cancel while awaiting headers");
    assert_eq!(err, GatewayError::Cancelled);

    let _ = server.await;
    assert_eq!(
        closed_cleanly.load(Ordering::SeqCst),
        1,
        "server must observe TCP EOF/reset promptly (no zombie socket)"
    );
}

#[tokio::test]
async fn cancel_during_error_body_read_aborts_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let sent_hdr = Arc::new(Notify::new());
    let sent_hdr_srv = Arc::clone(&sent_hdr);

    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let hdr = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 1024\r\n\r\npartial";
            let _ = stream.write_all(hdr.as_bytes()).await;
            let _ = stream.flush().await;
            sent_hdr_srv.notify_one();
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });

    let client = GatewayClient::new(cfg(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client")
    .with_retry_policy(fast_retry(3));
    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        sent_hdr.notified().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_trigger.cancel();
    });

    let started = Instant::now();
    let err = client
        .send_anthropic_messages_stream_cancellable(&mk_req(&[]), Some(&cancel), |_| {})
        .await
        .expect_err("must cancel during error body read");
    assert_eq!(err, GatewayError::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(1));
    server.abort();
}

#[tokio::test]
async fn openai_responses_cancels_mid_stream_and_closes_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let closed = Arc::new(AtomicUsize::new(0));
    let closed_srv = Arc::clone(&closed);

    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let chunk = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"p1\"}\n\n";
            let _ = stream.write_all(chunk.as_bytes()).await;
            let _ = stream.flush().await;
            let mut probe = [0u8; 16];
            if tokio::time::timeout(Duration::from_millis(800), stream.read(&mut probe))
                .await
                .is_ok_and(|res| matches!(res, Ok(0) | Err(_)))
            {
                closed_srv.store(1, Ordering::SeqCst);
            }
        }
    });

    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let got = Arc::new(Notify::new());
    let wait = Arc::clone(&got);
    tokio::spawn(async move {
        wait.notified().await;
        trigger.cancel();
    });

    let client = GatewayClient::new(cfg(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let err = client
        .send_openai_responses_stream_cancellable(&mk_req(&[]), Some(&cancel), |_| {
            got.notify_one();
        })
        .await
        .expect_err("must cancel");
    assert_eq!(err, GatewayError::Cancelled);
    let _ = server.await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn gemini_cancels_mid_stream_and_closes_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let closed = Arc::new(AtomicUsize::new(0));
    let closed_srv = Arc::clone(&closed);

    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let chunk = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"p1\"}]}}]}\n\n";
            let _ = stream.write_all(chunk.as_bytes()).await;
            let _ = stream.flush().await;
            let mut probe = [0u8; 16];
            if tokio::time::timeout(Duration::from_millis(800), stream.read(&mut probe))
                .await
                .is_ok_and(|res| matches!(res, Ok(0) | Err(_)))
            {
                closed_srv.store(1, Ordering::SeqCst);
            }
        }
    });

    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let got = Arc::new(Notify::new());
    let wait = Arc::clone(&got);
    tokio::spawn(async move {
        wait.notified().await;
        trigger.cancel();
    });

    let client = GatewayClient::new(cfg(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let err = client
        .send_gemini_stream_cancellable(&mk_req(&[]), Some(&cancel), |_| {
            got.notify_one();
        })
        .await
        .expect_err("must cancel");
    assert_eq!(err, GatewayError::Cancelled);
    let _ = server.await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn anthropic_cancels_mid_stream_and_closes_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let closed = Arc::new(AtomicUsize::new(0));
    let closed_srv = Arc::clone(&closed);

    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let chunk = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"p1\"}}\n\n";
            let _ = stream.write_all(chunk.as_bytes()).await;
            let _ = stream.flush().await;
            let mut probe = [0u8; 16];
            if tokio::time::timeout(Duration::from_millis(800), stream.read(&mut probe))
                .await
                .is_ok_and(|res| matches!(res, Ok(0) | Err(_)))
            {
                closed_srv.store(1, Ordering::SeqCst);
            }
        }
    });

    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    let got = Arc::new(Notify::new());
    let wait = Arc::clone(&got);
    tokio::spawn(async move {
        wait.notified().await;
        trigger.cancel();
    });

    let client = GatewayClient::new(cfg(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let err = client
        .send_anthropic_messages_stream_cancellable(&mk_req(&[]), Some(&cancel), |_| {
            got.notify_one();
        })
        .await
        .expect_err("must cancel");
    assert_eq!(err, GatewayError::Cancelled);
    let _ = server.await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// 7. 4 protocols × out-of-order tool calls, malformed JSON, in-band errors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_chat_tool_calls_out_of_order_and_malformed_errors() {
    let cases: &[(&str, bool)] = &[
        // Out-of-order index 2 before index 0 succeeds and preserves index order.
        (
            concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"c2\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"p\\\":\\\"b\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"p\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a\\\"}\"}}]}}]}\n\n",
                "data: [DONE]\n\n"
            ),
            true,
        ),
        // Truncated JSON arguments -> Decode error.
        (
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"p\\\":\"}}]}}]}\n\ndata: [DONE]\n\n",
            false,
        ),
        // Non-object JSON arguments -> Decode error.
        (
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"[1,2,3]\"}}]}}]}\n\ndata: [DONE]\n\n",
            false,
        ),
        // Negative index -> Decode error.
        (
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":-1,\"id\":\"c0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n",
            false,
        ),
        // In-band error object -> Decode error.
        (
            "data: {\"error\":{\"message\":\"upstream exploded\"}}\n\n",
            false,
        ),
    ];

    for (i, (sse, expect_ok)) in cases.iter().enumerate() {
        let body = (*sse).to_string();
        let (url, server) = spawn_http_mock(move |_| {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(body.clone())))
                .expect("resp")
        })
        .await;
        let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
        let res = client
            .send_openai_chat_stream_cancellable(&mk_req(&["read_file"]), None, |_| {})
            .await;
        if *expect_ok {
            let resp = res.expect("out-of-order case ok");
            assert_eq!(resp.tool_calls.len(), 2);
            assert_eq!(resp.tool_calls[0].call_id, "c0");
            assert_eq!(resp.tool_calls[0].arguments["p"], "a");
            assert_eq!(resp.tool_calls[1].call_id, "c2");
            assert_eq!(resp.tool_calls[1].arguments["p"], "b");
        } else {
            assert!(
                matches!(res, Err(GatewayError::Decode(_))),
                "case {i} expected Decode error, got {res:?}"
            );
        }
        server.abort();
    }
}

#[tokio::test]
async fn openai_responses_tool_calls_out_of_order_and_malformed_errors() {
    // Args delta arrives BEFORE output_item.added (resolved via item_id -> synthetic -> output_index migration).
    let ok_sse = concat!(
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_late\",\"delta\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"fc_late\",\"type\":\"function_call\",\"call_id\":\"call_late\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
        "event: response.incomplete\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"model\":\"gpt-5\",\"status\":\"incomplete\",\"usage\":{\"input_tokens\":50,\"output_tokens\":10}}}\n\n"
    );
    let (url, server) = spawn_http_mock(move |_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(ok_sse)))
            .expect("resp")
    })
    .await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let resp = client
        .send_openai_responses_stream_cancellable(&mk_req(&["read_file"]), None, |_| {})
        .await
        .expect("ok");
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].call_id, "call_late");
    assert_eq!(resp.tool_calls[0].arguments["path"], "a.rs");
    assert_eq!(resp.finish_reason.as_deref(), Some("incomplete"));
    server.abort();

    // Malformed args + invalid output_index + in-band error.
    for bad_sse in [
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read_file\",\"arguments\":\"{bad\"}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":99999,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read_file\",\"arguments\":\"{}\"}}\n\n",
        "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"failed\"}}}\n\n",
    ] {
        let body = bad_sse.to_string();
        let (bad_url, bad_srv) = spawn_http_mock(move |_| {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(body.clone())))
                .expect("resp")
        })
        .await;
        let bad_client = GatewayClient::new(cfg(bad_url, UsageProvenance::SimulatedMockServer))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
        let err = bad_client
            .send_openai_responses_stream_cancellable(&mk_req(&["read_file"]), None, |_| {})
            .await
            .expect_err("must fail with Decode");
        assert!(matches!(err, GatewayError::Decode(_)));
        bad_srv.abort();
    }
}

#[tokio::test]
async fn anthropic_tool_use_out_of_order_and_malformed_errors() {
    // input_json_delta arrives BEFORE content_block_start and must NOT be overwritten.
    let ok_sse = concat!(
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"lib.rs\\\"}\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_ooo\",\"name\":\"read_file\",\"input\":{}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_init\",\"name\":\"read_file\",\"input\":{\"path\":\"init.rs\"}}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let (url, server) = spawn_http_mock(move |_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(ok_sse)))
            .expect("resp")
    })
    .await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let resp = client
        .send_anthropic_messages_stream_cancellable(&mk_req(&["read_file"]), None, |_| {})
        .await
        .expect("ok");
    assert_eq!(resp.tool_calls.len(), 2);
    assert_eq!(resp.tool_calls[0].call_id, "toolu_init");
    assert_eq!(resp.tool_calls[0].arguments["path"], "init.rs");
    assert_eq!(resp.tool_calls[1].call_id, "toolu_ooo");
    assert_eq!(resp.tool_calls[1].arguments["path"], "lib.rs");
    server.abort();

    for bad_sse in [
        // Non-object input on tool_use start.
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"read_file\",\"input\":[1,2]}}\n\n",
        // Truncated partial_json.
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"read_file\",\"input\":{}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\":\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        // In-band error.
        "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"overloaded\"}}\n\n",
    ] {
        let body = bad_sse.to_string();
        let (bad_url, bad_srv) = spawn_http_mock(move |_| {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(body.clone())))
                .expect("resp")
        })
        .await;
        let bad_client = GatewayClient::new(cfg(bad_url, UsageProvenance::SimulatedMockServer))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
        let err = bad_client
            .send_anthropic_messages_stream_cancellable(&mk_req(&["read_file"]), None, |_| {})
            .await
            .expect_err("must fail with Decode");
        assert!(matches!(err, GatewayError::Decode(_)));
        bad_srv.abort();
    }
}

#[tokio::test]
async fn gemini_function_call_malformed_and_in_band_error_handling() {
    for bad_sse in [
        // Non-object args array.
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read_file\",\"args\":[1,2]}}]}}]}\n\n",
        // Truncated JSON string args.
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read_file\",\"args\":\"{\\\"x\\\":\"}}]}}]}\n\n",
        // Missing name.
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"args\":{}}}]}}]}\n\n",
        // Malformed SSE JSON.
        "data: {not-json\n\n",
        // In-band error.
        "data: {\"error\":{\"message\":\"quota exceeded\"}}\n\n",
    ] {
        let body = bad_sse.to_string();
        let (url, srv) = spawn_http_mock(move |_| {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(body.clone())))
                .expect("resp")
        })
        .await;
        let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
        let err = client
            .send_gemini_stream_cancellable(&mk_req(&["read_file"]), None, |_| {})
            .await
            .expect_err("must fail with Decode");
        assert!(matches!(err, GatewayError::Decode(_)));
        srv.abort();
    }
}

// ---------------------------------------------------------------------------
// 8. 4 protocols × honest usage provenance, multi-chunk merge, reasoning tokens
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_chat_honest_usage_merge_reasoning_missing_and_invalid() {
    // Valid multi-chunk usage merge with cached_tokens & reasoning_tokens.
    let ok_sse = concat!(
        "data: {\"model\":\"o3\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":{\"prompt_tokens\":100,\"prompt_tokens_details\":{\"cached_tokens\":40}}}\n\n",
        "data: {\"model\":\"o3\",\"choices\":[],\"usage\":{\"completion_tokens\":30,\"completion_tokens_details\":{\"reasoning_tokens\":12}}}\n\n",
        "data: [DONE]\n\n"
    );
    let (url, srv) = spawn_http_mock(move |_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(ok_sse)))
            .expect("resp")
    })
    .await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::RealProviderReceipt))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let resp = client
        .send_openai_chat_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("ok");
    assert_eq!(resp.usage.total_input_tokens, Some(100));
    assert_eq!(resp.usage.cached_input_tokens, Some(40));
    assert_eq!(resp.usage.uncached_input_tokens, Some(60));
    assert_eq!(resp.usage.output_tokens, Some(30));
    assert_eq!(extract_reasoning_tokens(&resp.usage), Some(12));
    assert_eq!(resp.usage.provenance, UsageProvenance::RealProviderReceipt);
    srv.abort();

    // Missing, cached > total, and negative token usage -> strictly EstimatedUnavailable + all None.
    for bad_sse in [
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"prompt_tokens_details\":{\"cached_tokens\":20}}}\n\ndata: [DONE]\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":-5,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n",
    ] {
        let body = bad_sse.to_string();
        let (bad_url, bad_srv) = spawn_http_mock(move |_| {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(body.clone())))
                .expect("resp")
        })
        .await;
        let c = GatewayClient::new(cfg(bad_url, UsageProvenance::RealProviderReceipt))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
        let r = c
            .send_openai_chat_stream_cancellable(&mk_req(&[]), None, |_| {})
            .await
            .expect("must not fabricate");
        assert_eq!(r.usage.provenance, UsageProvenance::EstimatedUnavailable);
        assert_eq!(r.usage.total_input_tokens, None);
        assert_eq!(r.usage.cached_input_tokens, None);
        assert_eq!(r.usage.uncached_input_tokens, None);
        assert_eq!(r.usage.output_tokens, None);
        assert_eq!(r.usage.raw_source, None);
        bad_srv.abort();
    }
}

#[tokio::test]
async fn openai_responses_honest_usage_merge_reasoning_missing_and_invalid() {
    let ok_sse = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-5\",\"usage\":{\"input_tokens\":200,\"input_tokens_details\":{\"cached_tokens\":150}}}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"output_tokens\":45,\"output_tokens_details\":{\"reasoning_tokens\":20}}}}\n\n"
    );
    let (url, srv) = spawn_http_mock(move |_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(ok_sse)))
            .expect("resp")
    })
    .await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::RealProviderReceipt))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let resp = client
        .send_openai_responses_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("ok");
    assert_eq!(resp.usage.total_input_tokens, Some(200));
    assert_eq!(resp.usage.cached_input_tokens, Some(150));
    assert_eq!(resp.usage.uncached_input_tokens, Some(50));
    assert_eq!(resp.usage.output_tokens, Some(45));
    assert_eq!(extract_reasoning_tokens(&resp.usage), Some(20));
    assert_eq!(resp.usage.provenance, UsageProvenance::RealProviderReceipt);
    srv.abort();

    for bad_sse in [
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":5,\"input_tokens_details\":{\"cached_tokens\":9}}}}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":\"oops\"}}}\n\n",
    ] {
        let body = bad_sse.to_string();
        let (bad_url, bad_srv) = spawn_http_mock(move |_| {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(body.clone())))
                .expect("resp")
        })
        .await;
        let c = GatewayClient::new(cfg(bad_url, UsageProvenance::RealProviderReceipt))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
        let r = c
            .send_openai_responses_stream_cancellable(&mk_req(&[]), None, |_| {})
            .await
            .expect("must not fabricate");
        assert_eq!(r.usage.provenance, UsageProvenance::EstimatedUnavailable);
        assert_eq!(r.usage.total_input_tokens, None);
        assert_eq!(r.usage.raw_source, None);
        bad_srv.abort();
    }
}

#[tokio::test]
async fn anthropic_honest_usage_merge_reasoning_missing_and_invalid() {
    let ok_sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":20,\"cache_read_input_tokens\":80,\"cache_creation_input_tokens\":10}}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":25,\"thinking_tokens\":7}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let (url, srv) = spawn_http_mock(move |_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(ok_sse)))
            .expect("resp")
    })
    .await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::RealProviderReceipt))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let resp = client
        .send_anthropic_messages_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("ok");
    assert_eq!(resp.usage.uncached_input_tokens, Some(20));
    assert_eq!(resp.usage.cached_input_tokens, Some(80));
    assert_eq!(resp.usage.cache_creation_input_tokens, Some(10));
    assert_eq!(resp.usage.total_input_tokens, Some(110));
    assert_eq!(resp.usage.output_tokens, Some(25));
    assert_eq!(extract_reasoning_tokens(&resp.usage), Some(7));
    assert_eq!(resp.usage.provenance, UsageProvenance::RealProviderReceipt);
    srv.abort();

    for bad_sse in [
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":\"bad\"}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    ] {
        let body = bad_sse.to_string();
        let (bad_url, bad_srv) = spawn_http_mock(move |_| {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(body.clone())))
                .expect("resp")
        })
        .await;
        let c = GatewayClient::new(cfg(bad_url, UsageProvenance::RealProviderReceipt))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
        let r = c
            .send_anthropic_messages_stream_cancellable(&mk_req(&[]), None, |_| {})
            .await
            .expect("must not fabricate");
        assert_eq!(r.usage.provenance, UsageProvenance::EstimatedUnavailable);
        assert_eq!(r.usage.total_input_tokens, None);
        assert_eq!(r.usage.raw_source, None);
        bad_srv.abort();
    }
}

#[tokio::test]
async fn gemini_honest_usage_merge_reasoning_missing_and_invalid() {
    let ok_sse = concat!(
        "data: {\"modelVersion\":\"gemini-2.5-pro\",\"usageMetadata\":{\"promptTokenCount\":300,\"cachedContentTokenCount\":120}}\n\n",
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"done\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"candidatesTokenCount\":50,\"thoughtsTokenCount\":18}}\n\n"
    );
    let (url, srv) = spawn_http_mock(move |_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(ok_sse)))
            .expect("resp")
    })
    .await;
    let client = GatewayClient::new(cfg(url, UsageProvenance::RealProviderReceipt))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let resp = client
        .send_gemini_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("ok");
    assert_eq!(resp.usage.total_input_tokens, Some(300));
    assert_eq!(resp.usage.cached_input_tokens, Some(120));
    assert_eq!(resp.usage.uncached_input_tokens, Some(180));
    assert_eq!(resp.usage.output_tokens, Some(50));
    assert_eq!(extract_reasoning_tokens(&resp.usage), Some(18));
    assert_eq!(resp.usage.provenance, UsageProvenance::RealProviderReceipt);
    srv.abort();

    for bad_sse in [
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"done\"}]},\"finishReason\":\"STOP\"}]}\n\n",
        "data: {\"usageMetadata\":{\"promptTokenCount\":10,\"cachedContentTokenCount\":50}}\n\ndata: [DONE]\n\n",
        "data: {\"usageMetadata\":{\"thoughtsTokenCount\":\"NaN\"}}\n\ndata: [DONE]\n\n",
    ] {
        let body = bad_sse.to_string();
        let (bad_url, bad_srv) = spawn_http_mock(move |_| {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(body.clone())))
                .expect("resp")
        })
        .await;
        let c = GatewayClient::new(cfg(bad_url, UsageProvenance::RealProviderReceipt))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
        let r = c
            .send_gemini_stream_cancellable(&mk_req(&[]), None, |_| {})
            .await
            .expect("must not fabricate");
        assert_eq!(r.usage.provenance, UsageProvenance::EstimatedUnavailable);
        assert_eq!(r.usage.total_input_tokens, None);
        assert_eq!(r.usage.raw_source, None);
        bad_srv.abort();
    }
}

// ---------------------------------------------------------------------------
// 9. 4 protocols × inline image base64 limits pre-I/O
// ---------------------------------------------------------------------------

#[tokio::test]
async fn all_four_protocols_reject_oversized_inline_image_pre_io() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (url, server) = spawn_http_mock(move |_| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        Response::builder()
            .status(StatusCode::OK)
            .body(Full::new(Bytes::from("should not hit")))
            .expect("resp")
    })
    .await;

    let oversized = vec![0u8; MAX_INLINE_IMAGE_BYTES + 1];
    let b64 = base64_encode(&oversized);
    let mut req = mk_req(&[]);
    req.plan.dynamic_suffix_segments.push(CanonicalSegment::new(
        "img-big",
        SegmentKind::UserMessage,
        TrustTier::User,
        false,
        "oversized",
        vec![AttachmentRef {
            id: "big-png".to_string(),
            media_type: "image/png".to_string(),
            sha256: "0".repeat(64),
            byte_len: oversized.len() as u64,
            uri: format!("data:image/png;base64,{b64}"),
            trust_tier: TrustTier::User,
            label: None,
        }],
    ));

    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());

    for err in [
        client
            .send_openai_chat_stream_cancellable(&req, None, |_| {})
            .await
            .expect_err("openai must reject"),
        client
            .send_openai_responses_stream_cancellable(&req, None, |_| {})
            .await
            .expect_err("responses must reject"),
        client
            .send_anthropic_messages_stream_cancellable(&req, None, |_| {})
            .await
            .expect_err("anthropic must reject"),
        client
            .send_gemini_stream_cancellable(&req, None, |_| {})
            .await
            .expect_err("gemini must reject"),
    ] {
        let msg = err.to_string();
        assert!(matches!(err, GatewayError::InvalidConfig(_)));
        assert!(msg.contains("exceeds maximum allowed size"), "msg={msg}");
        assert!(!msg.contains("AAAA"), "error must not leak base64 bytes");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    server.abort();
}

#[tokio::test]
async fn all_four_protocols_reject_bad_inline_image_and_allow_cas_uri() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (url, server) = spawn_http_mock(move |req| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        let path = req.uri().path();
        let sse = if path.contains("/messages") {
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        } else if path.contains("/responses") {
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
        } else if path.contains("streamGenerateContent") {
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n"
        } else {
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
        };
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(sse)))
            .expect("resp")
    })
    .await;

    let mut bad_req = mk_req(&[]);
    bad_req
        .plan
        .dynamic_suffix_segments
        .push(CanonicalSegment::new(
            "img-bad",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            "bad image",
            vec![AttachmentRef {
                id: "bad-svg".to_string(),
                media_type: "image/svg+xml".to_string(),
                sha256: "1".repeat(64),
                byte_len: 12,
                uri: "data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=".to_string(),
                trust_tier: TrustTier::User,
                label: None,
            }],
        ));

    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());

    for err in [
        client
            .send_openai_chat_stream_cancellable(&bad_req, None, |_| {})
            .await
            .expect_err("openai"),
        client
            .send_openai_responses_stream_cancellable(&bad_req, None, |_| {})
            .await
            .expect_err("responses"),
        client
            .send_anthropic_messages_stream_cancellable(&bad_req, None, |_| {})
            .await
            .expect_err("anthropic"),
        client
            .send_gemini_stream_cancellable(&bad_req, None, |_| {})
            .await
            .expect_err("gemini"),
    ] {
        let msg = err.to_string();
        assert!(matches!(err, GatewayError::InvalidConfig(_)));
        assert!(!msg.contains("PHN2Zz4"), "error must not leak base64 bytes");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // Non-data: cas:// URI must still pass pre-I/O checks on all 4 protocols.
    let mut cas_req = mk_req(&[]);
    cas_req
        .plan
        .dynamic_suffix_segments
        .push(CanonicalSegment::new(
            "img-cas",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            "dehydrated image ref",
            vec![AttachmentRef {
                id: "cas-1".to_string(),
                media_type: "image/png".to_string(),
                sha256: "2".repeat(64),
                byte_len: 42,
                uri: "cas://sha256/2222".to_string(),
                trust_tier: TrustTier::User,
                label: Some("shot.png".to_string()),
            }],
        ));
    client
        .send_openai_chat_stream_cancellable(&cas_req, None, |_| {})
        .await
        .expect("openai cas");
    client
        .send_openai_responses_stream_cancellable(&cas_req, None, |_| {})
        .await
        .expect("responses cas");
    client
        .send_anthropic_messages_stream_cancellable(&cas_req, None, |_| {})
        .await
        .expect("anthropic cas");
    client
        .send_gemini_stream_cancellable(&cas_req, None, |_| {})
        .await
        .expect("gemini cas");
    assert_eq!(hits.load(Ordering::SeqCst), 4);
    server.abort();
}

#[test]
fn sse_decoder_default_uses_non_zero_cap_and_extract_reasoning_tokens_is_strict() {
    let d = SseDecoder::default();
    assert!(d.max_frame_bytes() > 0);

    let r = axon_protocol::ProviderUsageReceipt {
        total_input_tokens: Some(10),
        cached_input_tokens: None,
        uncached_input_tokens: None,
        cache_creation_input_tokens: None,
        output_tokens: Some(5),
        provenance: UsageProvenance::SimulatedMockServer,
        raw_source: Some("openai_compat:p;reasoning_tokens=42".to_string()),
    };
    assert_eq!(extract_reasoning_tokens(&r), Some(42));

    let r_bad = axon_protocol::ProviderUsageReceipt {
        raw_source: Some("openai_compat:p;reasoning_tokens=abc".to_string()),
        ..r.clone()
    };
    assert_eq!(extract_reasoning_tokens(&r_bad), None);

    let r_none = axon_protocol::ProviderUsageReceipt {
        raw_source: Some("openai_compat:p".to_string()),
        ..r
    };
    assert_eq!(extract_reasoning_tokens(&r_none), None);
}

#[tokio::test]
async fn anthropic_tool_use_mid_stream_timeout_retries_and_recovers() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let hits_conn = Arc::clone(&hits_srv);
            tokio::spawn(async move {
                let attempt = hits_conn.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                if attempt == 0 {
                    let partial = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"deepseek-chat\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_1\",\"name\":\"read_file\",\"input\":{}}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"pa\"}}\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                        partial.len(),
                        partial
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                } else {
                    let full = concat!(
                        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"deepseek-chat\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_2\",\"name\":\"read_file\",\"input\":{}}}\n\n",
                        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}\n\n",
                        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
                        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        full.len(),
                        full
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                }
            });
        }
    });

    let mut c = cfg(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    );
    c.timeout_ms = 150;
    let client = GatewayClient::new(c)
        .expect("client")
        .with_retry_policy(fast_retry(2));
    let mut events_seen = 0usize;
    let resp = client
        .send_anthropic_messages_stream_cancellable(&mk_req(&[]), None, |_| {
            events_seen += 1;
        })
        .await
        .expect("tool_use mid-stream timeout should retry and recover");
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].tool_name, "read_file");
    assert_eq!(resp.tool_calls[0].call_id, "call_2");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(events_seen, 0);
    server.abort();
}

#[tokio::test]
async fn anthropic_tool_use_mid_stream_drop_retries_and_recovers() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let attempt = hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            if attempt == 0 {
                let partial = concat!(
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_drop\",\"name\":\"read_file\",\"input\":{}}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"p\"}}\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                    partial.len(),
                    partial
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                drop(stream);
            } else {
                let full = concat!(
                    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"deepseek-chat\",\"usage\":{\"input_tokens\":10,\"output_tokens\":1}}}\n\n",
                    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_ok\",\"name\":\"read_file\",\"input\":{}}}\n\n",
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"b.rs\\\"}\"}}\n\n",
                    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
                    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    full.len(),
                    full
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            }
        }
    });

    let client = GatewayClient::new(cfg(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client")
    .with_retry_policy(fast_retry(2));
    let resp = client
        .send_anthropic_messages_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("tool_use mid-stream drop should retry and recover");
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].call_id, "call_ok");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn anthropic_message_stop_completes_without_waiting_for_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let sse = concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"deepseek-chat\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                sse.len(),
                sse
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.flush().await;
            // Hold TCP open without chunked terminator or EOF.
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });

    let mut c = cfg(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    );
    c.timeout_ms = 300;
    let client = GatewayClient::new(c)
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let started = Instant::now();
    let resp = client
        .send_anthropic_messages_stream_cancellable(&mk_req(&[]), None, |_| {})
        .await
        .expect("message_stop must complete stream without waiting for EOF");
    assert_eq!(resp.output_text, "done");
    assert_eq!(resp.finish_reason.as_deref(), Some("end_turn"));
    assert!(started.elapsed() < Duration::from_millis(500));
    server.abort();
}

#[test]
fn model_limits_resolves_all_major_families_and_namespaces() {
    use crate::model_limits::{default_max_output_tokens_for_model, uses_max_completion_tokens};

    let cases = [
        ("deepseek-chat", 8_192),
        ("deepseek-reasoner", 65_536),
        ("deepseek/deepseek-r1-0528", 65_536),
        ("claude-opus-4-6", 128_000),
        ("us.anthropic.claude-opus-4-6-v1:0", 128_000),
        ("claude-sonnet-4-5-20250929", 64_000),
        ("claude-haiku-4-5", 64_000),
        ("claude-3-7-sonnet-20250219", 64_000),
        ("claude-opus-4-1", 32_000),
        ("claude-3-5-sonnet-20241022", 8_192),
        ("claude-3-opus-20240229", 4_096),
        ("gpt-5.4", 128_000),
        ("openai/o3", 100_000),
        ("o4-mini", 100_000),
        ("gpt-4.1", 32_768),
        ("gpt-4o", 16_384),
        ("models/gemini-2.5-pro", 65_536),
        ("gemini-2.0-flash", 8_192),
        ("qwen3-coder", 32_768),
        ("glm-4.7", 32_768),
        ("kimi-k2", 32_768),
        ("custom-local-llm", 8_192),
    ];
    for (model, expected) in cases {
        assert_eq!(
            default_max_output_tokens_for_model(model),
            expected,
            "model={model}"
        );
    }
    assert!(uses_max_completion_tokens("gpt-5.4"));
    assert!(uses_max_completion_tokens("openai/o3-mini"));
    assert!(!uses_max_completion_tokens("gpt-4o"));
    assert!(!uses_max_completion_tokens("deepseek-chat"));
}

#[test]
fn model_limits_parses_provider_400_ceiling_messages() {
    use crate::model_limits::parse_max_tokens_rejection;

    assert_eq!(
        parse_max_tokens_rejection(
            br#"{"error":{"message":"Invalid max_tokens value, the valid range of max_tokens is [1, 8192]"}}"#,
            65_536
        ),
        Some(8_192)
    );
    assert_eq!(
        parse_max_tokens_rejection(
            br#"max_tokens: 65536 > 8192, which is the maximum allowed"#,
            65_536
        ),
        Some(8_192)
    );
    assert_eq!(
        parse_max_tokens_rejection(br#"max_output_tokens must be at most 16384"#, 65_536),
        Some(16_384)
    );
    assert_eq!(
        parse_max_tokens_rejection(br#"max_tokens must be <= 4096"#, 16_384),
        Some(4_096)
    );
    assert_eq!(
        parse_max_tokens_rejection(br#"max_tokens is too large for this model"#, 65_536),
        Some(32_768)
    );
    assert_eq!(
        parse_max_tokens_rejection(br#"{"error":{"message":"invalid api key"}}"#, 8_192),
        None
    );
}

async fn spawn_json_mock<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(serde_json::Value) -> Response<Full<Bytes>> + Send + Sync + 'static,
{
    use http_body_util::BodyExt;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr: SocketAddr = listener.local_addr().expect("addr");
    let handler = Arc::new(handler);
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let io = TokioIo::new(stream);
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let h = Arc::clone(&h);
                    async move {
                        let bytes = req.into_body().collect().await.expect("body").to_bytes();
                        let val: serde_json::Value =
                            serde_json::from_slice(&bytes).expect("json body");
                        Ok::<_, Infallible>(h(val))
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}"), server)
}

#[tokio::test]
async fn anthropic_dynamic_max_tokens_and_400_clamp_learns_ceiling() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, u64)>::new()));
    let seen_srv = Arc::clone(&seen);
    let (url, server) = spawn_json_mock(move |body| {
        let model = body["model"].as_str().unwrap_or("").to_string();
        let max_tok = body["max_tokens"].as_u64().unwrap_or(0);
        seen_srv.lock().expect("lock").push((model.clone(), max_tok));
        if model == "deepseek-reasoner" && max_tok > 32_768 {
            Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Full::new(Bytes::from(
                    r#"{"error":{"message":"Invalid max_tokens value, valid range is [1, 32768]"}}"#,
                )))
                .expect("resp")
        } else {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(
                    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                )))
                .expect("resp")
        }
    })
    .await;

    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());

    let mut req_chat = mk_req(&[]);
    req_chat.model = "deepseek-chat".to_string();
    req_chat.max_output_tokens = None;
    let resp = client
        .send_anthropic_messages_stream_cancellable(&req_chat, None, |_| {})
        .await
        .expect("chat ok");
    assert_eq!(resp.output_text, "ok");

    let mut req_r = mk_req(&[]);
    req_r.model = "deepseek-reasoner".to_string();
    req_r.max_output_tokens = None;
    let resp2 = client
        .send_anthropic_messages_stream_cancellable(&req_r, None, |_| {})
        .await
        .expect("reasoner should clamp and recover even with retries disabled");
    assert_eq!(resp2.output_text, "ok");

    let resp3 = client
        .send_anthropic_messages_stream_cancellable(&req_r, None, |_| {})
        .await
        .expect("subsequent call uses learned cap");
    assert_eq!(resp3.output_text, "ok");

    let recorded = seen.lock().expect("lock").clone();
    assert_eq!(
        recorded,
        vec![
            ("deepseek-chat".to_string(), 8_192),
            ("deepseek-reasoner".to_string(), 65_536),
            ("deepseek-reasoner".to_string(), 32_768),
            ("deepseek-reasoner".to_string(), 32_768),
        ]
    );
    server.abort();
}

#[tokio::test]
async fn openai_chat_dynamic_max_tokens_completion_param_flip_and_400_clamp() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
    let seen_srv = Arc::clone(&seen);
    let (url, server) = spawn_json_mock(move |body| {
        seen_srv.lock().expect("lock").push(body.clone());
        if body["model"].as_str() == Some("future-reasoning-x") && body.get("max_tokens").is_some()
        {
            return Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Full::new(Bytes::from(
                    r#"{"error":{"message":"Unsupported parameter: 'max_tokens'. Use 'max_completion_tokens' instead."}}"#,
                )))
                .expect("resp");
        }
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(
                "data: {\"model\":\"m\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )))
            .expect("resp")
    })
    .await;

    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());

    for model in ["gpt-5.4", "deepseek-chat", "future-reasoning-x"] {
        let mut req = mk_req(&[]);
        req.model = model.to_string();
        req.max_output_tokens = None;
        let resp = client
            .send_openai_chat_stream_cancellable(&req, None, |_| {})
            .await
            .expect("openai chat ok");
        assert_eq!(resp.output_text, "ok");
    }

    let recorded = seen.lock().expect("lock").clone();
    assert_eq!(recorded.len(), 4);
    assert_eq!(recorded[0]["max_completion_tokens"], 128_000);
    assert!(recorded[0].get("max_tokens").is_none());
    assert_eq!(recorded[1]["max_tokens"], 8_192);
    assert!(recorded[1].get("max_completion_tokens").is_none());
    assert!(recorded[2].get("max_tokens").is_some());
    assert_eq!(recorded[3]["max_completion_tokens"], 8_192);
    assert!(recorded[3].get("max_tokens").is_none());
    server.abort();
}

#[tokio::test]
async fn gemini_dynamic_max_output_tokens_and_400_clamp() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let seen_srv = Arc::clone(&seen);
    let (url, server) = spawn_json_mock(move |body| {
        let max_tok = body["generationConfig"]["maxOutputTokens"]
            .as_u64()
            .unwrap_or(0);
        seen_srv.lock().expect("lock").push(max_tok);
        if max_tok > 8_192 {
            Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(Full::new(Bytes::from(
                    r#"{"error":{"message":"maxOutputTokens exceeds limit of 8192"}}"#,
                )))
                .expect("resp")
        } else {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(
                    "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                )))
                .expect("resp")
        }
    })
    .await;

    let client = GatewayClient::new(cfg(url, UsageProvenance::SimulatedMockServer))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let mut req = mk_req(&[]);
    req.model = "gemini-2.5-pro".to_string();
    req.max_output_tokens = None;
    let resp = client
        .send_gemini_stream_cancellable(&req, None, |_| {})
        .await
        .expect("gemini should clamp and recover");
    assert_eq!(resp.output_text, "ok");
    assert_eq!(*seen.lock().expect("lock"), vec![65_536, 8_192]);
    server.abort();
}

#[test]
fn context_window_limits_resolve_priority_and_families() {
    use crate::model_limits::{
        default_context_window_tokens_for_model, lookup_probed_context_window,
        record_probed_context_window, resolve_context_window_tokens,
    };

    let cases = [
        ("models/gemini-2.5-pro", Some(1_048_576)),
        ("gemini-1.5-pro-002", Some(2_097_152)),
        ("us.anthropic.claude-sonnet-4-5", Some(200_000)),
        ("claude-3-7-sonnet-20250219", Some(200_000)),
        ("openai/gpt-5.4", Some(400_000)),
        ("gpt-4.1-mini", Some(1_047_576)),
        ("o3-mini", Some(200_000)),
        ("gpt-4o", Some(128_000)),
        ("gpt-4-32k", Some(32_768)),
        ("gpt-4", Some(8_192)),
        ("gpt-3.5-turbo", Some(16_385)),
        ("deepseek/deepseek-reasoner", Some(128_000)),
        ("qwen3-coder", Some(131_072)),
        ("qwen-max", Some(32_768)),
        ("glm-4.7", Some(200_000)),
        ("glm-4.5", Some(128_000)),
        ("kimi-k2.5", Some(262_144)),
        ("kimi-k2", Some(131_072)),
        ("moonshot-v1-32k", Some(32_768)),
        ("grok-4", Some(256_000)),
        ("minimax-m2", Some(204_800)),
        ("minimax-m1", Some(1_000_000)),
        ("llama-4-scout", Some(1_048_576)),
        ("llama-3.3-70b", Some(131_072)),
        ("codestral-latest", Some(128_000)),
        ("custom-unknown-model", None),
        ("axon-default", None),
        ("default", None),
        ("unconfigured", None),
        ("local-model", None),
        ("", None),
    ];
    for (model, expected) in cases {
        assert_eq!(
            default_context_window_tokens_for_model(model),
            expected,
            "model={model}"
        );
    }

    let endpoint = "https://ctx-probe-test.invalid/v1";
    record_probed_context_window(endpoint, "custom-ctx-model", 512);
    assert_eq!(
        lookup_probed_context_window(endpoint, "custom-ctx-model"),
        None
    );

    record_probed_context_window(endpoint, "custom-ctx-model", 262_144);
    assert_eq!(
        lookup_probed_context_window(endpoint, "custom-ctx-model"),
        Some(262_144)
    );
    // Priority: explicit > probed > family default > fallback
    assert_eq!(
        resolve_context_window_tokens(Some(endpoint), "custom-ctx-model", Some(271_360), 128_000),
        271_360
    );
    assert_eq!(
        resolve_context_window_tokens(Some(endpoint), "custom-ctx-model", None, 128_000),
        262_144
    );
    assert_eq!(
        resolve_context_window_tokens(Some(endpoint), "o3-mini", None, 128_000),
        200_000
    );
    assert_eq!(
        resolve_context_window_tokens(Some(endpoint), "totally-unknown-x", None, 128_000),
        128_000
    );
}
