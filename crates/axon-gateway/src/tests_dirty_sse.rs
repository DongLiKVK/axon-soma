use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axon_protocol::{
    CanonicalSegment, GatewayRequest, PromptPlan, ProtocolError, ProtocolVersion, SegmentKind,
    SessionMode, ToolAccessMode, ToolSchema, TrustTier, UsageProvenance, sha256_hex,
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
use uuid::Uuid;

use crate::hardening::{merge_stream_tool_name, sanitize_tool_name};
use crate::{
    GatewayClient, GatewayConfig, GatewayError, OpenAiStreamDelta, ProviderAuth, RetryPolicy,
    SseDecoder, SseEvent,
};

fn dirty_cfg(endpoint_url: String) -> GatewayConfig {
    GatewayConfig {
        provider_id: "dirty-relay".to_string(),
        endpoint_url,
        default_model: "dirty-model".to_string(),
        auth: ProviderAuth::Bearer("dirty-test-token".to_string()),
        timeout_ms: 2_000,
        expected_provenance: UsageProvenance::SimulatedMockServer,
    }
}

fn fast_retry(max_retries: usize) -> RetryPolicy {
    RetryPolicy {
        max_retries,
        initial_backoff_ms: 2,
        max_backoff_ms: 15,
        jitter_ms: 0,
    }
}

fn dirty_req(tools: &[(&str, ToolAccessMode)]) -> GatewayRequest {
    let seg = CanonicalSegment::new(
        "sys-dirty",
        SegmentKind::System,
        TrustTier::User,
        true,
        "You are a concise assistant.",
        vec![],
    );
    let digest = sha256_hex(seg.content.as_bytes());
    let active_tools = tools
        .iter()
        .map(|(name, mode)| ToolSchema {
            name: (*name).to_string(),
            description: "tool".to_string(),
            access_mode: *mode,
            input_schema: json!({"type": "object"}),
            idempotent: *mode == ToolAccessMode::ReadOnly,
        })
        .collect();
    GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: Uuid::new_v4(),
        model: "dirty-model".to_string(),
        plan: PromptPlan {
            plan_id: Uuid::new_v4(),
            session_id: "sess-dirty".to_string(),
            session_mode: SessionMode::ColdStart,
            model_id: "dirty-model".to_string(),
            provider_id: "dirty-relay".to_string(),
            stable_prefix_segments: vec![seg],
            dynamic_suffix_segments: vec![],
            active_tools,
            prefix_bytes: 28,
            prefix_sha256: digest.clone(),
            plan_fingerprint: digest,
            compile_duration_us: 1,
            reused_from_plan_id: None,
        },
        stream: true,
        max_output_tokens: Some(256),
        temperature: Some(0.0),
        reasoning_effort: None,
        thinking_budget_tokens: None,
    }
}

async fn spawn_mock<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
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

async fn spawn_drip_sse(body: Vec<u8>, chunk_size: usize) -> (String, tokio::task::JoinHandle<()>) {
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

// ---------------------------------------------------------------------------
// 1. Unit tests for DSML / whitespace / control-char sanitization & merging
// ---------------------------------------------------------------------------

#[test]
fn sanitize_tool_name_strips_dsml_whitespace_and_control_chars() {
    let cases = [
        ("run_command", "run_command"),
        ("  read_file \r\n\t ", "read_file"),
        ("run\x00_command\x07\x1b", "run_command"),
        ("\u{200B}grep_search\u{FEFF}", "grep_search"),
        (
            "<｜DSML｜function_calls>run_command</｜DSML｜function_calls>",
            "run_command",
        ),
        (
            "<|DSML|function_call>read_file</|DSML|function_call>",
            "read_file",
        ),
        ("run_command<｜DSML｜function_calls>", "run_command"),
        ("run_command<|DSML|parameter name=\"cmd\">", "run_command"),
        ("run_command<｜DSML｜unclosed", "run_command"),
        ("<｜DSML｜invoke name=\"run_command\">", "run_command"),
        ("<|DSML|invoke name='read_file'>", "read_file"),
        (
            "<｜DSML｜function_calls>\n<｜DSML｜invoke name=\"grep_search\">\n</｜DSML｜invoke>",
            "grep_search",
        ),
        ("<｜DSML｜invoke name=\"read_file\x00\"", "read_file"),
        ("<｜dsml｜invoke NAME=\"list_files\">", "list_files"),
        ("<｜DSML｜function_calls>", ""),
        ("<|DSML|", ""),
        ("  \t\r\n\x00\u{200B}  ", ""),
    ];
    for (raw, expected) in cases {
        assert_eq!(sanitize_tool_name(raw), expected, "raw={raw:?}");
    }
}

#[test]
fn merge_stream_tool_name_handles_repeats_prefixes_cumulative_and_fragmented_dsml() {
    // Repeated full name with dirty spacing/control chars/DSML.
    let mut name = String::new();
    for chunk in [
        " run_command ",
        "run_command",
        "run_command\x00",
        "run_comm",
        "<｜DSML｜invoke name=\"run_command\">",
    ] {
        merge_stream_tool_name(&mut name, chunk);
    }
    assert_eq!(sanitize_tool_name(&name), "run_command");

    // Incremental chunks.
    let mut inc = String::new();
    merge_stream_tool_name(&mut inc, "read");
    merge_stream_tool_name(&mut inc, "_file");
    assert_eq!(sanitize_tool_name(&inc), "read_file");

    // Cumulative chunks.
    let mut cum = String::new();
    merge_stream_tool_name(&mut cum, "list");
    merge_stream_tool_name(&mut cum, "list_");
    merge_stream_tool_name(&mut cum, "list_files");
    assert_eq!(sanitize_tool_name(&cum), "list_files");

    // Whitespace-only opener followed by valid name.
    let mut ws = String::new();
    merge_stream_tool_name(&mut ws, "   \t");
    merge_stream_tool_name(&mut ws, "run_command");
    assert_eq!(sanitize_tool_name(&ws), "run_command");

    // DSML tag split across chunks.
    let mut dsml = String::new();
    merge_stream_tool_name(&mut dsml, "<｜DSML｜");
    merge_stream_tool_name(&mut dsml, "invoke name=\"read_file\">");
    merge_stream_tool_name(&mut dsml, "read_file");
    assert_eq!(sanitize_tool_name(&dsml), "read_file");

    // Tool name followed by split DSML tail.
    let mut tail = String::new();
    merge_stream_tool_name(&mut tail, "run_command<｜DSML｜");
    merge_stream_tool_name(&mut tail, "function_calls>");
    assert_eq!(sanitize_tool_name(&tail), "run_command");

    // Trailing spaces / repeats on single-letter suffixes must still compose valid names.
    let mut lss = String::new();
    merge_stream_tool_name(&mut lss, "ls");
    merge_stream_tool_name(&mut lss, "s");
    assert_eq!(sanitize_tool_name(&lss), "lss");
}

#[test]
fn sse_decoder_splits_every_chinese_byte_and_handles_no_space_after_colon() {
    let raw = concat!(
        "\u{FEFF}:心率\r\n",
        "event:delta\r\n",
        "data:{\"text\":\"中文测试：你好世界🚀\"}\r\n",
        "data:{\"tail\":\"结束\"}\n",
        "\r\n",
        "data:最后一条中文数据"
    )
    .as_bytes();
    let mut dec = SseDecoder::new();
    let mut events = Vec::new();
    for b in raw {
        events.extend(dec.feed(&[*b]).expect("single-byte feed"));
    }
    if let Some(last) = dec.finish().expect("finish") {
        events.push(last);
    }
    assert_eq!(
        events,
        vec![
            SseEvent {
                event: Some("delta".to_string()),
                data: "{\"text\":\"中文测试：你好世界🚀\"}\n{\"tail\":\"结束\"}".to_string(),
            },
            SseEvent {
                event: None,
                data: "最后一条中文数据".to_string(),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// 2. OpenAI Chat dirty SSE replay
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_chat_dirty_tool_names_repeats_dsml_and_missing_index() {
    let sse = concat!(
        // Repeated full name with whitespace/control chars + shorter prefix re-sent.
        "data: {\"model\":\"ds-relay\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_rep\",\"function\":{\"name\":\" run_command \",\"arguments\":\"{\\\"cmd\\\":\"}}]}}]}\n\n",
        "data: {\"model\":\"ds-relay\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"run_command\",\"arguments\":\"\\\"ls\\\"\"}}]}}]}\n\n",
        "data: {\"model\":\"ds-relay\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"run_comm\",\"arguments\":\"}\"}}]}}]}\n\n",
        // Incremental + DSML-polluted name matching a ReadOnly active tool.
        "data: {\"model\":\"ds-relay\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"c_dsml\",\"function\":{\"name\":\"<｜DSML｜function_calls>read_file</｜DSML｜function_calls>\\r\\n\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
        // Cumulative name + repeat with DSML invoke wrapper.
        "data: {\"model\":\"ds-relay\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"c_cum\",\"function\":{\"name\":\"list\",\"arguments\":\"{\"}}]}}]}\n\n",
        "data: {\"model\":\"ds-relay\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"function\":{\"name\":\"list_files\",\"arguments\":\"\"}}]}}]}\n\n",
        "data: {\"model\":\"ds-relay\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"function\":{\"name\":\"<|DSML|invoke name=\\\"list_files\\\">\",\"arguments\":\"}\"}}]}}]}\n\n",
        // Two tool calls omitting `index` distinguished by distinct `id`.
        "data: {\"model\":\"ds-relay\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c_noid_a\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"p\\\":\"}}]}}]}\n\n",
        "data: {\"model\":\"ds-relay\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"\\\"x\\\"}\"}}]}}]}\n\n",
        "data: {\"model\":\"ds-relay\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c_noid_b\",\"function\":{\"name\":\"run_command\",\"arguments\":\"{\\\"p\\\":\\\"y\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (url, server) = spawn_mock(move |_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(sse)))
            .expect("resp")
    })
    .await;

    let client = GatewayClient::new(dirty_cfg(url))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let req = dirty_req(&[
        ("read_file", ToolAccessMode::ReadOnly),
        ("list_files", ToolAccessMode::ReadOnly),
        ("run_command", ToolAccessMode::Mutating),
    ]);
    let resp = client
        .send_openai_chat_stream_cancellable(&req, None, |_| {})
        .await
        .expect("dirty openai chat ok");

    assert_eq!(resp.tool_calls.len(), 5);
    assert_eq!(resp.tool_calls[0].tool_name, "run_command");
    assert_eq!(resp.tool_calls[0].access_mode, ToolAccessMode::Mutating);
    assert_eq!(resp.tool_calls[0].arguments["cmd"], "ls");
    assert_eq!(resp.tool_calls[1].tool_name, "read_file");
    assert_eq!(resp.tool_calls[1].access_mode, ToolAccessMode::ReadOnly);
    assert_eq!(resp.tool_calls[2].tool_name, "list_files");
    assert_eq!(resp.tool_calls[2].access_mode, ToolAccessMode::ReadOnly);
    assert_eq!(resp.tool_calls[3].call_id, "c_noid_a");
    assert_eq!(resp.tool_calls[3].arguments["p"], "x");
    assert_eq!(resp.tool_calls[4].call_id, "c_noid_b");
    assert_eq!(resp.tool_calls[4].arguments["p"], "y");
    server.abort();
}

#[tokio::test]
async fn openai_chat_dsml_only_and_legacy_wrapped_names_fail_safely() {
    for (sse, expect_legacy) in [
        (
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"<｜DSML｜function_calls>\",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
            false,
        ),
        (
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c2\",\"function\":{\"name\":\"  <|DSML|invoke name=\\\"FastCtx\\\">  \",\"arguments\":\"{}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
            true,
        ),
    ] {
        let body = sse.to_string();
        let (url, srv) = spawn_mock(move |_| {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(body.clone())))
                .expect("resp")
        })
        .await;
        let client = GatewayClient::new(dirty_cfg(url))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
        let err = client
            .send_openai_chat_stream_cancellable(&dirty_req(&[]), None, |_| {})
            .await
            .expect_err("must reject unsafe tool name");
        if expect_legacy {
            assert!(
                matches!(
                    err,
                    GatewayError::Protocol(ProtocolError::ForbiddenLegacyIdentifier { .. })
                ),
                "expected ForbiddenLegacyIdentifier, got {err:?}"
            );
        } else {
            assert!(
                matches!(err, GatewayError::Decode(_)),
                "expected Decode error, got {err:?}"
            );
        }
        srv.abort();
    }
}

#[tokio::test]
async fn openai_chat_empty_deltas_reasoning_fallback_and_empty_finish_reason_disconnect() {
    // Empty deltas + reasoning-only where `reasoning_content` is "" and `reasoning` holds text.
    let sse = concat!(
        "data: {\"model\":\"r1-relay\",\"choices\":[{\"delta\":{},\"finish_reason\":\"\"}]}\n\n",
        "data: {\"model\":\"r1-relay\",\"choices\":[{\"delta\":{\"content\":null,\"reasoning_content\":\"\",\"reasoning\":\"第一段思考\"}}]}\n\n",
        "data: {\"model\":\"r1-relay\",\"choices\":[{\"delta\":{\"reasoning_content\":\"第二段思考\"},\"finish_reason\":\"\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (url, srv) = spawn_drip_sse(sse.as_bytes().to_vec(), 1).await;
    let client = GatewayClient::new(dirty_cfg(url))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let mut events = Vec::new();
    let resp = client
        .send_openai_chat_stream_cancellable(&dirty_req(&[]), None, |ev| match ev {
            OpenAiStreamDelta::Text(t) => events.push(("t", t.to_string())),
            OpenAiStreamDelta::Reasoning(r) => events.push(("r", r.to_string())),
        })
        .await
        .expect("reasoning-only stream ok");
    assert_eq!(resp.output_text, "");
    assert_eq!(
        resp.reasoning_content.as_deref(),
        Some("第一段思考第二段思考")
    );
    assert_eq!(resp.finish_reason, None);
    assert_eq!(
        events,
        vec![
            ("r", "第一段思考".to_string()),
            ("r", "第二段思考".to_string()),
        ]
    );
    srv.abort();

    // Intermediate `finish_reason: ""` MUST NOT mask a premature disconnect without [DONE].
    let truncated_sse = "data: {\"model\":\"r1-relay\",\"choices\":[{\"delta\":{\"content\":\"半截输出\"},\"finish_reason\":\"\"}]}\n\n";
    let (bad_url, bad_srv) = spawn_mock(move |_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(truncated_sse)))
            .expect("resp")
    })
    .await;
    let bad_client = GatewayClient::new(dirty_cfg(bad_url))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let err = bad_client
        .send_openai_chat_stream_cancellable(&dirty_req(&[]), None, |_| {})
        .await
        .expect_err("empty finish_reason must not mask premature EOF");
    assert!(matches!(err, GatewayError::Transport(_)), "got {err:?}");
    bad_srv.abort();
}

#[tokio::test]
async fn openai_chat_tool_call_only_mid_stream_drop_retries_and_recovers() {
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
                let partial = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_drop\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"pa\"}}]}}]}\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                    partial.len(),
                    partial
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                drop(stream);
            } else {
                let full = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_ok\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"ok.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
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

    let client = GatewayClient::new(dirty_cfg(format!("http://{addr}")))
        .expect("client")
        .with_retry_policy(fast_retry(2));
    let resp = client
        .send_openai_chat_stream_cancellable(
            &dirty_req(&[("read_file", ToolAccessMode::ReadOnly)]),
            None,
            |_| {},
        )
        .await
        .expect("should retry when only tool_calls chunks were buffered");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].call_id, "c_ok");
    assert_eq!(resp.tool_calls[0].arguments["path"], "ok.rs");
    server.abort();
}

// ---------------------------------------------------------------------------
// 3. OpenAI Responses dirty SSE replay
// ---------------------------------------------------------------------------

#[tokio::test]
async fn openai_responses_sanitizes_dsml_and_dedupes_repeated_names() {
    let sse = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_r1\",\"name\":\" read_file \",\"arguments\":\"\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"name\":\"read_file\",\"delta\":\"{\\\"path\\\":\\\"中\"}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"文.rs\\\"}\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_r1\",\"name\":\"<｜DSML｜function_calls>\",\"arguments\":\"{\\\"path\\\":\\\"中文.rs\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n"
    );
    let (url, srv) = spawn_drip_sse(sse.as_bytes().to_vec(), 2).await;
    let client = GatewayClient::new(dirty_cfg(url))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let resp = client
        .send_openai_responses_stream_cancellable(
            &dirty_req(&[("read_file", ToolAccessMode::ReadOnly)]),
            None,
            |_| {},
        )
        .await
        .expect("dirty responses ok");
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].tool_name, "read_file");
    assert_eq!(resp.tool_calls[0].access_mode, ToolAccessMode::ReadOnly);
    assert_eq!(resp.tool_calls[0].arguments["path"], "中文.rs");
    srv.abort();
}

// ---------------------------------------------------------------------------
// 4. Anthropic dirty SSE replay
// ---------------------------------------------------------------------------

#[tokio::test]
async fn anthropic_dirty_thinking_dsml_tool_name_empty_stop_reason_and_429_retry() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-relay\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"思考中…\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t_dirty\",\"name\":\" <｜DSML｜invoke name=\\\"read_file\\\">\\n\",\"input\":{}}}\n\n",
        // Duplicate content_block_start with repeated full name + whitespace must NOT double.
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t_dirty\",\"name\":\"read_file \",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"说明.md\\\"}\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
        // Trailing empty stop_reason must NOT erase real stop_reason.
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"\"}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let (url, srv) = spawn_mock(move |_| {
        if hits_srv.fetch_add(1, Ordering::SeqCst) == 0 {
            Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header(http::header::RETRY_AFTER, "0")
                .body(Full::new(Bytes::from("slow down")))
                .expect("429")
        } else {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(sse)))
                .expect("ok")
        }
    })
    .await;

    let client = GatewayClient::new(dirty_cfg(url))
        .expect("client")
        .with_retry_policy(fast_retry(2));
    let resp = client
        .send_anthropic_messages_stream_cancellable(
            &dirty_req(&[("read_file", ToolAccessMode::ReadOnly)]),
            None,
            |_| {},
        )
        .await
        .expect("anthropic dirty ok");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(resp.reasoning_content.as_deref(), Some("思考中…"));
    assert_eq!(resp.finish_reason.as_deref(), Some("tool_use"));
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].tool_name, "read_file");
    assert_eq!(resp.tool_calls[0].access_mode, ToolAccessMode::ReadOnly);
    assert_eq!(resp.tool_calls[0].arguments["path"], "说明.md");
    srv.abort();

    // DSML-only Anthropic tool_use name fails safely with Decode error.
    let bad_sse = concat!(
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t_bad\",\"name\":\"<|DSML|function_calls>\",\"input\":{}}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let (bad_url, bad_srv) = spawn_mock(move |_| {
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(bad_sse)))
            .expect("ok")
    })
    .await;
    let bad_client = GatewayClient::new(dirty_cfg(bad_url))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let err = bad_client
        .send_anthropic_messages_stream_cancellable(&dirty_req(&[]), None, |_| {})
        .await
        .expect_err("dsml-only name must fail");
    assert!(matches!(err, GatewayError::Decode(_)), "got {err:?}");
    bad_srv.abort();
}

// ---------------------------------------------------------------------------
// 5. Gemini dirty SSE replay
// ---------------------------------------------------------------------------

#[tokio::test]
async fn gemini_dirty_dsml_tool_name_thought_only_utf8_and_503_retry() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let sse = concat!(
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\",\"thought\":true}]}}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"深度推理：先检查文件\",\"thought\":true}]}}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"  read_file<｜DSML｜parameter name=\\\"p\\\">\\r\\n\",\"args\":{\"path\":\"文档.txt\"}}}]},\"finishReason\":\"STOP\"}]}\n\n"
    );
    let (url, srv) = spawn_mock(move |_| {
        if hits_srv.fetch_add(1, Ordering::SeqCst) == 0 {
            Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(http::header::RETRY_AFTER, "0")
                .body(Full::new(Bytes::from("busy")))
                .expect("503")
        } else {
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(sse)))
                .expect("ok")
        }
    })
    .await;

    let client = GatewayClient::new(dirty_cfg(url))
        .expect("client")
        .with_retry_policy(fast_retry(2));
    let resp = client
        .send_gemini_stream_cancellable(
            &dirty_req(&[("read_file", ToolAccessMode::ReadOnly)]),
            None,
            |_| {},
        )
        .await
        .expect("gemini dirty ok");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        resp.reasoning_content.as_deref(),
        Some("深度推理：先检查文件")
    );
    assert_eq!(resp.output_text, "");
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].tool_name, "read_file");
    assert_eq!(resp.tool_calls[0].access_mode, ToolAccessMode::ReadOnly);
    assert_eq!(resp.tool_calls[0].arguments["path"], "文档.txt");
    srv.abort();

    // DSML-only Gemini tool name fails safely with Decode error; split UTF-8 unclosed JSON args also fail.
    for bad_sse in [
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"<｜DSML｜function_calls>\",\"args\":{}}}]}}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read_file\",\"args\":\"{\\\"path\\\":\\\"中文\"}}]}}]}\n\n",
    ] {
        let body = bad_sse.to_string();
        let (bad_url, bad_srv) = spawn_drip_sse(body.into_bytes(), 1).await;
        let bad_client = GatewayClient::new(dirty_cfg(bad_url))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
        let err = bad_client
            .send_gemini_stream_cancellable(&dirty_req(&[]), None, |_| {})
            .await
            .expect_err("must reject dirty bad gemini call");
        assert!(matches!(err, GatewayError::Decode(_)), "got {err:?}");
        bad_srv.abort();
    }
}

#[tokio::test]
async fn gemini_function_call_mid_stream_drop_retries_and_recovers() {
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
                let partial = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"g1\",\"name\":\"read_file\",\"args\":{\"path\":\"a\"}}}]}}]}\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                    partial.len(),
                    partial
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                drop(stream);
            } else {
                let full = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"g2\",\"name\":\"read_file\",\"args\":{\"path\":\"b\"}}}]},\"finishReason\":\"STOP\"}]}\n\n";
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

    let client = GatewayClient::new(dirty_cfg(format!("http://{addr}")))
        .expect("client")
        .with_retry_policy(fast_retry(2));
    let resp = client
        .send_gemini_stream_cancellable(
            &dirty_req(&[("read_file", ToolAccessMode::ReadOnly)]),
            None,
            |_| {},
        )
        .await
        .expect("gemini should retry when only functionCall arrived before drop");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].call_id, "g2");
    server.abort();
}
