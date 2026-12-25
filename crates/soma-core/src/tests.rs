use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axon_budget::BudgetLimits;
use axon_gateway::{GatewayConfig, ProviderAuth};
use axon_memory::{MemoryQuery, MemoryScope};
use axon_protocol::{
    GatewayRequest, GatewayResponse, ProtocolVersion, ProviderUsageReceipt, SegmentKind,
    SessionMode, TrustTier, UsageProvenance,
};
use http::header::{CONTENT_TYPE, HOST};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1 as client_http1;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::{
    AttachClientRequest, AxonDispatchParams, AxonEngineClient, AxonEngineConfig, BridgeConfig,
    BridgeEvent, BridgeServerConfig, CreateSessionRequest, SessionBridge, SessionDetail,
    SessionSummary, SomaError, SubmitTurnRequest, SwitchViewModeRequest, ViewMode,
    WriteMemoryRequest, start_bridge_server, validate_session_id,
};

struct LoopbackMockGateway {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl LoopbackMockGateway {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("mock addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let hits_req = Arc::clone(&hits_bg);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let hits_inner = Arc::clone(&hits_req);
                        async move {
                            hits_inner.fetch_add(1, Ordering::SeqCst);
                            let body = req.into_body().collect().await.unwrap().to_bytes();
                            let parsed: GatewayRequest = serde_json::from_slice(&body).unwrap();
                            let resp = GatewayResponse {
                                protocol_version: ProtocolVersion::CURRENT,
                                request_id: parsed.request_id,
                                model: parsed.model,
                                output_text: "mock-soma-reply".to_string(),
                                tool_calls: Vec::new(),
                                usage: ProviderUsageReceipt {
                                    total_input_tokens: Some(100),
                                    cached_input_tokens: Some(60),
                                    uncached_input_tokens: Some(40),
                                    cache_creation_input_tokens: None,
                                    output_tokens: Some(20),
                                    provenance: UsageProvenance::SimulatedMockServer,
                                    raw_source: Some("soma-loopback-mock".to_string()),
                                },
                                finish_reason: Some("stop".to_string()),
                            };
                            let json = serde_json::to_vec(&resp).unwrap();
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(json)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = server_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });
        Self { addr, hits, task }
    }

    fn gateway_config(&self) -> GatewayConfig {
        GatewayConfig {
            provider_id: "mock-provider".to_string(),
            endpoint_url: format!("http://{}", self.addr),
            default_model: "mock-model".to_string(),
            auth: ProviderAuth::None,
            timeout_ms: 5000,
            expected_provenance: UsageProvenance::SimulatedMockServer,
        }
    }
}

impl Drop for LoopbackMockGateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn http_call(
    addr: SocketAddr,
    method: Method,
    path: &str,
    json_body: Option<serde_json::Value>,
) -> (StatusCode, Bytes) {
    let stream = TcpStream::connect(addr).await.expect("connect bridge");
    let (mut sender, conn) = client_http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let payload = json_body
        .map(|v| Bytes::from(serde_json::to_vec(&v).unwrap()))
        .unwrap_or_default();
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, addr.to_string())
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(payload))
        .unwrap();
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, body)
}

#[tokio::test]
async fn create_dry_run_and_live_turn_advance_watermark_and_stay_provenance_honest() {
    let tmp = TempDir::new().unwrap();
    let mock = LoopbackMockGateway::start().await;
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: Some(mock.gateway_config()),
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();

    let summary = bridge
        .create_session(CreateSessionRequest {
            session_id: "sess_alpha".to_string(),
            model_id: "mock-model".to_string(),
            provider_id: "mock-provider".to_string(),
            timestamp_ms: 1000,
        })
        .unwrap();
    assert_eq!(summary.mode, SessionMode::ColdStart);

    let dry = bridge
        .submit_turn(
            "sess_alpha",
            SubmitTurnRequest {
                content: "plan only".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: true,
                stream: false,
                timestamp_ms: 1001,
            },
        )
        .await
        .unwrap();
    assert!(dry.output_text.is_none());
    assert_eq!(mock.hits.load(Ordering::SeqCst), 0);

    let live = bridge
        .submit_turn(
            "sess_alpha",
            SubmitTurnRequest {
                content: "hello live".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: false,
                timestamp_ms: 1002,
            },
        )
        .await
        .unwrap();
    assert_eq!(live.output_text.as_deref(), Some("mock-soma-reply"));
    let wm = live.confirmed_watermark.expect("watermark confirmed");
    assert_eq!(wm.turn_index, 2);
    assert_eq!(wm.prefix_sha256, live.plan.prefix_sha256);

    let detail = bridge.resume_session("sess_alpha").unwrap();
    assert_eq!(detail.summary.mode, SessionMode::WarmSession);
    assert_eq!(detail.real_billed_receipts, 0);
    assert_eq!(detail.simulated_receipts, 1);
}

#[tokio::test]
async fn hot_handoff_native_tui_to_studio_shares_watermark_and_prefix() {
    let tmp = TempDir::new().unwrap();
    let mock = LoopbackMockGateway::start().await;
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: Some(mock.gateway_config()),
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();

    bridge
        .create_session(CreateSessionRequest {
            session_id: "handoff-1".to_string(),
            model_id: "mock-model".to_string(),
            provider_id: "mock-provider".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let tui_detail = bridge
        .attach_client(
            "handoff-1",
            AttachClientRequest {
                client_id: "tui-1".to_string(),
                surface: ViewMode::NativeTui,
                attached_at_ms: 2,
                switch_view_mode: true,
            },
        )
        .unwrap();
    assert_eq!(tui_detail.summary.view_mode, ViewMode::NativeTui);

    let turn = bridge
        .submit_turn(
            "handoff-1",
            SubmitTurnRequest {
                content: "from terminal".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: false,
                timestamp_ms: 3,
            },
        )
        .await
        .unwrap();
    let wm = turn.confirmed_watermark.unwrap();

    let studio_detail = bridge
        .attach_client(
            "handoff-1",
            AttachClientRequest {
                client_id: "desktop-1".to_string(),
                surface: ViewMode::Studio,
                attached_at_ms: 4,
                switch_view_mode: true,
            },
        )
        .unwrap();
    assert_eq!(studio_detail.summary.view_mode, ViewMode::Studio);
    assert_eq!(studio_detail.summary.attached_clients.len(), 2);
    assert_eq!(studio_detail.summary.confirmed_watermark, Some(wm));
}

#[tokio::test]
async fn disk_persistence_and_resume_session_replay_to_resumed_mode() {
    let tmp = TempDir::new().unwrap();
    let mock = LoopbackMockGateway::start().await;
    let wm_hash;
    {
        let bridge = SessionBridge::open(BridgeConfig {
            data_dir: tmp.path().to_path_buf(),
            workspace_root: None,
            gateway: Some(mock.gateway_config()),
            engine: None,
            budget_limits: BudgetLimits::default(),
        })
        .unwrap();
        bridge
            .create_session(CreateSessionRequest {
                session_id: "persist-1".to_string(),
                model_id: "mock-model".to_string(),
                provider_id: "mock-provider".to_string(),
                timestamp_ms: 10,
            })
            .unwrap();
        let turn = bridge
            .submit_turn(
                "persist-1",
                SubmitTurnRequest {
                    content: "survive restart".to_string(),
                    requested_tool_names: Vec::new(),
                    memory_query: None,
                    dry_run: false,
                    stream: false,
                    timestamp_ms: 11,
                },
            )
            .await
            .unwrap();
        wm_hash = turn.confirmed_watermark.unwrap().prefix_sha256;
    }

    let reopened = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    let listed = reopened.list_sessions().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id, "persist-1");

    let resumed = reopened.resume_session("persist-1").unwrap();
    assert_eq!(resumed.summary.mode, SessionMode::ResumedSession);
    assert_eq!(
        resumed.summary.confirmed_watermark.unwrap().prefix_sha256,
        wm_hash
    );
    assert_eq!(resumed.real_billed_receipts, 0);
    assert_eq!(resumed.simulated_receipts, 1);
}

#[tokio::test]
async fn http_api_roundtrip_and_audit_export() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let handle = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = handle.addr();

    let (status, health) = http_call(addr, Method::GET, "/health", None).await;
    assert_eq!(status, StatusCode::OK);
    let h_json: serde_json::Value = serde_json::from_slice(&health).unwrap();
    assert_eq!(h_json["name"], "axon-soma");
    assert_eq!(h_json["license"], "AGPL-3.0-only");

    let (status, _) = http_call(
        addr,
        Method::POST,
        "/v1/sessions",
        Some(serde_json::json!({
            "session_id": "http-1",
            "model_id": "m",
            "provider_id": "p",
            "timestamp_ms": 100
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, attached) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/http-1/attach",
        Some(serde_json::json!({
            "client_id": "studio-ui",
            "surface": "studio",
            "attached_at_ms": 101,
            "switch_view_mode": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let detail: SessionDetail = serde_json::from_slice(&attached).unwrap();
    assert_eq!(detail.summary.attached_clients.len(), 1);

    let (status, switched) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/http-1/view-mode",
        Some(serde_json::json!({ "view_mode": "geek_tui" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let summary: SessionSummary = serde_json::from_slice(&switched).unwrap();
    assert_eq!(summary.view_mode, ViewMode::GeekTui);

    let (status, audit) = http_call(addr, Method::GET, "/v1/sessions/http-1/audit", None).await;
    assert_eq!(status, StatusCode::OK);
    let audit_json: serde_json::Value = serde_json::from_slice(&audit).unwrap();
    assert_eq!(audit_json["session_id"], "http-1");
    assert_eq!(
        audit_json["provenance_audit"]["real_provider"]["receipt_count"],
        0
    );
    handle.shutdown();
}

#[tokio::test]
async fn live_sse_stream_delivers_view_mode_switched_event() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "sse-1".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();
    let handle = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = handle.addr();

    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = client_http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/sessions/sse-1/events")
        .header(HOST, addr.to_string())
        .body(Full::new(Bytes::new()))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Emit a live view-mode switch while the SSE connection is open.
    let bridge_emit = Arc::clone(&bridge);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = bridge_emit.switch_view_mode("sse-1", ViewMode::GeekTui);
    });

    let mut body = resp.into_body();
    let frame = timeout(Duration::from_secs(3), body.frame())
        .await
        .expect("SSE timeout")
        .expect("stream item")
        .expect("frame ok");
    let text = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
    let json_part = text
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("SSE data line");
    let event: BridgeEvent = serde_json::from_str(json_part).unwrap();
    assert_eq!(
        event,
        BridgeEvent::ViewModeSwitched {
            session_id: "sse-1".to_string(),
            view_mode: ViewMode::GeekTui,
        }
    );
    handle.shutdown();
}

#[tokio::test]
async fn memory_write_and_recall_preserve_kind_and_never_promote_trust() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();

    bridge
        .write_memory(WriteMemoryRequest {
            entry_id: "mem-agent-1".to_string(),
            topic: "architecture".to_string(),
            scope: MemoryScope::Project,
            content: "dual surface hot handoff protocol".to_string(),
            source: "worker-note".to_string(),
            session_id: Some("s1".to_string()),
            recorded_at_ms: 100,
            trust_tier: TrustTier::Agent,
            verified: false,
            tags: vec!["handoff".to_string()],
        })
        .unwrap();

    let hits = bridge
        .recall_memory(&MemoryQuery {
            query: "handoff".to_string(),
            scope: Some(MemoryScope::Project),
            tags: Vec::new(),
            min_trust: None,
            include_superseded: false,
            limit: 5,
            max_total_bytes: None,
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].fragment.kind, SegmentKind::MemoryRecall);
    assert_eq!(hits[0].fragment.trust_tier, TrustTier::Agent);
}

#[tokio::test]
async fn security_rejects_non_loopback_bind_and_path_traversal_session_ids() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();

    let bind_err = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "0.0.0.0".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(bind_err, SomaError::NonLoopbackBindForbidden(_)));

    for bad in ["", "../evil", "a/b", "a\\b", "foo.bar", "space id"] {
        assert!(matches!(
            validate_session_id(bad),
            Err(SomaError::InvalidRequest(_))
        ));
    }

    let req_err = bridge
        .create_session(CreateSessionRequest {
            session_id: "../evil".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap_err();
    assert!(matches!(req_err, SomaError::InvalidRequest(_)));
}

#[tokio::test]
async fn live_turn_without_gateway_config_returns_invalid_request() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "nogw-1".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();
    let err = bridge
        .submit_turn(
            "nogw-1",
            SubmitTurnRequest {
                content: "needs gateway".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: false,
                timestamp_ms: 2,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, SomaError::InvalidRequest(_)));
}

#[test]
fn switch_view_mode_dto_roundtrip() {
    let req = SwitchViewModeRequest {
        view_mode: ViewMode::GeekTui,
    };
    let json = serde_json::to_string(&req).unwrap();
    assert_eq!(json, r#"{"view_mode":"geek_tui"}"#);
    let back: SwitchViewModeRequest = serde_json::from_str(&json).unwrap();
    assert_eq!(back, req);
}

struct MockAxonEngine {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl MockAxonEngine {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(|req: Request<Incoming>| async move {
                        let path = req.uri().path().to_string();
                        let method = req.method().clone();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let resp_json = match (method, path.as_str()) {
                            (Method::GET, "/health") => serde_json::json!({
                                "ok": true,
                                "mode": "rust_daemon",
                                "port": 4771,
                                "pid": 4242,
                                "writerEnabled": true
                            }),
                            (Method::GET, "/api/status") => serde_json::json!({
                                "ok": true,
                                "mode": "rust_daemon",
                                "port": 4771,
                                "pid": 4242,
                                "writerEnabled": true,
                                "activeJobs": 1,
                                "runningJobs": 1,
                                "queuedJobs": 0,
                                "activeMissions": 0,
                                "freeReadonlyIdle": 11,
                                "freeWriterIdle": 11,
                                "healthyFreeWriterIdle": 11,
                                "pool": { "summary": { "readyForDispatch": true } }
                            }),
                            (Method::GET, "/api/jobs") => serde_json::json!({
                                "ok": true,
                                "jobs": [{ "jobId": "job_mock_1", "status": "completed" }]
                            }),
                            (Method::POST, "/mcp") => {
                                let rpc: serde_json::Value = serde_json::from_slice(&body).unwrap();
                                let tool = rpc["params"]["name"].as_str().unwrap_or("");
                                match tool {
                                    "axon_dispatch" => serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": 1,
                                        "result": {
                                            "isError": false,
                                            "structuredContent": {
                                                "ok": true,
                                                "jobId": "job_dispatched_99",
                                                "status": "running"
                                            }
                                        }
                                    }),
                                    "axon_job_status" => serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": 1,
                                        "result": {
                                            "isError": false,
                                            "structuredContent": {
                                                "ok": true,
                                                "job": { "jobId": rpc["params"]["arguments"]["jobId"], "status": "completed" }
                                            }
                                        }
                                    }),
                                    "tool_is_error" => serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": 1,
                                        "result": {
                                            "isError": true,
                                            "content": [{ "type": "text", "text": "policy blocked" }]
                                        }
                                    }),
                                    _ => serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": 1,
                                        "error": { "code": -32601, "message": "method not found" }
                                    }),
                                }
                            }
                            _ => serde_json::json!({ "ok": false }),
                        };
                        let bytes = serde_json::to_vec(&resp_json).unwrap();
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(bytes)))
                                .unwrap(),
                        )
                    });
                    let _ = server_http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });
        Self { addr, task }
    }

    fn config(&self) -> AxonEngineConfig {
        AxonEngineConfig {
            base_url: format!("http://{}", self.addr),
            mcp_token: None,
            timeout_ms: 5000,
        }
    }
}

impl Drop for MockAxonEngine {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[test]
fn engine_config_rejects_non_loopback_and_redacts_token_in_debug() {
    let bad = AxonEngineConfig {
        base_url: "http://192.168.1.5:4771".to_string(),
        mcp_token: Some("dummy-redaction-sample".to_string()),
        timeout_ms: 5000,
    };
    let dbg = format!("{bad:?}");
    assert!(!dbg.contains("dummy-redaction-sample"));
    assert!(dbg.contains("[REDACTED]"));
    assert!(matches!(
        bad.validate(),
        Err(SomaError::NonLoopbackBindForbidden(_))
    ));
}

#[tokio::test]
async fn bridge_proxies_engine_health_status_jobs_and_job_status_over_http() {
    let tmp = TempDir::new().unwrap();
    let engine = MockAxonEngine::start().await;
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: Some(engine.config()),
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let handle = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = handle.addr();

    let (st, health_body) = http_call(addr, Method::GET, "/v1/engine/health", None).await;
    assert_eq!(st, StatusCode::OK);
    let health_json: serde_json::Value = serde_json::from_slice(&health_body).unwrap();
    assert_eq!(health_json["pid"], 4242);
    assert_eq!(health_json["writerEnabled"], true);

    let (st, status_body) = http_call(addr, Method::GET, "/v1/engine/status", None).await;
    assert_eq!(st, StatusCode::OK);
    let status_json: serde_json::Value = serde_json::from_slice(&status_body).unwrap();
    assert_eq!(status_json["freeWriterIdle"], 11);

    let (st, jobs_body) = http_call(addr, Method::GET, "/v1/engine/jobs", None).await;
    assert_eq!(st, StatusCode::OK);
    let jobs_json: serde_json::Value = serde_json::from_slice(&jobs_body).unwrap();
    assert_eq!(jobs_json["jobs"][0]["jobId"], "job_mock_1");

    let (st, job_body) = http_call(addr, Method::GET, "/v1/engine/jobs/job_mock_1", None).await;
    assert_eq!(st, StatusCode::OK);
    let job_json: serde_json::Value = serde_json::from_slice(&job_body).unwrap();
    assert_eq!(job_json["job"]["status"], "completed");

    handle.shutdown();
}

#[tokio::test]
async fn session_dispatch_forwards_to_engine_broadcasts_event_and_records_audit() {
    let tmp = TempDir::new().unwrap();
    let engine = MockAxonEngine::start().await;
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: Some(engine.config()),
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let mut rx = bridge.subscribe();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "eng-1".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();
    let _ = rx.recv().await.unwrap(); // SessionCreated

    let res = bridge
        .dispatch_to_engine(
            "eng-1",
            AxonDispatchParams {
                prompt: "inspect repo".to_string(),
                ..AxonDispatchParams::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(res["jobId"], "job_dispatched_99");

    let ev = timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ev,
        BridgeEvent::EngineDispatched {
            session_id: "eng-1".to_string(),
            job_id: "job_dispatched_99".to_string(),
            role: "readonly".to_string(),
            max_cost_tier: "free_pool".to_string(),
        }
    );
    let audit = bridge.export_audit("eng-1").unwrap();
    assert_eq!(audit.record_count, 2);
}

#[tokio::test]
async fn engine_mcp_error_and_is_error_propagate_cleanly() {
    let engine = MockAxonEngine::start().await;
    let client = AxonEngineClient::new(engine.config()).unwrap();

    let tool_err = client
        .call_mcp_tool("tool_is_error", serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(matches!(tool_err, SomaError::InvalidRequest(_)));

    let rpc_err = client
        .call_mcp_tool("unknown_tool", serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(matches!(rpc_err, SomaError::Io(_)));
}

#[tokio::test]
async fn unconfigured_engine_returns_invalid_request() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    assert!(!bridge.has_engine());
    let err = bridge.engine_status().await.unwrap_err();
    assert!(matches!(err, SomaError::InvalidRequest(_)));
}

#[tokio::test]
async fn runtime_gateway_configure_streams_openai_deltas_over_sse_and_redacts_secrets() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<Incoming>| async move {
                    assert_eq!(req.uri().path(), "/v1/chat/completions");
                    let sse = concat!(
                        "data: {\"model\":\"oai-mock\",\"choices\":[{\"delta\":{\"content\":\"Stream \"}}]}\n\n",
                        "data: {\"model\":\"oai-mock\",\"choices\":[{\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"model\":\"oai-mock\",\"choices\":[],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":8,\"prompt_tokens_details\":{\"cached_tokens\":20}}}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .unwrap(),
                    )
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let mut rx = bridge.subscribe();

    let handle = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = handle.addr();

    let cfg_req = serde_json::json!({
        "provider_id": "mock-oai",
        "endpoint_url": format!("http://{mock_addr}"),
        "default_model": "oai-mock",
        "api_format": "openai_compat",
        "api_key": "ephemeral-secret-test-value",
        "expected_provenance": "simulated_mock_server"
    });
    let dbg_req: crate::ConfigureGatewayRequest = serde_json::from_value(cfg_req.clone()).unwrap();
    assert!(!format!("{dbg_req:?}").contains("ephemeral-secret-test-value"));

    let (st, post_body) = http_call(addr, Method::POST, "/v1/gateway", Some(cfg_req)).await;
    assert_eq!(st, StatusCode::OK);
    let post_text = String::from_utf8_lossy(&post_body);
    assert!(!post_text.contains("ephemeral-secret-test-value"));
    assert!(post_text.contains("\"has_auth\":true"));

    let (st, get_body) = http_call(addr, Method::GET, "/v1/gateway", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&get_body).contains("ephemeral-secret-test-value"));

    let create = serde_json::json!({
        "session_id": "stream-oai",
        "model_id": "axon-default",
        "provider_id": "axon-local",
        "timestamp_ms": 100
    });
    let (st, _) = http_call(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let turn = serde_json::json!({
        "content": "ping stream",
        "dry_run": false,
        "stream": true,
        "timestamp_ms": 101
    });
    let (st, turn_body) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/stream-oai/turns",
        Some(turn),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&turn_body).contains("Stream OK"));

    let mut deltas = Vec::new();
    let mut saw_completed = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            BridgeEvent::TurnDelta { delta, .. } => deltas.push(delta),
            BridgeEvent::TurnCompleted { output_text, .. } => {
                assert_eq!(output_text, "Stream OK");
                saw_completed = true;
            }
            _ => {}
        }
    }
    assert_eq!(deltas, vec!["Stream ", "OK"]);
    assert!(saw_completed);

    handle.shutdown();
    server_task.abort();
}

#[tokio::test]
async fn paginated_records_endpoint_returns_bounded_windows_and_has_more() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let handle = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = handle.addr();

    let create = serde_json::json!({
        "session_id": "page-1",
        "model_id": "m",
        "provider_id": "p",
        "timestamp_ms": 1
    });
    http_call(addr, Method::POST, "/v1/sessions", Some(create)).await;

    for i in 1..=5u64 {
        let turn = serde_json::json!({
            "content": format!("msg {i}"),
            "dry_run": true,
            "timestamp_ms": 10 + i
        });
        let (st, _) = http_call(addr, Method::POST, "/v1/sessions/page-1/turns", Some(turn)).await;
        assert_eq!(st, StatusCode::OK);
    }

    let (st, body1) = http_call(
        addr,
        Method::GET,
        "/v1/sessions/page-1/records?limit=2",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let page1: crate::RolloutPage = serde_json::from_slice(&body1).unwrap();
    assert_eq!(page1.total_records, 6);
    assert_eq!(page1.records.len(), 2);
    assert!(page1.has_more);
    let before = page1.oldest_seq.unwrap();

    let (st, body2) = http_call(
        addr,
        Method::GET,
        &format!("/v1/sessions/page-1/records?before_seq={before}&limit=2"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let page2: crate::RolloutPage = serde_json::from_slice(&body2).unwrap();
    assert_eq!(page2.records.len(), 2);
    assert!(page2.records.iter().all(|r| r.seq < before));
    assert!(page2.has_more);

    handle.shutdown();
}

#[test]
fn gateway_clear_resets_runtime_gateway_status() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    assert!(!bridge.gateway_status().configured);

    let set = bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            provider_id: Some("local".to_string()),
            endpoint_url: Some("http://127.0.0.1:11434".to_string()),
            default_model: Some("qwen3:8b".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            ..Default::default()
        })
        .unwrap();
    assert!(set.configured);
    assert!(!set.has_auth);

    let cleared = bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            clear: true,
            ..Default::default()
        })
        .unwrap();
    assert!(!cleared.configured);
}

#[test]
fn workspace_ops_reads_searches_and_blocks_path_traversal() {
    let tmp = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("alpha.txt"), "hello world\nneedle line\n").unwrap();
    std::fs::create_dir_all(ws.path().join("sub")).unwrap();
    std::fs::write(ws.path().join("sub/beta.rs"), "fn demo() {}\n").unwrap();

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "ws-1".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let ls = bridge
        .invoke_tool(
            "ws-1",
            crate::InvokeToolRequest {
                tool_name: "list_files".to_string(),
                arguments: serde_json::json!({}),
                timestamp_ms: 2,
            },
        )
        .unwrap();
    assert_eq!(ls.status, "executed");
    let ls_preview = ls.result.unwrap().output["preview"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(ls_preview.contains("alpha.txt"));
    assert!(ls_preview.contains("sub/beta.rs"));

    let rd = bridge
        .invoke_tool(
            "ws-1",
            crate::InvokeToolRequest {
                tool_name: "read_file".to_string(),
                arguments: serde_json::json!({ "path": "alpha.txt", "start_line": 2, "end_line": 2 }),
                timestamp_ms: 3,
            },
        )
        .unwrap();
    assert_eq!(
        rd.result.unwrap().output["preview"].as_str(),
        Some("needle line")
    );

    let grep = bridge
        .invoke_tool(
            "ws-1",
            crate::InvokeToolRequest {
                tool_name: "search_text".to_string(),
                arguments: serde_json::json!({ "query": "needle" }),
                timestamp_ms: 4,
            },
        )
        .unwrap();
    assert!(
        grep.result.unwrap().output["preview"]
            .as_str()
            .unwrap()
            .contains("alpha.txt:2: needle line")
    );

    let escape = bridge
        .invoke_tool(
            "ws-1",
            crate::InvokeToolRequest {
                tool_name: "read_file".to_string(),
                arguments: serde_json::json!({ "path": "../outside.txt" }),
                timestamp_ms: 5,
            },
        )
        .unwrap();
    let escape_res = escape.result.unwrap();
    assert!(!escape_res.ok);
    assert!(escape_res.error.unwrap_or_default().contains("traversal"));
}

#[tokio::test]
async fn mutating_write_file_requires_approval_shows_diff_and_applies_only_after_approve() {
    let tmp = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let target = ws.path().join("hello.txt");
    std::fs::write(&target, "line1\nold_value\n").unwrap();

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    let mut rx = bridge.subscribe();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "appr-1".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let pending = bridge
        .invoke_tool(
            "appr-1",
            crate::InvokeToolRequest {
                tool_name: "write_file".to_string(),
                arguments: serde_json::json!({
                    "path": "hello.txt",
                    "content": "line1\nnew_value\n"
                }),
                timestamp_ms: 2,
            },
        )
        .unwrap();
    assert_eq!(pending.status, "approval_required");
    let appr = pending.approval.expect("approval item");
    let diff = appr.unified_diff.expect("unified diff");
    assert!(diff.contains("-old_value"));
    assert!(diff.contains("+new_value"));
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "line1\nold_value\n",
        "file must stay untouched before approval"
    );

    let done = bridge
        .resolve_approval(
            "appr-1",
            &appr.approval_id,
            crate::ResolveApprovalRequest {
                approve: true,
                reason: Some("looks good".to_string()),
                continue_turn: None,
                timestamp_ms: 3,
            },
        )
        .await
        .unwrap();
    assert_eq!(done.status, "executed");
    assert!(done.result.unwrap().ok);
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "line1\nnew_value\n"
    );
    assert!(bridge.list_approvals("appr-1").unwrap().is_empty());

    let mut saw_req = false;
    let mut saw_res = false;
    let mut saw_fin = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            BridgeEvent::ApprovalRequested { .. } => saw_req = true,
            BridgeEvent::ApprovalResolved { approved: true, .. } => saw_res = true,
            BridgeEvent::ToolCallFinished { ok: true, .. } => saw_fin = true,
            _ => {}
        }
    }
    assert!(saw_req && saw_res && saw_fin);
}

#[tokio::test]
async fn rejected_approval_leaves_workspace_untouched_and_records_audit() {
    let tmp = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let target = ws.path().join("keep.txt");
    std::fs::write(&target, "original\n").unwrap();

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "rej-1".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let pending = bridge
        .invoke_tool(
            "rej-1",
            crate::InvokeToolRequest {
                tool_name: "write_file".to_string(),
                arguments: serde_json::json!({ "path": "keep.txt", "content": "overwritten\n" }),
                timestamp_ms: 2,
            },
        )
        .unwrap();
    let appr_id = pending.approval.unwrap().approval_id;
    let rejected = bridge
        .resolve_approval(
            "rej-1",
            &appr_id,
            crate::ResolveApprovalRequest {
                approve: false,
                reason: Some("unsafe".to_string()),
                continue_turn: None,
                timestamp_ms: 3,
            },
        )
        .await
        .unwrap();
    assert_eq!(rejected.status, "rejected");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "original\n");
    assert!(bridge.list_approvals("rej-1").unwrap().is_empty());
}

#[tokio::test]
async fn live_openai_tool_call_queues_approval_without_silent_mutation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|_req: Request<Incoming>| async move {
                    let sse = concat!(
                        "data: {\"model\":\"oai-tc\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_live_1\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"agent.txt\\\",\\\"content\\\":\\\"from agent\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "text/event-stream")
                            .body(Full::new(Bytes::from(sse)))
                            .unwrap(),
                    )
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            provider_id: Some("mock-tc".to_string()),
            endpoint_url: Some(format!("http://{mock_addr}")),
            default_model: Some("oai-tc".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "live-tc".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "mock-tc".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let _ = bridge
        .submit_turn(
            "live-tc",
            SubmitTurnRequest {
                content: "create agent.txt".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                timestamp_ms: 2,
            },
        )
        .await
        .unwrap();

    assert!(!ws.path().join("agent.txt").exists());
    let pending = bridge.list_approvals("live-tc").unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].call.tool_name, "write_file");
    assert!(
        pending[0]
            .unified_diff
            .as_deref()
            .unwrap_or("")
            .contains("+from agent")
    );
    assert!(pending[0].origin_from_llm);
    server_task.abort();
}

#[test]
fn run_command_succeeds_fast_and_hard_kills_on_timeout() {
    let ws = TempDir::new().unwrap();
    let ops = crate::LocalWorkspaceOps::new(ws.path().to_path_buf()).unwrap();

    let fast = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "cmd-fast".to_string(),
                tool_name: "run_command".to_string(),
                arguments: serde_json::json!({
                    "command": "echo hello_soma",
                    "timeout_ms": 5000
                }),
                access_mode: axon_protocol::ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            4_096,
        )
        .unwrap();
    assert!(fast.ok);
    assert!(fast.output_preview.contains("hello_soma"));
    assert!(fast.error.is_none());

    let slow_cmd = if cfg!(windows) {
        "Start-Sleep -Seconds 15"
    } else {
        "sleep 15"
    };
    let started = std::time::Instant::now();
    let timed_out = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "cmd-slow".to_string(),
                tool_name: "run_command".to_string(),
                arguments: serde_json::json!({
                    "command": slow_cmd,
                    "timeout_ms": 400
                }),
                access_mode: axon_protocol::ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            4_096,
        )
        .unwrap();
    let elapsed = started.elapsed();
    assert!(!timed_out.ok);
    assert!(
        elapsed.as_secs_f32() < 6.0,
        "expected hard kill within 6s, got {elapsed:?}"
    );
    assert!(
        timed_out
            .error
            .as_deref()
            .unwrap_or("")
            .contains("timed out")
    );
}

#[tokio::test]
async fn auto_readonly_tool_loop_feeds_result_back_to_llm() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    let call_count = Arc::new(AtomicUsize::new(0));
    let seen_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let c_clone = Arc::clone(&call_count);
    let b_clone = Arc::clone(&seen_bodies);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let c = Arc::clone(&c_clone);
            let b = Arc::clone(&b_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let c = Arc::clone(&c);
                    let b = Arc::clone(&b);
                    async move {
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        b.lock()
                            .await
                            .push(String::from_utf8_lossy(&bytes).into_owned());
                        let n = c.fetch_add(1, Ordering::SeqCst);
                        let sse = if n == 0 {
                            concat!(
                                "data: {\"model\":\"oai-loop\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_rd_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"secret_note.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                                "data: [DONE]\n\n"
                            )
                        } else {
                            concat!(
                                "data: {\"model\":\"oai-loop\",\"choices\":[{\"delta\":{\"content\":\"Found marker: SOMA_TOKEN_42\"},\"finish_reason\":\"stop\"}]}\n\n",
                                "data: {\"model\":\"oai-loop\",\"choices\":[],\"usage\":{\"prompt_tokens\":60,\"completion_tokens\":10}}\n\n",
                                "data: [DONE]\n\n"
                            )
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap(),
                        )
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("secret_note.txt"), "SOMA_TOKEN_42\n").unwrap();

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            provider_id: Some("mock-loop".to_string()),
            endpoint_url: Some(format!("http://{mock_addr}")),
            default_model: Some("oai-loop".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "loop-ro".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "mock-loop".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let outcome = bridge
        .submit_turn(
            "loop-ro",
            SubmitTurnRequest {
                content: "read secret_note.txt".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                timestamp_ms: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(call_count.load(Ordering::SeqCst), 2);
    assert_eq!(
        outcome.output_text.as_deref(),
        Some("Found marker: SOMA_TOKEN_42")
    );
    let bodies = seen_bodies.lock().await;
    assert_eq!(bodies.len(), 2);
    assert!(
        bodies[1].contains("SOMA_TOKEN_42"),
        "second LLM request must contain tool output"
    );
    assert!(bodies[1].contains("ToolOutput"));
    server_task.abort();
}

#[tokio::test]
async fn mutating_approval_and_rejection_automatically_continue_llm_turn() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    let call_count = Arc::new(AtomicUsize::new(0));
    let seen_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let c_clone = Arc::clone(&call_count);
    let b_clone = Arc::clone(&seen_bodies);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let c = Arc::clone(&c_clone);
            let b = Arc::clone(&b_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let c = Arc::clone(&c);
                    let b = Arc::clone(&b);
                    async move {
                        let bytes = req.into_body().collect().await.unwrap().to_bytes();
                        b.lock()
                            .await
                            .push(String::from_utf8_lossy(&bytes).into_owned());
                        let n = c.fetch_add(1, Ordering::SeqCst);
                        let sse = match n {
                            0 => concat!(
                                "data: {\"model\":\"oai-appr\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_wr_1\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"note.txt\\\",\\\"content\\\":\\\"approved text\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                                "data: [DONE]\n\n"
                            ),
                            1 => concat!(
                                "data: {\"model\":\"oai-appr\",\"choices\":[{\"delta\":{\"content\":\"File updated after approval.\"},\"finish_reason\":\"stop\"}]}\n\n",
                                "data: [DONE]\n\n"
                            ),
                            2 => concat!(
                                "data: {\"model\":\"oai-appr\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_wr_2\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"blocked.txt\\\",\\\"content\\\":\\\"nope\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                                "data: [DONE]\n\n"
                            ),
                            _ => concat!(
                                "data: {\"model\":\"oai-appr\",\"choices\":[{\"delta\":{\"content\":\"Understood, cancelled.\"},\"finish_reason\":\"stop\"}]}\n\n",
                                "data: [DONE]\n\n"
                            ),
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap(),
                        )
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    let mut rx = bridge.subscribe();
    bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            provider_id: Some("mock-appr".to_string()),
            endpoint_url: Some(format!("http://{mock_addr}")),
            default_model: Some("oai-appr".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "appr-cont".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "mock-appr".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    // Case 1: approve -> writes file and continues turn
    let _ = bridge
        .submit_turn(
            "appr-cont",
            SubmitTurnRequest {
                content: "write note.txt".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                timestamp_ms: 2,
            },
        )
        .await
        .unwrap();
    assert!(!ws.path().join("note.txt").exists());
    let appr1 = bridge.list_approvals("appr-cont").unwrap().pop().unwrap();
    assert!(appr1.origin_from_llm);
    let res1 = bridge
        .resolve_approval(
            "appr-cont",
            &appr1.approval_id,
            crate::ResolveApprovalRequest {
                approve: true,
                reason: None,
                continue_turn: None,
                timestamp_ms: 3,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.path().join("note.txt")).unwrap(),
        "approved text"
    );
    assert_eq!(
        res1.continuation
            .as_ref()
            .and_then(|c| c.output_text.as_deref()),
        Some("File updated after approval.")
    );
    let mut saw_completed_after_approve = false;
    while let Ok(ev) = rx.try_recv() {
        if let BridgeEvent::TurnCompleted { output_text, .. } = ev
            && output_text == "File updated after approval."
        {
            saw_completed_after_approve = true;
        }
    }
    assert!(saw_completed_after_approve);

    // Case 2: reject -> leaves blocked.txt absent and feeds rejection back to LLM
    let _ = bridge
        .submit_turn(
            "appr-cont",
            SubmitTurnRequest {
                content: "write blocked.txt".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                timestamp_ms: 4,
            },
        )
        .await
        .unwrap();
    let appr2 = bridge.list_approvals("appr-cont").unwrap().pop().unwrap();
    let res2 = bridge
        .resolve_approval(
            "appr-cont",
            &appr2.approval_id,
            crate::ResolveApprovalRequest {
                approve: false,
                reason: Some("no thanks".to_string()),
                continue_turn: None,
                timestamp_ms: 5,
            },
        )
        .await
        .unwrap();
    assert!(!ws.path().join("blocked.txt").exists());
    assert_eq!(
        res2.continuation
            .as_ref()
            .and_then(|c| c.output_text.as_deref()),
        Some("Understood, cancelled.")
    );

    // Case 3: manual invoke_tool approval does NOT call LLM unexpectedly
    let before_manual = call_count.load(Ordering::SeqCst);
    let manual = bridge
        .invoke_tool(
            "appr-cont",
            crate::InvokeToolRequest {
                tool_name: "write_file".to_string(),
                arguments: serde_json::json!({ "path": "manual.txt", "content": "ok" }),
                timestamp_ms: 6,
            },
        )
        .unwrap()
        .approval
        .unwrap();
    assert!(!manual.origin_from_llm);
    let manual_res = bridge
        .resolve_approval(
            "appr-cont",
            &manual.approval_id,
            crate::ResolveApprovalRequest {
                approve: true,
                reason: None,
                continue_turn: None,
                timestamp_ms: 7,
            },
        )
        .await
        .unwrap();
    assert!(manual_res.continuation.is_none());
    assert_eq!(call_count.load(Ordering::SeqCst), before_manual);

    let bodies = seen_bodies.lock().await;
    assert!(bodies[3].contains("no thanks"));
    server_task.abort();
}

#[tokio::test]
async fn infinite_tool_loop_stops_at_max_auto_rounds() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let call_count = Arc::new(AtomicUsize::new(0));
    let c_clone = Arc::clone(&call_count);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let c = Arc::clone(&c_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let c = Arc::clone(&c);
                    async move {
                        let idx = c.fetch_add(1, Ordering::SeqCst);
                        let sse = format!(
                            "data: {{\"model\":\"oai-inf\",\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_inf_{idx}\",\"function\":{{\"name\":\"list_files\",\"arguments\":\"{{}}\"}}}}]}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                        );
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap(),
                        )
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            provider_id: Some("mock-inf".to_string()),
            endpoint_url: Some(format!("http://{mock_addr}")),
            default_model: Some("oai-inf".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "inf-1".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "mock-inf".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let _ = bridge
        .submit_turn(
            "inf-1",
            SubmitTurnRequest {
                content: "loop forever".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                timestamp_ms: 2,
            },
        )
        .await
        .unwrap();
    // 1 initial round + 4 auto tool follow-up rounds = 5 total requests.
    assert_eq!(call_count.load(Ordering::SeqCst), 5);
    server_task.abort();
}

#[test]
fn extension_contract_v1_golden_fixtures_ratchet_and_fault_isolation() {
    let dir = TempDir::new().unwrap();
    let ext_dir = dir.path().join("extensions");

    let minimal: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/extensions/valid_minimal_v1.json")).unwrap();
    let full_future: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/extensions/valid_full_v1_with_future_fields.json"
    ))
    .unwrap();
    let unsupported_cap: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/extensions/unsupported_capability_v1.json"
    ))
    .unwrap();
    let major_v99: serde_json::Value = serde_json::from_str(include_str!(
        "../fixtures/extensions/unsupported_major_v99.json"
    ))
    .unwrap();

    // Pre-seed broken raw JSON directly on disk.
    let broken_dir = ext_dir.join("broken-ext");
    std::fs::create_dir_all(&broken_dir).unwrap();
    std::fs::write(
        broken_dir.join("soma-extension.json"),
        include_str!("../fixtures/extensions/broken_json.json"),
    )
    .unwrap();

    let mut reg = crate::ExtensionRegistry::open(ext_dir).unwrap();
    let v_min = reg
        .install(crate::InstallExtensionRequest {
            manifest: minimal,
            enable: true,
            timestamp_ms: 1,
        })
        .unwrap();
    assert_eq!(v_min.health, crate::ExtensionHealth::Active);

    let v_full = reg
        .install(crate::InstallExtensionRequest {
            manifest: full_future,
            enable: true,
            timestamp_ms: 2,
        })
        .unwrap();
    assert_eq!(v_full.health, crate::ExtensionHealth::Active);
    let initial_scope = v_full.active_scope.as_ref().unwrap().scope_id;

    let v_cap = reg
        .install(crate::InstallExtensionRequest {
            manifest: unsupported_cap,
            enable: true,
            timestamp_ms: 3,
        })
        .unwrap();
    assert_eq!(v_cap.health, crate::ExtensionHealth::Incompatible);
    assert!(!v_cap.enabled);

    let v_v99 = reg
        .install(crate::InstallExtensionRequest {
            manifest: major_v99,
            enable: true,
            timestamp_ms: 4,
        })
        .unwrap();
    assert_eq!(v_v99.health, crate::ExtensionHealth::Incompatible);
    assert!(!v_v99.enabled);

    // Reload keeps healthy extensions intact and preserves scope_id.
    let overview = reg.reload();
    assert_eq!(overview.contract_version, 1);
    let find = |id: &str| {
        overview
            .extensions
            .iter()
            .find(|e| e.id == id)
            .unwrap()
            .clone()
    };
    assert_eq!(find("broken-ext").health, crate::ExtensionHealth::Degraded);
    assert_eq!(find("minimal-v1").health, crate::ExtensionHealth::Active);
    assert_eq!(
        find("future-compat-v1").active_scope.unwrap().scope_id,
        initial_scope
    );

    // Forbidden capability rejected cleanly into Incompatible.
    let forbidden = reg
        .install(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "evil-ext",
                "name": "Evil",
                "version": "1.0.0",
                "required_capabilities": ["bypass.approval"]
            }),
            enable: true,
            timestamp_ms: 5,
        })
        .unwrap();
    assert_eq!(forbidden.health, crate::ExtensionHealth::Incompatible);
    assert!(reg.toggle("evil-ext", true, 6).is_err());

    // Skill fragments injected strictly as Developer + Tool, removed on disable.
    let frags = reg.active_skill_fragments();
    assert_eq!(frags.len(), 1);
    assert_eq!(frags[0].kind, axon_protocol::SegmentKind::Developer);
    assert_eq!(frags[0].trust_tier, axon_protocol::TrustTier::Tool);
    assert!(frags[0].content.contains("Concise Rust Review"));

    let disabled = reg.toggle("future-compat-v1", false, 7).unwrap();
    assert_eq!(disabled.health, crate::ExtensionHealth::Disabled);
    assert!(disabled.active_scope.is_none());
    assert!(reg.active_skill_fragments().is_empty());
}

#[tokio::test]
async fn extensions_http_crud_and_skill_injection_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let handle = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = handle.addr();

    let (st, list_body) = http_call(addr, Method::GET, "/v1/extensions", None).await;
    assert_eq!(st, StatusCode::OK);
    let ov: crate::ExtensionsOverview = serde_json::from_slice(&list_body).unwrap();
    assert_eq!(ov.contract_version, 1);

    let install_payload = serde_json::json!({
        "manifest": {
            "manifest_version": 1,
            "id": "rust-review-helper",
            "name": "Rust Review Helper",
            "version": "1.0.0",
            "required_capabilities": ["skills.v1"],
            "skills": [{
                "id": "minimal-diff",
                "title": "Minimal Diff",
                "prompt_fragment": "Keep changes tightly scoped and test regressions."
            }]
        },
        "enable": true,
        "timestamp_ms": 10
    });
    let (st, inst_body) = http_call(
        addr,
        Method::POST,
        "/v1/extensions/install",
        Some(install_payload),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(String::from_utf8_lossy(&inst_body).contains("\"active\""));

    let (st, _) = http_call(
        addr,
        Method::POST,
        "/v1/sessions",
        Some(serde_json::json!({
            "session_id": "ext-sess",
            "model_id": "m",
            "provider_id": "p",
            "timestamp_ms": 11
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, turn_body) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/ext-sess/turns",
        Some(serde_json::json!({
            "content": "hello",
            "dry_run": true,
            "timestamp_ms": 12
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&turn_body).contains("Minimal Diff"));

    let (st, tog_body) = http_call(
        addr,
        Method::POST,
        "/v1/extensions/rust-review-helper/toggle",
        Some(serde_json::json!({ "enabled": false, "timestamp_ms": 13 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&tog_body).contains("\"disabled\""));

    let (st, _) = http_call(addr, Method::POST, "/v1/extensions/reload", None).await;
    assert_eq!(st, StatusCode::OK);

    let (st, _) = http_call(
        addr,
        Method::DELETE,
        "/v1/extensions/rust-review-helper",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, list_after) = http_call(addr, Method::GET, "/v1/extensions", None).await;
    assert_eq!(st, StatusCode::OK);
    let ov_after: crate::ExtensionsOverview = serde_json::from_slice(&list_after).unwrap();
    assert!(ov_after.extensions.is_empty());

    handle.shutdown();
}
