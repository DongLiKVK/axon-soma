use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axon_budget::{BudgetLedger, BudgetLimits};
use axon_observability::{MemoryTraceSink, TraceEventKind, TraceSink};
use axon_protocol::{
    AttachmentRef, CanonicalSegment, GatewayRequest, GatewayResponse, GatewayStreamEvent,
    GatewayStreamPayload, ProbeObservation, PromptPlan, ProtocolError, ProtocolVersion,
    ProviderCapabilities, ProviderUsageReceipt, SegmentKind, SessionMode, ToolAccessMode,
    ToolCallMeta, ToolCallRequest, ToolSchema, TrustTier, UsageProvenance, base64_encode,
    sha256_hex,
};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

use crate::{
    CancelToken, GatewayClient, GatewayConfig, GatewayError, OpenAiStreamDelta, ProviderAuth,
    RetryPolicy, SseDecoder, SseEvent, build_rustls_client_config, parse_retry_after,
};

async fn spawn_mock_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(Request<Incoming>) -> Response<Full<Bytes>> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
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

fn sample_config(endpoint_url: String, expected_provenance: UsageProvenance) -> GatewayConfig {
    GatewayConfig {
        provider_id: "test-provider".to_string(),
        endpoint_url,
        default_model: "model-alpha".to_string(),
        auth: ProviderAuth::Bearer("sample-redaction-check".to_string()),
        timeout_ms: 5_000,
        expected_provenance,
    }
}

fn sample_request(tool_names: &[&str]) -> GatewayRequest {
    let seg = CanonicalSegment::new(
        "sys-1",
        SegmentKind::System,
        TrustTier::User,
        true,
        "You are a concise assistant.",
        vec![],
    );
    let prefix_sha256 = sha256_hex(seg.content.as_bytes());
    let active_tools = tool_names
        .iter()
        .map(|name| ToolSchema {
            name: (*name).to_string(),
            description: "tool".to_string(),
            access_mode: ToolAccessMode::ReadOnly,
            input_schema: json!({"type": "object"}),
            idempotent: true,
        })
        .collect();

    GatewayRequest {
        protocol_version: ProtocolVersion::CURRENT,
        request_id: Uuid::new_v4(),
        model: "model-alpha".to_string(),
        plan: PromptPlan {
            plan_id: Uuid::new_v4(),
            session_id: "sess-1".to_string(),
            session_mode: SessionMode::ColdStart,
            model_id: "model-alpha".to_string(),
            provider_id: "test-provider".to_string(),
            stable_prefix_segments: vec![seg],
            dynamic_suffix_segments: vec![],
            active_tools,
            prefix_bytes: 28,
            prefix_sha256: prefix_sha256.clone(),
            plan_fingerprint: prefix_sha256,
            compile_duration_us: 12,
            reused_from_plan_id: None,
        },
        stream: false,
        max_output_tokens: Some(128),
        temperature: Some(0.0),
        reasoning_effort: None,
        thinking_budget_tokens: None,
    }
}

fn sample_usage(provenance: UsageProvenance) -> ProviderUsageReceipt {
    ProviderUsageReceipt {
        total_input_tokens: Some(120),
        cached_input_tokens: Some(80),
        uncached_input_tokens: Some(40),
        cache_creation_input_tokens: None,
        output_tokens: Some(25),
        provenance,
        raw_source: Some("mock-loopback".to_string()),
    }
}

#[test]
fn config_validation_rejects_empty_fields_zero_timeout_and_bad_scheme() {
    let base = sample_config(
        "https://api.example.test".to_string(),
        UsageProvenance::RealProviderReceipt,
    );
    assert!(base.validate().is_ok());

    let mut bad = base.clone();
    bad.provider_id = "   ".to_string();
    assert!(matches!(
        bad.validate(),
        Err(GatewayError::InvalidConfig(_))
    ));

    let mut bad = base.clone();
    bad.endpoint_url = String::new();
    assert!(matches!(
        bad.validate(),
        Err(GatewayError::InvalidConfig(_))
    ));

    let mut bad = base.clone();
    bad.default_model = "\t".to_string();
    assert!(matches!(
        bad.validate(),
        Err(GatewayError::InvalidConfig(_))
    ));

    let mut bad = base.clone();
    bad.timeout_ms = 0;
    assert!(matches!(
        bad.validate(),
        Err(GatewayError::InvalidConfig(_))
    ));

    let mut bad = base;
    bad.endpoint_url = "ftp://files.example.test/v1".to_string();
    assert!(matches!(
        bad.validate(),
        Err(GatewayError::InvalidConfig(_))
    ));
}

#[test]
fn provider_auth_bearer_redacts_secret_in_debug() {
    let auth = ProviderAuth::Bearer("sample-redaction-check".to_string());
    let rendered = format!("{auth:?}");
    assert!(!rendered.contains("sample-redaction-check"));
    assert_eq!(rendered, r#"Bearer("[REDACTED]")"#);
    assert_eq!(format!("{:?}", ProviderAuth::None), "None");
}

#[test]
fn sse_decoder_handles_split_utf8_crlf_comments_and_multiline_data() {
    let raw = concat!(
        ": heartbeat comment\r\n",
        "event: chunk\r\n",
        "data: 你好世界\r\n",
        "data: 第二行🚀\r\n",
        "\r\n",
        "data: trailing-frame"
    )
    .as_bytes();

    let mut decoder = SseDecoder::new();
    let mut events = Vec::new();
    // Feed 1 byte at a time to split every multi-byte UTF-8 char and \r\n pair.
    for byte in raw {
        events.extend(decoder.feed(&[*byte]).expect("feed single byte"));
    }
    if let Some(last) = decoder.finish().expect("finish decoder") {
        events.push(last);
    }

    assert_eq!(
        events,
        vec![
            SseEvent {
                event: Some("chunk".to_string()),
                data: "你好世界\n第二行🚀".to_string(),
            },
            SseEvent {
                event: None,
                data: "trailing-frame".to_string(),
            },
        ]
    );
}

#[test]
fn rustls_client_config_builds_offline_with_webpki_roots() {
    let cfg = build_rustls_client_config().expect("build rustls client config");
    assert!(!format!("{cfg:?}").is_empty());
}

#[tokio::test]
#[allow(deprecated)]
async fn send_request_roundtrip_negotiates_version_and_rejects_major_mismatch() {
    let req = sample_request(&["read_file"]);
    let req_id = req.request_id;

    let (base_url, server) = spawn_mock_server(move |http_req| {
        assert_eq!(http_req.uri().path(), "/v1/completions");
        assert_eq!(
            http_req
                .headers()
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer sample-redaction-check")
        );
        let payload = GatewayResponse {
            protocol_version: ProtocolVersion::new(1, 2, 0),
            request_id: req_id,
            model: "model-alpha".to_string(),
            output_text: "ok".to_string(),
            reasoning_content: None,
            tool_calls: vec![],
            usage: sample_usage(UsageProvenance::SimulatedMockServer),
            finish_reason: Some("stop".to_string()),
        };
        Response::builder()
            .status(StatusCode::OK)
            .header("x-axon-protocol-version", "1.2.0")
            .body(Full::new(Bytes::from(
                serde_json::to_vec(&payload).expect("json"),
            )))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let resp = client.send_request(&req).await.expect("roundtrip ok");
    assert_eq!(resp.output_text, "ok");
    assert_eq!(resp.usage.cache_creation_input_tokens, None);
    server.abort();

    let (bad_url, bad_server) = spawn_mock_server(move |_http_req| {
        let payload = GatewayResponse {
            protocol_version: ProtocolVersion::new(2, 0, 0),
            request_id: req_id,
            model: "model-alpha".to_string(),
            output_text: "incompatible".to_string(),
            reasoning_content: None,
            tool_calls: vec![],
            usage: sample_usage(UsageProvenance::SimulatedMockServer),
            finish_reason: None,
        };
        Response::builder()
            .status(StatusCode::OK)
            .header("x-axon-protocol-version", "2.0.0")
            .body(Full::new(Bytes::from(
                serde_json::to_vec(&payload).expect("json"),
            )))
            .expect("response")
    })
    .await;

    let bad_client =
        GatewayClient::new(sample_config(bad_url, UsageProvenance::SimulatedMockServer))
            .expect("client");
    let err = bad_client
        .send_request(&req)
        .await
        .expect_err("must reject major mismatch");
    assert!(matches!(
        err,
        GatewayError::Protocol(ProtocolError::IncompatibleMajorVersion { .. })
    ));
    bad_server.abort();
}

#[tokio::test]
#[allow(deprecated)]
async fn send_stream_decodes_text_tool_usage_and_completed_events() {
    let mut req = sample_request(&["read_file"]);
    req.stream = true;
    let req_id = req.request_id;

    let events = vec![
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 0,
            payload: GatewayStreamPayload::TextDelta {
                delta: "hello ".to_string(),
            },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 1,
            payload: GatewayStreamPayload::ToolCallReady {
                request: ToolCallRequest {
                    call_id: "c1".to_string(),
                    tool_name: "read_file".to_string(),
                    arguments: json!({"path": "Cargo.toml"}),
                    access_mode: ToolAccessMode::ReadOnly,
                    timeout_ms: None,
                },
            },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 2,
            payload: GatewayStreamPayload::Usage {
                receipt: sample_usage(UsageProvenance::SimulatedMockServer),
            },
        },
        GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 3,
            payload: GatewayStreamPayload::Completed {
                finish_reason: Some("stop".to_string()),
            },
        },
    ];

    let mut sse_body = String::new();
    for ev in &events {
        sse_body.push_str("data: ");
        sse_body.push_str(&serde_json::to_string(ev).expect("serialize event"));
        sse_body.push_str("\r\n\r\n");
    }

    let (base_url, server) = spawn_mock_server(move |http_req| {
        assert_eq!(http_req.uri().path(), "/v1/stream");
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .header("x-axon-protocol-version", "1.0.0")
            .body(Full::new(Bytes::from(sse_body.clone())))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let decoded = client.send_stream(&req).await.expect("stream decode");
    assert_eq!(decoded, events);
    server.abort();
}

#[tokio::test]
#[allow(deprecated)]
async fn probe_capabilities_preserves_unknown_none_vs_verified_false() {
    let expected = ProviderCapabilities {
        supports_prefix_cache: Some(true),
        cache_ttl_secs: Some(300),
        min_cacheable_prefix_tokens: Some(1024),
        requires_request_affinity: None,
        supports_cached_usage_receipt: Some(false),
        invalidates_on_model_switch: Some(true),
        probe_evidence: vec![
            ProbeObservation::bool_probe(
                "supports_prefix_cache",
                true,
                UsageProvenance::SimulatedMockServer,
            ),
            ProbeObservation::unknown(
                "requires_request_affinity",
                UsageProvenance::EstimatedUnavailable,
            ),
            ProbeObservation::bool_probe(
                "supports_cached_usage_receipt",
                false,
                UsageProvenance::SimulatedMockServer,
            ),
        ],
    };
    let expected_json = serde_json::to_vec(&expected).expect("serialize caps");

    let (base_url, server) = spawn_mock_server(move |http_req| {
        assert_eq!(http_req.uri().path(), "/v1/capabilities");
        assert_eq!(http_req.uri().query(), Some("model=model%2Fbeta+v1"));
        Response::builder()
            .status(StatusCode::OK)
            .header("x-axon-protocol-version", "1.0.0")
            .body(Full::new(Bytes::from(expected_json.clone())))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let caps = client
        .probe_capabilities("model/beta v1")
        .await
        .expect("probe ok");
    assert_eq!(caps, expected);
    assert_eq!(caps.requires_request_affinity, None);
    assert_eq!(caps.supports_cached_usage_receipt, Some(false));
    assert_eq!(caps.cache_ttl_secs, Some(300));
    server.abort();
}

#[tokio::test]
#[allow(deprecated)]
async fn send_request_tracked_isolates_simulated_receipts_and_blocks_legacy_tool_pre_io() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    let (base_url, server) = spawn_mock_server(move |_http_req| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        let payload = GatewayResponse {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: Uuid::new_v4(),
            model: "model-alpha".to_string(),
            output_text: "tracked".to_string(),
            reasoning_content: None,
            tool_calls: vec![],
            usage: sample_usage(UsageProvenance::SimulatedMockServer),
            finish_reason: Some("stop".to_string()),
        };
        Response::builder()
            .status(StatusCode::OK)
            .header("x-axon-protocol-version", "1.0.0")
            .body(Full::new(Bytes::from(
                serde_json::to_vec(&payload).expect("json"),
            )))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let mut ledger = BudgetLedger::new(BudgetLimits::default()).expect("ledger");
    let mut sink = MemoryTraceSink::new("sess-tracked").expect("sink");

    // 1. Forbidden legacy tool rejected BEFORE any HTTP I/O (server hits == 0).
    let legacy_req = sample_request(&["FastCtx"]);
    let err = client
        .send_request_tracked(&legacy_req, Some(&mut ledger), Some(&mut sink), 1000)
        .await
        .expect_err("must reject FastCtx");
    assert!(matches!(
        err,
        GatewayError::Protocol(ProtocolError::ForbiddenLegacyIdentifier { .. })
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 2. Valid tracked request records simulated receipt without touching real_billed.
    let ok_req = sample_request(&["read_file"]);
    let resp = client
        .send_request_tracked(&ok_req, Some(&mut ledger), Some(&mut sink), 2000)
        .await
        .expect("tracked request ok");
    assert_eq!(resp.output_text, "tracked");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(ledger.real_billed().receipt_count, 0);
    assert_eq!(
        ledger
            .bucket(UsageProvenance::SimulatedMockServer)
            .receipt_count,
        1
    );

    let audit = sink.export_rollout_audit().expect("export audit");
    assert_eq!(audit.provenance_audit.real_provider.receipt_count, 0);
    assert_eq!(audit.provenance_audit.simulated_mock.receipt_count, 1);
    assert!(
        sink.records()
            .iter()
            .any(|r| matches!(r.event, TraceEventKind::UsageObserved { .. }))
    );
    server.abort();
}

#[tokio::test]
async fn openai_chat_stream_emits_incremental_deltas_and_cached_usage() {
    let (base_url, server) = spawn_mock_server(move |req| {
        assert_eq!(req.uri().path(), "/v1/chat/completions");
        let sse = concat!(
            "data: {\"model\":\"gpt-test\",\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
            "data: {\"model\":\"gpt-test\",\"choices\":[{\"delta\":{\"content\":\"Axon!\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"model\":\"gpt-test\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":12,\"prompt_tokens_details\":{\"cached_tokens\":64}}}\n\n",
            "data: [DONE]\n\n"
        );
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(sse)))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let req = sample_request(&[]);
    let mut deltas = Vec::new();
    let resp = client
        .send_openai_chat_stream(&req, |d| deltas.push(d.to_string()))
        .await
        .expect("openai stream ok");

    assert_eq!(deltas, vec!["Hello ", "Axon!"]);
    assert_eq!(resp.output_text, "Hello Axon!");
    assert_eq!(resp.model, "gpt-test");
    assert_eq!(resp.finish_reason.as_deref(), Some("stop"));
    assert_eq!(resp.usage.total_input_tokens, Some(100));
    assert_eq!(resp.usage.cached_input_tokens, Some(64));
    assert_eq!(resp.usage.uncached_input_tokens, Some(36));
    assert_eq!(resp.usage.output_tokens, Some(12));
    assert_eq!(resp.usage.provenance, UsageProvenance::SimulatedMockServer);
    server.abort();
}

#[tokio::test]
#[allow(deprecated)]
async fn axon_stream_with_callback_invokes_delta_handler_and_checks_provenance() {
    let (base_url, server) = spawn_mock_server(move |req| {
        assert_eq!(req.uri().path(), "/v1/stream");
        let req_id = Uuid::new_v4();
        let ev1 = GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 0,
            payload: GatewayStreamPayload::TextDelta {
                delta: "foo ".to_string(),
            },
        };
        let ev2 = GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 1,
            payload: GatewayStreamPayload::TextDelta {
                delta: "bar".to_string(),
            },
        };
        let ev3 = GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 2,
            payload: GatewayStreamPayload::Usage {
                receipt: sample_usage(UsageProvenance::SimulatedMockServer),
            },
        };
        let ev4 = GatewayStreamEvent {
            protocol_version: ProtocolVersion::CURRENT,
            request_id: req_id,
            sequence: 3,
            payload: GatewayStreamPayload::Completed {
                finish_reason: Some("stop".to_string()),
            },
        };
        let mut body = String::new();
        for ev in [ev1, ev2, ev3, ev4] {
            body.push_str("data: ");
            body.push_str(&serde_json::to_string(&ev).expect("json"));
            body.push_str("\n\n");
        }
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .header("x-axon-protocol-version", "1.0.0")
            .body(Full::new(Bytes::from(body)))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let req = sample_request(&[]);
    let mut deltas = Vec::new();
    let resp = client
        .send_stream_with_callback(&req, |d| deltas.push(d.to_string()))
        .await
        .expect("stream callback ok");

    assert_eq!(deltas, vec!["foo ", "bar"]);
    assert_eq!(resp.output_text, "foo bar");
    assert_eq!(resp.usage.total_input_tokens, Some(120));
    assert_eq!(resp.finish_reason.as_deref(), Some("stop"));
    server.abort();
}

#[tokio::test]
async fn openai_chat_stream_assembles_fragmented_tool_calls_and_preserves_access_mode() {
    let (base_url, server) = spawn_mock_server(move |_req| {
        let sse = concat!(
            "data: {\"model\":\"gpt-tc\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_abc\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\",\"}}]}}]}\n\n",
            "data: {\"model\":\"gpt-tc\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"content\\\":\\\"hi\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(sse)))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let mut req = sample_request(&[]);
    req.plan.active_tools.push(ToolSchema {
        name: "write_file".to_string(),
        description: "write file".to_string(),
        access_mode: ToolAccessMode::Mutating,
        input_schema: json!({"type": "object"}),
        idempotent: false,
    });

    let resp = client
        .send_openai_chat_stream(&req, |_| {})
        .await
        .expect("stream ok");
    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].call_id, "call_abc");
    assert_eq!(resp.tool_calls[0].tool_name, "write_file");
    assert_eq!(resp.tool_calls[0].access_mode, ToolAccessMode::Mutating);
    assert_eq!(resp.tool_calls[0].arguments["path"], "a.txt");
    assert_eq!(resp.tool_calls[0].arguments["content"], "hi");
    server.abort();
}

#[tokio::test]
async fn openai_chat_stream_dedupes_repeated_and_cumulative_tool_names() {
    let (base_url, server) = spawn_mock_server(move |_req| {
        let sse = concat!(
            "data: {\"model\":\"gpt-tc\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_dup\",\"function\":{\"name\":\"run_command\",\"arguments\":\"{\\\"cmd\\\":\"}}]}}]}\n\n",
            "data: {\"model\":\"gpt-tc\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"run_command\",\"arguments\":\"\\\"ls\\\"}\"}}]}}]}\n\n",
            "data: {\"model\":\"gpt-tc\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_split\",\"function\":{\"name\":\"read\",\"arguments\":\"{\"}}]}}]}\n\n",
            "data: {\"model\":\"gpt-tc\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"name\":\"_file\",\"arguments\":\"\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
            "data: {\"model\":\"gpt-tc\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"call_cum\",\"function\":{\"name\":\"list\",\"arguments\":\"{\"}}]}}]}\n\n",
            "data: {\"model\":\"gpt-tc\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"function\":{\"name\":\"list_files\",\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(sse)))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let req = sample_request(&[]);
    let resp = client
        .send_openai_chat_stream(&req, |_| {})
        .await
        .expect("stream ok");
    assert_eq!(resp.tool_calls.len(), 3);
    assert_eq!(resp.tool_calls[0].tool_name, "run_command");
    assert_eq!(resp.tool_calls[1].tool_name, "read_file");
    assert_eq!(resp.tool_calls[2].tool_name, "list_files");
    server.abort();
}

#[tokio::test]
async fn openai_messages_preserve_native_tool_calls_and_tool_role_pairing() {
    let captured: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let captured_srv = Arc::clone(&captured);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: Request<Incoming>| {
                let cap = Arc::clone(&captured_srv);
                async move {
                    let bytes = req
                        .into_body()
                        .collect()
                        .await
                        .expect("collect body")
                        .to_bytes();
                    let parsed: Value = serde_json::from_slice(&bytes).expect("parse request json");
                    *cap.lock().await = Some(parsed);
                    let sse = concat!(
                        "data: {\"model\":\"gpt-wire\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .expect("response"),
                    )
                }
            });
            let _ = http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    let mut req = sample_request(&["read_file"]);
    let mut assistant_seg = CanonicalSegment::new(
        "asst-1",
        SegmentKind::AssistantMessage,
        TrustTier::Agent,
        false,
        "",
        vec![],
    );
    assistant_seg.tool_calls = vec![
        ToolCallMeta {
            call_id: "call_paired".to_string(),
            tool_name: "read_file".to_string(),
            arguments_json: r#"{"path":"Cargo.toml"}"#.to_string(),
        },
        ToolCallMeta {
            call_id: "call_dangling".to_string(),
            tool_name: "read_file".to_string(),
            arguments_json: r#"{"path":"aborted.rs"}"#.to_string(),
        },
    ];

    let mut tool_seg = CanonicalSegment::new(
        "tool-1",
        SegmentKind::ToolOutput,
        TrustTier::Tool,
        false,
        "[package]\nname = \"axon\"",
        vec![],
    );
    tool_seg.tool_call_id = Some("call_paired".to_string());
    tool_seg.tool_name = Some("read_file".to_string());

    let mut dangling_only_asst = CanonicalSegment::new(
        "asst-aborted",
        SegmentKind::AssistantMessage,
        TrustTier::Agent,
        false,
        "",
        vec![],
    );
    dangling_only_asst.tool_calls = vec![ToolCallMeta {
        call_id: "call_unanswered".to_string(),
        tool_name: "read_file".to_string(),
        arguments_json: r#"{"path":"never.rs"}"#.to_string(),
    }];

    let legacy_tool_seg = CanonicalSegment::new(
        "tool-legacy",
        SegmentKind::ToolOutput,
        TrustTier::Tool,
        false,
        "legacy output",
        vec![],
    );

    req.plan.dynamic_suffix_segments =
        vec![assistant_seg, tool_seg, dangling_only_asst, legacy_tool_seg];

    let client = GatewayClient::new(sample_config(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let resp = client
        .send_openai_chat_stream(&req, |_| {})
        .await
        .expect("wire test ok");
    assert_eq!(resp.output_text, "done");

    let payload = captured
        .lock()
        .await
        .clone()
        .expect("captured JSON payload");
    let messages = payload["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 4);

    assert_eq!(messages[0]["role"], "system");

    assert_eq!(messages[1]["role"], "assistant");
    assert!(messages[1].get("content").is_none());
    let tc_arr = messages[1]["tool_calls"]
        .as_array()
        .expect("assistant tool_calls");
    assert_eq!(tc_arr.len(), 1);
    assert_eq!(tc_arr[0]["id"], "call_paired");
    assert_eq!(tc_arr[0]["type"], "function");
    assert_eq!(tc_arr[0]["function"]["name"], "read_file");
    assert_eq!(
        tc_arr[0]["function"]["arguments"],
        r#"{"path":"Cargo.toml"}"#
    );

    assert_eq!(messages[2]["role"], "tool");
    assert_eq!(messages[2]["tool_call_id"], "call_paired");
    assert_eq!(messages[2]["name"], "read_file");
    assert_eq!(messages[2]["content"], "[package]\nname = \"axon\"");

    assert_eq!(messages[3]["role"], "user");
    assert_eq!(
        messages[3]["content"],
        "[ToolOutput|Tool|tool-legacy]\nlegacy output"
    );

    server.abort();
}

#[tokio::test]
async fn openai_chat_stream_parses_reasoning_content_and_emits_callback() {
    let (base_url, server) = spawn_mock_server(move |_req| {
        let sse = concat!(
            "data: {\"model\":\"deepseek-r1\",\"choices\":[{\"delta\":{\"reasoning_content\":\"Step 1. \"}}]}\n\n",
            "data: {\"model\":\"deepseek-r1\",\"choices\":[{\"delta\":{\"reasoning\":\"Step 2.\"}}]}\n\n",
            "data: {\"model\":\"deepseek-r1\",\"choices\":[{\"delta\":{\"content\":\"Answer.\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(sse)))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let req = sample_request(&[]);
    let mut reasoning_deltas = Vec::new();
    let mut text_deltas = Vec::new();

    let resp = client
        .send_openai_chat_stream_cancellable(&req, None, |ev| match ev {
            OpenAiStreamDelta::Reasoning(r) => reasoning_deltas.push(r.to_string()),
            OpenAiStreamDelta::Text(t) => text_deltas.push(t.to_string()),
        })
        .await
        .expect("reasoning stream ok");

    assert_eq!(reasoning_deltas, vec!["Step 1. ", "Step 2."]);
    assert_eq!(text_deltas, vec!["Answer."]);
    assert_eq!(resp.reasoning_content.as_deref(), Some("Step 1. Step 2."));
    assert_eq!(resp.output_text, "Answer.");
    assert_eq!(resp.finish_reason.as_deref(), Some("stop"));
    server.abort();
}

#[tokio::test]
async fn openai_chat_stream_cancels_mid_stream_via_cancel_token() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr: SocketAddr = listener.local_addr().expect("local addr");

    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf).await;
            let chunk = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Connection: close\r\n",
                "\r\n",
                "data: {\"model\":\"slow-model\",\"choices\":[{\"delta\":{\"content\":\"part1\"}}]}\n\n"
            );
            let _ = stream.write_all(chunk.as_bytes()).await;
            let _ = stream.flush().await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });

    let client = GatewayClient::new(sample_config(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let req = sample_request(&[]);
    let cancel = CancelToken::new();
    let got_first = Arc::new(Notify::new());

    let cancel_trigger = cancel.clone();
    let got_first_wait = Arc::clone(&got_first);
    let canceller = tokio::spawn(async move {
        got_first_wait.notified().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_trigger.cancel();
    });

    let mut seen = Vec::new();
    let err = client
        .send_openai_chat_stream_cancellable(&req, Some(&cancel), |ev| {
            if let OpenAiStreamDelta::Text(t) = ev {
                seen.push(t.to_string());
                got_first.notify_one();
            }
        })
        .await
        .expect_err("must cancel mid-stream");

    assert_eq!(err, GatewayError::Cancelled);
    assert_eq!(seen, vec!["part1"]);
    assert!(cancel.is_cancelled());

    // Already-cancelled token fails immediately before HTTP I/O.
    let pre_err = client
        .send_openai_chat_stream_cancellable(&req, Some(&cancel), |_| {})
        .await
        .expect_err("must reject pre-cancelled token");
    assert_eq!(pre_err, GatewayError::Cancelled);

    canceller.abort();
    server.abort();
}

fn count_cache_control_markers(payload: &Value) -> usize {
    let mut count = 0;
    if let Some(sys) = payload.get("system").and_then(Value::as_array) {
        for block in sys {
            if block.get("cache_control").is_some() {
                count += 1;
            }
        }
    }
    if let Some(msgs) = payload.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                for block in blocks {
                    if block.get("cache_control").is_some() {
                        count += 1;
                    }
                }
            }
        }
    }
    if let Some(tools) = payload.get("tools").and_then(Value::as_array) {
        for tool in tools {
            if tool.get("cache_control").is_some() {
                count += 1;
            }
        }
    }
    count
}

#[tokio::test]
async fn anthropic_messages_headers_cache_control_cap_and_role_coalescing() {
    #[derive(Default)]
    struct Captured {
        path: String,
        api_key: Option<String>,
        version: Option<String>,
        has_auth: bool,
        payload: Option<Value>,
    }

    let captured = Arc::new(Mutex::new(Captured::default()));
    let captured_srv = Arc::clone(&captured);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
    let server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: Request<Incoming>| {
                let cap = Arc::clone(&captured_srv);
                async move {
                    let path = req.uri().path().to_string();
                    let api_key = req
                        .headers()
                        .get("x-api-key")
                        .and_then(|v| v.to_str().ok())
                        .map(ToString::to_string);
                    let version = req
                        .headers()
                        .get("anthropic-version")
                        .and_then(|v| v.to_str().ok())
                        .map(ToString::to_string);
                    let has_auth = req.headers().contains_key(http::header::AUTHORIZATION);
                    let bytes = req
                        .into_body()
                        .collect()
                        .await
                        .expect("collect body")
                        .to_bytes();
                    let parsed: Value = serde_json::from_slice(&bytes).expect("parse payload");
                    *cap.lock().await = Captured {
                        path,
                        api_key,
                        version,
                        has_auth,
                        payload: Some(parsed),
                    };
                    let sse = concat!(
                        "event: message_start\n",
                        "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":100,\"cache_creation_input_tokens\":25,\"output_tokens\":1}}}\n\n",
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                        "event: message_delta\n",
                        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":8}}\n\n",
                        "event: message_stop\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    );
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .expect("response"),
                    )
                }
            });
            let _ = http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    // Build 6 cacheable segments (> 4) plus multi-turn tool_use/tool_result and dangling calls.
    let mut req = sample_request(&["read_file"]);
    req.plan.stable_prefix_segments = vec![
        CanonicalSegment::new(
            "sys-1",
            SegmentKind::System,
            TrustTier::User,
            true,
            "System rule 1",
            vec![],
        ),
        CanonicalSegment::new(
            "dev-1",
            SegmentKind::Developer,
            TrustTier::User,
            true,
            "Developer rule 2",
            vec![],
        ),
        CanonicalSegment::new(
            "mem-1",
            SegmentKind::MemoryRecall,
            TrustTier::User,
            true,
            "Memory context",
            vec![],
        ),
        CanonicalSegment::new(
            "user-1",
            SegmentKind::UserMessage,
            TrustTier::User,
            true,
            "Inspect Cargo.toml",
            vec![],
        ),
        {
            let mut seg = CanonicalSegment::new(
                "asst-1",
                SegmentKind::AssistantMessage,
                TrustTier::Agent,
                true,
                "Reading now.",
                vec![],
            );
            seg.tool_calls = vec![
                ToolCallMeta {
                    call_id: "toolu_paired".to_string(),
                    tool_name: "read_file".to_string(),
                    arguments_json: r#"{"path":"Cargo.toml"}"#.to_string(),
                },
                ToolCallMeta {
                    call_id: "toolu_dangling".to_string(),
                    tool_name: "read_file".to_string(),
                    arguments_json: r#"{"path":"aborted.rs"}"#.to_string(),
                },
            ];
            seg
        },
        {
            let mut seg = CanonicalSegment::new(
                "tool-1",
                SegmentKind::ToolOutput,
                TrustTier::Tool,
                true,
                "[package]\nname = \"axon\"",
                vec![],
            );
            seg.tool_call_id = Some("toolu_paired".to_string());
            seg.tool_name = Some("read_file".to_string());
            seg
        },
    ];
    req.plan.dynamic_suffix_segments = vec![
        CanonicalSegment::new(
            "tool-unpaired",
            SegmentKind::ToolOutput,
            TrustTier::Tool,
            false,
            "legacy tool output",
            vec![],
        ),
        CanonicalSegment::new(
            "user-2",
            SegmentKind::UserMessage,
            TrustTier::User,
            false,
            "Summarize it.",
            vec![],
        ),
    ];

    let client = GatewayClient::new(sample_config(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");

    let resp = client
        .send_anthropic_messages_stream(&req, |_| {})
        .await
        .expect("anthropic request ok");
    assert_eq!(resp.output_text, "ok");

    let cap = captured.lock().await;
    assert_eq!(cap.path, "/v1/messages");
    assert_eq!(cap.api_key.as_deref(), Some("sample-redaction-check"));
    assert_eq!(cap.version.as_deref(), Some("2023-06-01"));
    assert!(!cap.has_auth, "authorization header must be omitted");

    let payload = cap.payload.as_ref().expect("captured payload");
    let markers = count_cache_control_markers(payload);
    assert!(
        (1..=4).contains(&markers),
        "cache_control markers must be in 1..=4, got {markers}"
    );
    assert_eq!(markers, 4);

    // Tools tail holds tier-1 cache_control breakpoint.
    let tools = payload["tools"].as_array().expect("tools array");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["cache_control"]["type"], "ephemeral");

    // System blocks contain System + Developer; tier-2 breakpoint on system tail.
    let system = payload["system"].as_array().expect("system array");
    assert_eq!(system.len(), 2);
    assert_eq!(system[0]["text"], "System rule 1");
    assert!(system[0].get("cache_control").is_none());
    assert_eq!(system[1]["text"], "Developer rule 2");
    assert_eq!(system[1]["cache_control"]["type"], "ephemeral");

    // Messages must strictly alternate user -> assistant -> user.
    let messages = payload["messages"].as_array().expect("messages array");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[2]["role"], "user");

    // First user message coalesced mem-1 + user-1 (earlier than tail breakpoints).
    let u0 = messages[0]["content"].as_array().expect("u0 content");
    assert_eq!(u0.len(), 2);
    assert_eq!(u0[0]["text"], "Memory context");
    assert_eq!(u0[1]["text"], "Inspect Cargo.toml");
    assert!(u0[0].get("cache_control").is_none());
    assert!(u0[1].get("cache_control").is_none());

    // Assistant message has text + paired tool_use only (dangling stripped); cache_control on last block.
    let a1 = messages[1]["content"].as_array().expect("a1 content");
    assert_eq!(a1.len(), 2);
    assert_eq!(a1[0]["type"], "text");
    assert!(a1[0].get("cache_control").is_none());
    assert_eq!(a1[1]["type"], "tool_use");
    assert_eq!(a1[1]["id"], "toolu_paired");
    assert_eq!(a1[1]["name"], "read_file");
    assert_eq!(a1[1]["input"]["path"], "Cargo.toml");
    assert_eq!(a1[1]["cache_control"]["type"], "ephemeral");

    // Second user message coalesced tool_result + unpaired fallback text + user-2.
    let u2 = messages[2]["content"].as_array().expect("u2 content");
    assert_eq!(u2.len(), 3);
    assert_eq!(u2[0]["type"], "tool_result");
    assert_eq!(u2[0]["tool_use_id"], "toolu_paired");
    assert_eq!(u2[0]["cache_control"]["type"], "ephemeral");
    assert_eq!(u2[1]["type"], "text");
    assert_eq!(u2[1]["text"], "legacy tool output");
    assert_eq!(u2[2]["type"], "text");
    assert_eq!(u2[2]["text"], "Summarize it.");

    server.abort();
}

#[tokio::test]
async fn anthropic_messages_stream_decodes_text_thinking_tool_use_and_usage_receipt() {
    let (base_url, server) = spawn_mock_server(move |req| {
        assert_eq!(req.uri().path(), "/v1/messages");
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":300,\"cache_creation_input_tokens\":80,\"output_tokens\":0}}}\n\n",
            "event: ping\n",
            "data: {\"type\":\"ping\"}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Plan A. \"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Claude!\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"read_file\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"src/lib.rs\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":42}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(sse)))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        format!("{base_url}/v1"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let req = sample_request(&["read_file"]);

    let mut thinking_deltas = Vec::new();
    let mut text_deltas = Vec::new();
    let resp = client
        .send_anthropic_messages_stream(&req, |ev| match ev {
            OpenAiStreamDelta::Reasoning(r) => thinking_deltas.push(r.to_string()),
            OpenAiStreamDelta::Text(t) => text_deltas.push(t.to_string()),
        })
        .await
        .expect("anthropic stream ok");

    assert_eq!(thinking_deltas, vec!["Plan A. "]);
    assert_eq!(text_deltas, vec!["Hello ", "Claude!"]);
    assert_eq!(resp.model, "claude-sonnet-4-5");
    assert_eq!(resp.reasoning_content.as_deref(), Some("Plan A. "));
    assert_eq!(resp.output_text, "Hello Claude!");
    assert_eq!(resp.finish_reason.as_deref(), Some("tool_use"));

    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].call_id, "toolu_01");
    assert_eq!(resp.tool_calls[0].tool_name, "read_file");
    assert_eq!(resp.tool_calls[0].access_mode, ToolAccessMode::ReadOnly);
    assert_eq!(resp.tool_calls[0].arguments["path"], "src/lib.rs");

    assert_eq!(resp.usage.uncached_input_tokens, Some(120));
    assert_eq!(resp.usage.cached_input_tokens, Some(300));
    assert_eq!(resp.usage.cache_creation_input_tokens, Some(80));
    assert_eq!(resp.usage.total_input_tokens, Some(500));
    assert_eq!(resp.usage.output_tokens, Some(42));
    assert_eq!(resp.usage.provenance, UsageProvenance::SimulatedMockServer);
    assert_eq!(
        resp.usage.raw_source.as_deref(),
        Some("anthropic_messages:test-provider")
    );

    server.abort();
}

#[tokio::test]
async fn anthropic_messages_stream_cancels_mid_stream_via_cancel_token() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr: SocketAddr = listener.local_addr().expect("local addr");

    let server = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf).await;
            let chunk = concat!(
                "HTTP/1.1 200 OK\r\n",
                "Content-Type: text/event-stream\r\n",
                "Connection: close\r\n",
                "\r\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"chunk1\"}}\n\n"
            );
            let _ = stream.write_all(chunk.as_bytes()).await;
            let _ = stream.flush().await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });

    let client = GatewayClient::new(sample_config(
        format!("http://{addr}/v1/messages"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let req = sample_request(&[]);
    let cancel = CancelToken::new();
    let got_first = Arc::new(Notify::new());

    let cancel_trigger = cancel.clone();
    let got_first_wait = Arc::clone(&got_first);
    let canceller = tokio::spawn(async move {
        got_first_wait.notified().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel_trigger.cancel();
    });

    let mut seen = Vec::new();
    let err = client
        .send_anthropic_messages_stream_cancellable(&req, Some(&cancel), |ev| {
            if let OpenAiStreamDelta::Text(t) = ev {
                seen.push(t.to_string());
                got_first.notify_one();
            }
        })
        .await
        .expect_err("must cancel mid-stream");

    assert_eq!(err, GatewayError::Cancelled);
    assert_eq!(seen, vec!["chunk1"]);
    assert!(cancel.is_cancelled());

    // Already-cancelled token fails immediately before HTTP I/O.
    let pre_err = client
        .send_anthropic_messages_stream_cancellable(&req, Some(&cancel), |_| {})
        .await
        .expect_err("must reject pre-cancelled token");
    assert_eq!(pre_err, GatewayError::Cancelled);

    canceller.abort();
    server.abort();
}

#[test]
fn retry_policy_defaults_and_parse_retry_after_header() {
    let default_policy = RetryPolicy::default();
    assert_eq!(default_policy.max_retries, 3);
    assert_eq!(default_policy.initial_backoff_ms, 250);
    assert_eq!(default_policy.max_backoff_ms, 5_000);
    assert_eq!(default_policy.jitter_ms, 100);
    assert_eq!(RetryPolicy::disabled().max_retries, 0);

    assert_eq!(parse_retry_after("3"), Some(Duration::from_secs(3)));
    assert_eq!(parse_retry_after(" 0 "), Some(Duration::from_secs(0)));
    assert_eq!(parse_retry_after(""), None);
    assert_eq!(parse_retry_after("abc"), None);
    assert_eq!(parse_retry_after("-1"), None);
}

#[tokio::test]
async fn openai_chat_stream_retries_429_with_retry_after_zero_and_succeeds() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);

    let (base_url, server) = spawn_mock_server(move |_req| {
        let hit = attempts_srv.fetch_add(1, Ordering::SeqCst);
        if hit == 0 {
            Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header(http::header::RETRY_AFTER, "0")
                .body(Full::new(Bytes::from("rate limited")))
                .expect("response")
        } else {
            let sse = concat!(
                "data: {\"model\":\"gpt-retry\",\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "text/event-stream")
                .body(Full::new(Bytes::from(sse)))
                .expect("response")
        }
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client")
    .with_retry_policy(RetryPolicy {
        max_retries: 2,
        initial_backoff_ms: 500,
        max_backoff_ms: 1_000,
        jitter_ms: 0,
    });
    assert_eq!(client.retry_policy().max_retries, 2);

    let req = sample_request(&[]);
    let resp = client
        .send_openai_chat_stream(&req, |_| {})
        .await
        .expect("should succeed after retry");
    assert_eq!(resp.output_text, "recovered");
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn retry_backoff_aborts_immediately_when_cancel_token_triggers() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);

    let (base_url, server) = spawn_mock_server(move |_req| {
        attempts_srv.fetch_add(1, Ordering::SeqCst);
        Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header(http::header::RETRY_AFTER, "30")
            .body(Full::new(Bytes::from("try later")))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        base_url,
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client")
    .with_retry_policy(RetryPolicy {
        max_retries: 3,
        initial_backoff_ms: 10_000,
        max_backoff_ms: 30_000,
        jitter_ms: 0,
    });

    let req = sample_request(&[]);
    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel_trigger.cancel();
    });

    let started = std::time::Instant::now();
    let err = client
        .send_openai_chat_stream_cancellable(&req, Some(&cancel), |_| {})
        .await
        .expect_err("must cancel during backoff");
    assert_eq!(err, GatewayError::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "backoff sleep must abort promptly on cancel"
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn reasoning_effort_and_anthropic_thinking_budget_with_max_tokens_bump() {
    // 1. OpenAI payload serializes reasoning_effort.
    let captured_openai: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let cap_oa_srv = Arc::clone(&captured_openai);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let oa_addr: SocketAddr = listener.local_addr().expect("local addr");
    let oa_server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: Request<Incoming>| {
                let cap = Arc::clone(&cap_oa_srv);
                async move {
                    let bytes = req.into_body().collect().await.expect("collect").to_bytes();
                    *cap.lock().await = Some(serde_json::from_slice(&bytes).expect("json"));
                    let sse = "data: {\"model\":\"o3\",\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .expect("resp"),
                    )
                }
            });
            let _ = http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    let mut oa_req = sample_request(&[]);
    oa_req.reasoning_effort = Some("high".to_string());
    let oa_client = GatewayClient::new(sample_config(
        format!("http://{oa_addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    oa_client
        .send_openai_chat_stream(&oa_req, |_| {})
        .await
        .expect("openai ok");
    let oa_payload = captured_openai.lock().await.clone().expect("oa payload");
    assert_eq!(oa_payload["reasoning_effort"], "high");
    oa_server.abort();

    // 2. Anthropic payload serializes thinking.budget_tokens and bumps max_tokens > budget.
    let captured_anth: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let cap_an_srv = Arc::clone(&captured_anth);
    let listener2 = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let an_addr: SocketAddr = listener2.local_addr().expect("local addr");
    let an_server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener2.accept().await {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: Request<Incoming>| {
                let cap = Arc::clone(&cap_an_srv);
                async move {
                    let bytes = req.into_body().collect().await.expect("collect").to_bytes();
                    *cap.lock().await = Some(serde_json::from_slice(&bytes).expect("json"));
                    let sse = concat!(
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
                        "event: message_stop\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    );
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .expect("resp"),
                    )
                }
            });
            let _ = http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    let mut an_req = sample_request(&[]);
    an_req.max_output_tokens = Some(1024);
    an_req.thinking_budget_tokens = Some(2048);
    let an_client = GatewayClient::new(sample_config(
        format!("http://{an_addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    an_client
        .send_anthropic_messages_stream(&an_req, |_| {})
        .await
        .expect("anthropic ok");
    let an_payload = captured_anth.lock().await.clone().expect("an payload");
    assert_eq!(an_payload["thinking"]["type"], "enabled");
    assert_eq!(an_payload["thinking"]["budget_tokens"], 2048);
    assert_eq!(an_payload["max_tokens"], 3072);
    an_server.abort();
}

#[tokio::test]
async fn multimodal_image_blocks_for_openai_and_anthropic_plus_debug_redaction() {
    let raw_png = b"\x89PNG\r\n\x1a\nfake-png-bytes";
    let b64 = base64_encode(raw_png);
    let data_uri = format!("data:image/png;base64,{b64}");

    let img_att = AttachmentRef {
        id: "img-1".to_string(),
        media_type: "image/png".to_string(),
        sha256: sha256_hex(raw_png),
        byte_len: raw_png.len() as u64,
        uri: data_uri.clone(),
        trust_tier: TrustTier::User,
        label: Some("shot.png".to_string()),
    };

    // Debug output must redact the inline base64 data URI.
    let debug_text = format!("{img_att:?}");
    assert!(!debug_text.contains(&b64));
    assert!(debug_text.contains("data:image/png;base64,[REDACTED]"));

    let mut req = sample_request(&[]);
    req.plan.dynamic_suffix_segments.push(CanonicalSegment::new(
        "user-img",
        SegmentKind::UserMessage,
        TrustTier::User,
        false,
        "Describe this image.",
        vec![img_att],
    ));

    // OpenAI multimodal image_url serialization.
    let captured_oa: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let cap_oa_srv = Arc::clone(&captured_oa);
    let listener1 = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let oa_addr: SocketAddr = listener1.local_addr().expect("local addr");
    let oa_server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener1.accept().await {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: Request<Incoming>| {
                let cap = Arc::clone(&cap_oa_srv);
                async move {
                    let bytes = req.into_body().collect().await.expect("collect").to_bytes();
                    *cap.lock().await = Some(serde_json::from_slice(&bytes).expect("json"));
                    let sse = "data: {\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"content\":\"a png\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .expect("resp"),
                    )
                }
            });
            let _ = http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    let oa_client = GatewayClient::new(sample_config(
        format!("http://{oa_addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    oa_client
        .send_openai_chat_stream(&req, |_| {})
        .await
        .expect("openai multimodal ok");
    let oa_payload = captured_oa.lock().await.clone().expect("oa payload");
    let oa_user_content = oa_payload["messages"][1]["content"]
        .as_array()
        .expect("array content");
    assert_eq!(oa_user_content[0]["type"], "text");
    assert_eq!(oa_user_content[0]["text"], "Describe this image.");
    assert_eq!(oa_user_content[1]["type"], "image_url");
    assert_eq!(oa_user_content[1]["image_url"]["url"], data_uri);
    oa_server.abort();

    // Anthropic multimodal image block serialization.
    let captured_an: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let cap_an_srv = Arc::clone(&captured_an);
    let listener2 = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let an_addr: SocketAddr = listener2.local_addr().expect("local addr");
    let an_server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener2.accept().await {
            let io = TokioIo::new(stream);
            let svc = service_fn(move |req: Request<Incoming>| {
                let cap = Arc::clone(&cap_an_srv);
                async move {
                    let bytes = req.into_body().collect().await.expect("collect").to_bytes();
                    *cap.lock().await = Some(serde_json::from_slice(&bytes).expect("json"));
                    let sse = concat!(
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"a png\"}}\n\n",
                        "event: message_stop\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    );
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .expect("resp"),
                    )
                }
            });
            let _ = http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    let an_client = GatewayClient::new(sample_config(
        format!("http://{an_addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    an_client
        .send_anthropic_messages_stream(&req, |_| {})
        .await
        .expect("anthropic multimodal ok");
    let an_payload = captured_an.lock().await.clone().expect("an payload");
    let an_user_content = an_payload["messages"][0]["content"]
        .as_array()
        .expect("array content");
    assert_eq!(an_user_content[0]["type"], "text");
    assert_eq!(an_user_content[0]["text"], "Describe this image.");
    assert_eq!(an_user_content[1]["type"], "image");
    assert_eq!(an_user_content[1]["source"]["type"], "base64");
    assert_eq!(an_user_content[1]["source"]["media_type"], "image/png");
    assert_eq!(an_user_content[1]["source"]["data"], b64);
    an_server.abort();
}

#[tokio::test]
async fn openai_responses_stream_decodes_text_reasoning_function_call_and_usage() {
    let (base_url, server) = spawn_mock_server(move |req| {
        assert_eq!(req.uri().path(), "/v1/responses");
        let sse = concat!(
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"Thinking... \"}\n\n",
            "event: response.reasoning.delta\n",
            "data: {\"type\":\"response.reasoning.delta\",\"delta\":\"done.\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello \"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Responses!\"}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_resp_1\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"Cargo.toml\\\"}\"}\n\n",
            "event: response.function_call_arguments.done\n",
            "data: {\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_1\",\"arguments\":\"{\\\"path\\\":\\\"Cargo.toml\\\"}\"}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_resp_1\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"Cargo.toml\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"model\":\"gpt-5\",\"status\":\"completed\",\"usage\":{\"input_tokens\":200,\"input_tokens_details\":{\"cached_tokens\":120},\"output_tokens\":35}}}\n\n"
        );
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(sse)))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        format!("{base_url}/v1"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let req = sample_request(&["read_file"]);

    let mut reasoning = Vec::new();
    let mut text = Vec::new();
    let resp = client
        .send_openai_responses_stream_cancellable(&req, None, |ev| match ev {
            OpenAiStreamDelta::Reasoning(r) => reasoning.push(r.to_string()),
            OpenAiStreamDelta::Text(t) => text.push(t.to_string()),
        })
        .await
        .expect("responses stream ok");

    assert_eq!(reasoning, vec!["Thinking... ", "done."]);
    assert_eq!(text, vec!["Hello ", "Responses!"]);
    assert_eq!(resp.reasoning_content.as_deref(), Some("Thinking... done."));
    assert_eq!(resp.output_text, "Hello Responses!");
    assert_eq!(resp.model, "gpt-5");
    assert_eq!(resp.finish_reason.as_deref(), Some("completed"));

    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].call_id, "call_resp_1");
    assert_eq!(resp.tool_calls[0].tool_name, "read_file");
    assert_eq!(resp.tool_calls[0].access_mode, ToolAccessMode::ReadOnly);
    assert_eq!(resp.tool_calls[0].arguments["path"], "Cargo.toml");

    assert_eq!(resp.usage.total_input_tokens, Some(200));
    assert_eq!(resp.usage.cached_input_tokens, Some(120));
    assert_eq!(resp.usage.uncached_input_tokens, Some(80));
    assert_eq!(resp.usage.output_tokens, Some(35));
    server.abort();
}

#[tokio::test]
async fn gemini_stream_decodes_text_thought_function_call_and_usage_metadata() {
    let (base_url, server) = spawn_mock_server(move |req| {
        assert_eq!(
            req.uri().path(),
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent"
        );
        assert_eq!(req.uri().query(), Some("alt=sse"));
        let sse = concat!(
            "data: {\"modelVersion\":\"gemini-2.5-pro-001\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Step 1\",\"thought\":true}]}}]}\n\n",
            "data: {\"modelVersion\":\"gemini-2.5-pro-001\",\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Hello \"},{\"text\":\"Gemini!\"}]}}]}\n\n",
            "data: {\"modelVersion\":\"gemini-2.5-pro-001\",\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"read_file\",\"args\":{\"path\":\"README.md\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":300,\"cachedContentTokenCount\":180,\"candidatesTokenCount\":40}}\n\n"
        );
        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Full::new(Bytes::from(sse)))
            .expect("response")
    })
    .await;

    let client = GatewayClient::new(sample_config(
        format!("{base_url}/v1beta"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client");
    let mut req = sample_request(&["read_file"]);
    req.model = "gemini-2.5-pro".to_string();

    let mut reasoning = Vec::new();
    let mut text = Vec::new();
    let resp = client
        .send_gemini_stream_cancellable(&req, None, |ev| match ev {
            OpenAiStreamDelta::Reasoning(r) => reasoning.push(r.to_string()),
            OpenAiStreamDelta::Text(t) => text.push(t.to_string()),
        })
        .await
        .expect("gemini stream ok");

    assert_eq!(reasoning, vec!["Step 1"]);
    assert_eq!(text, vec!["Hello ", "Gemini!"]);
    assert_eq!(resp.reasoning_content.as_deref(), Some("Step 1"));
    assert_eq!(resp.output_text, "Hello Gemini!");
    assert_eq!(resp.model, "gemini-2.5-pro-001");
    assert_eq!(resp.finish_reason.as_deref(), Some("STOP"));

    assert_eq!(resp.tool_calls.len(), 1);
    assert_eq!(resp.tool_calls[0].tool_name, "read_file");
    assert_eq!(resp.tool_calls[0].access_mode, ToolAccessMode::ReadOnly);
    assert_eq!(resp.tool_calls[0].arguments["path"], "README.md");

    assert_eq!(resp.usage.total_input_tokens, Some(300));
    assert_eq!(resp.usage.cached_input_tokens, Some(180));
    assert_eq!(resp.usage.uncached_input_tokens, Some(120));
    assert_eq!(resp.usage.output_tokens, Some(40));
    server.abort();
}

#[tokio::test]
async fn stream_does_not_retry_after_first_delta_has_been_emitted() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_srv = Arc::clone(&attempts);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr: SocketAddr = listener.local_addr().expect("local addr");

    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            attempts_srv.fetch_add(1, Ordering::SeqCst);
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf).await;
            // Send chunked response with first delta, then drop socket without terminating chunk.
            let chunk = "data: {\"model\":\"gpt-drop\",\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                chunk.len(),
                chunk
            );
            let _ = stream.write_all(header.as_bytes()).await;
            let _ = stream.flush().await;
            drop(stream);
        }
    });

    let client = GatewayClient::new(sample_config(
        format!("http://{addr}"),
        UsageProvenance::SimulatedMockServer,
    ))
    .expect("client")
    .with_retry_policy(RetryPolicy {
        max_retries: 3,
        initial_backoff_ms: 10,
        max_backoff_ms: 50,
        jitter_ms: 0,
    });

    let req = sample_request(&[]);
    let mut seen = Vec::new();
    let err = client
        .send_openai_chat_stream(&req, |d| seen.push(d.to_string()))
        .await
        .expect_err("must fail on premature chunked EOF");

    assert!(matches!(err, GatewayError::Transport(_)));
    assert_eq!(seen, vec!["partial"]);
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "must not replay request once any delta has been emitted"
    );
    server.abort();
}

#[tokio::test]
async fn probe_connectivity_handles_success_auth_fail_404_anthropic_and_unreachable() {
    // 1. OpenAI-compatible 200 with data[]
    let (ok_url, ok_srv) = spawn_mock_server(|req| {
        assert_eq!(req.uri().path(), "/v1/models");
        assert_eq!(
            req.headers()
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer sample-redaction-check")
        );
        Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(
                r#"{"data":[{"id":"m1"},{"id":"m2"}]}"#,
            )))
            .unwrap()
    })
    .await;
    let ok_client = GatewayClient::new(sample_config(ok_url, UsageProvenance::RealProviderReceipt))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let ok_res = ok_client.probe_connectivity("openai_compat").await;
    assert!(ok_res.ok);
    assert!(ok_res.reachable);
    assert_eq!(ok_res.status, Some(200));
    assert_eq!(ok_res.model_count, Some(2));
    assert_eq!(ok_res.models, vec!["m1".to_string(), "m2".to_string()]);
    assert_eq!(ok_res.suggested_endpoint, None);
    ok_srv.abort();

    // 1b. Gemini-native models[].name strips "models/" prefix
    let (gem_url, gem_srv) = spawn_mock_server(|req| {
        assert_eq!(req.uri().path(), "/v1beta/models");
        Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(
                r#"{"models":[{"name":"models/gemini-2.5-flash"},{"name":"models/gemini-2.5-pro"},{"name":"models/gemini-2.5-flash"}]}"#,
            )))
            .unwrap()
    })
    .await;
    let gem_client =
        GatewayClient::new(sample_config(gem_url, UsageProvenance::RealProviderReceipt))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
    let gem_res = gem_client.probe_connectivity("gemini_native").await;
    assert!(gem_res.ok);
    assert_eq!(
        gem_res.models,
        vec!["gemini-2.5-flash".to_string(), "gemini-2.5-pro".to_string()]
    );
    gem_srv.abort();

    // 2. 401 unauthorized (does not leak key)
    let (auth_url, auth_srv) = spawn_mock_server(|_req| {
        Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(Full::new(Bytes::from("unauthorized")))
            .unwrap()
    })
    .await;
    let auth_client = GatewayClient::new(sample_config(
        auth_url,
        UsageProvenance::RealProviderReceipt,
    ))
    .expect("client")
    .with_retry_policy(RetryPolicy::disabled());
    let auth_res = auth_client.probe_connectivity("openai_compat").await;
    assert!(!auth_res.ok);
    assert!(auth_res.reachable);
    assert_eq!(auth_res.status, Some(401));
    assert!(!auth_res.message.contains("sample-redaction-check"));
    auth_srv.abort();

    // 3. 404 reachable without /models (suggests /v1 completion)
    let (nf_url, nf_srv) = spawn_mock_server(|_req| {
        Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Full::new(Bytes::from("not found")))
            .unwrap()
    })
    .await;
    let expected_suggested = format!("{}/v1", nf_url.trim_end_matches('/'));
    let nf_client = GatewayClient::new(sample_config(nf_url, UsageProvenance::RealProviderReceipt))
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let nf_res = nf_client.probe_connectivity("openai_compat").await;
    assert!(!nf_res.ok);
    assert!(nf_res.reachable);
    assert_eq!(nf_res.status, Some(404));
    assert_eq!(nf_res.suggested_endpoint, Some(expected_suggested));
    nf_srv.abort();

    // 4. Anthropic uses x-api-key + anthropic-version
    let (ant_url, ant_srv) = spawn_mock_server(|req| {
        assert_eq!(req.uri().path(), "/v1/models");
        assert_eq!(
            req.headers().get("x-api-key").and_then(|v| v.to_str().ok()),
            Some("sample-redaction-check")
        );
        assert_eq!(
            req.headers()
                .get("anthropic-version")
                .and_then(|v| v.to_str().ok()),
            Some("2023-06-01")
        );
        Response::builder()
            .status(StatusCode::OK)
            .header(http::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(r#"{"data":[{"id":"claude"}]}"#)))
            .unwrap()
    })
    .await;
    let ant_client =
        GatewayClient::new(sample_config(ant_url, UsageProvenance::RealProviderReceipt))
            .expect("client")
            .with_retry_policy(RetryPolicy::disabled());
    let ant_res = ant_client.probe_connectivity("anthropic_messages").await;
    assert!(ant_res.ok);
    assert_eq!(ant_res.model_count, Some(1));
    ant_srv.abort();

    // 5. Unreachable closed port
    let temp_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let closed_port = temp_listener.local_addr().unwrap().port();
    drop(temp_listener);
    let mut cfg = sample_config(
        format!("http://127.0.0.1:{closed_port}"),
        UsageProvenance::RealProviderReceipt,
    );
    cfg.timeout_ms = 1_500;
    let closed_client = GatewayClient::new(cfg)
        .expect("client")
        .with_retry_policy(RetryPolicy::disabled());
    let closed_res = closed_client.probe_connectivity("openai_compat").await;
    assert!(!closed_res.ok);
    assert!(!closed_res.reachable);
    assert_eq!(closed_res.status, None);
    assert!(!closed_res.message.contains("sample-redaction-check"));
}
