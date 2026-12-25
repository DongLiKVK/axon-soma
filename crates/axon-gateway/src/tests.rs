use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axon_budget::{BudgetLedger, BudgetLimits};
use axon_observability::{MemoryTraceSink, TraceEventKind, TraceSink};
use axon_protocol::{
    CanonicalSegment, GatewayRequest, GatewayResponse, GatewayStreamEvent, GatewayStreamPayload,
    ProbeObservation, PromptPlan, ProtocolError, ProtocolVersion, ProviderCapabilities,
    ProviderUsageReceipt, SegmentKind, SessionMode, ToolAccessMode, ToolCallMeta, ToolCallRequest,
    ToolSchema, TrustTier, UsageProvenance, sha256_hex,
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
    SseDecoder, SseEvent, build_rustls_client_config,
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
