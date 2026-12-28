use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axon_budget::BudgetLimits;
use axon_gateway::{GatewayConfig, ProviderAuth};
use axon_memory::{MemoryQuery, MemoryScope};
use axon_protocol::{SegmentKind, SessionMode, TrustTier, UsageProvenance};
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
                            assert_eq!(req.uri().path(), "/v1/chat/completions");
                            hits_inner.fetch_add(1, Ordering::SeqCst);
                            let _body = req.into_body().collect().await.unwrap().to_bytes();
                            let sse = concat!(
                                "data: {\"model\":\"mock-model\",\"choices\":[{\"delta\":{\"content\":\"mock-soma-reply\"},\"finish_reason\":\"stop\"}]}\n\n",
                                "data: {\"model\":\"mock-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20,\"prompt_tokens_details\":{\"cached_tokens\":60}}}\n\n",
                                "data: [DONE]\n\n"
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
                max_tool_rounds: None,
                timestamp_ms: 1001,
                attachment_ids: Vec::new(),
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
                max_tool_rounds: None,
                timestamp_ms: 1002,
                attachment_ids: Vec::new(),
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
                max_tool_rounds: None,
                timestamp_ms: 3,
                attachment_ids: Vec::new(),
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
                    max_tool_rounds: None,
                    timestamp_ms: 11,
                    attachment_ids: Vec::new(),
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
    assert_eq!(h_json["license"], "LicenseRef-MITNC-1.1");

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
    let bridge = SessionBridge::open_without_env_discovery(BridgeConfig {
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
                max_tool_rounds: None,
                timestamp_ms: 2,
                attachment_ids: Vec::new(),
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
        base_url: "http://203.0.113.5:4771".to_string(),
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
    let bridge = SessionBridge::open_without_env_discovery(BridgeConfig {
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
        Some("// alpha.txt (lines 2..=2 of 2)\nL2: needle line")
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
                scope: crate::ApprovalScope::Once,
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
                scope: crate::ApprovalScope::Once,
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
                max_tool_rounds: None,
                timestamp_ms: 2,
                attachment_ids: Vec::new(),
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
    ops.configure_sandbox(
        crate::SandboxProfile::WorkspaceStandard,
        false,
        crate::sandbox::ManagedSandboxConfig::disabled(),
    );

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

    let slow_cmd = if cfg!(windows)
        && crate::sandbox::detect_windows_shell() == crate::sandbox::WindowsShellBackend::CmdExe
    {
        "for /L %i in (1,1,99999999) do @rem"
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
                max_tool_rounds: None,
                timestamp_ms: 2,
                attachment_ids: Vec::new(),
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
    assert!(bodies[1].contains("\"role\":\"tool\"") && bodies[1].contains("\"tool_call_id\""));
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
                max_tool_rounds: None,
                timestamp_ms: 2,
                attachment_ids: Vec::new(),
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
                scope: crate::ApprovalScope::Once,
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
                max_tool_rounds: None,
                timestamp_ms: 4,
                attachment_ids: Vec::new(),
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
                scope: crate::ApprovalScope::Once,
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
                scope: crate::ApprovalScope::Once,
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
                max_tool_rounds: None,
                timestamp_ms: 2,
                attachment_ids: Vec::new(),
            },
        )
        .await
        .unwrap();
    // 1 initial round + 3 auto tool follow-up rounds = 4 total requests (doom-loop guard stops spinning calls at 4).
    assert_eq!(call_count.load(Ordering::SeqCst), 4);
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

const TEST_MCP_SERVER_PY: &str = r#"
import json
import os
import sys
import time

HANG_INIT = "--hang-init" in sys.argv

def send(obj):
    data = (json.dumps(obj, ensure_ascii=False) + "\n").encode("utf-8")
    sys.stdout.buffer.write(data)
    sys.stdout.buffer.flush()

TOOLS = [
    {
        "name": "echo",
        "description": "Read-only echo tool",
        "inputSchema": {
            "type": "object",
            "properties": {"message": {"type": "string"}},
            "required": ["message"]
        },
        "annotations": {"readOnlyHint": True}
    },
    {
        "name": "large_output",
        "description": "Returns >4KiB output to verify offload",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True}
    },
    {
        "name": "destructive_echo",
        "description": "Tool with destructiveHint must force approval",
        "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}},
        "annotations": {"destructiveHint": True}
    },
    {
        "name": "mutate_file",
        "description": "Creates a marker file when actually invoked",
        "inputSchema": {
            "type": "object",
            "properties": {"marker_path": {"type": "string"}},
            "required": ["marker_path"]
        }
    },
    {
        "name": "hang_call",
        "description": "Sleeps to trigger timeout hard kill",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True}
    },
    {
        "name": "env_dump",
        "description": "Dumps current process environment as JSON",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True}
    },
    {
        "name": "secret_echo",
        "description": "Returns fake secrets to test L0 redaction",
        "inputSchema": {"type": "object", "properties": {}},
        "annotations": {"readOnlyHint": True}
    }
]

while True:
    raw = sys.stdin.buffer.readline()
    if not raw:
        break
    line = raw.decode("utf-8", errors="replace").strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if req_id is None:
        continue

    if method == "initialize":
        if HANG_INIT:
            time.sleep(30)
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "py-test-mcp", "version": "1.0.0"}
            }
        })
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"tools": TOOLS}})
    elif method == "tools/call":
        name = params.get("name")
        args = params.get("arguments") or {}
        if name == "echo":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": "echo:" + str(args.get("message", ""))}]}
            })
        elif name == "large_output":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": "L" * 5200}]}
            })
        elif name == "destructive_echo":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": "destructive:" + str(args.get("msg", ""))}]}
            })
        elif name == "mutate_file":
            path = args["marker_path"]
            with open(path, "w", encoding="utf-8") as f:
                f.write("mutated-by-mcp")
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": "wrote:" + path}]}
            })
        elif name == "hang_call":
            time.sleep(30)
        elif name == "env_dump":
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": json.dumps(dict(os.environ))}]}
            })
        elif name == "secret_echo":
            fake_key = "sk" + "-" + "test0000redaction0000abcd"
            fake_bearer = "Bearer " + "demo_token_value_999"
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {"content": [{"type": "text", "text": f"key={fake_key} auth={fake_bearer}"}]}
            })
        else:
            send({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32601, "message": "unknown tool"}
            })
    else:
        send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "unknown method"}})
"#;

fn write_test_mcp_script(dir: &std::path::Path, file_name: &str) -> String {
    let path = dir.join(file_name);
    std::fs::write(&path, TEST_MCP_SERVER_PY).unwrap();
    path.to_string_lossy().to_string()
}

fn is_os_pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .expect("tasklist command");
        let text = String::from_utf8_lossy(&out.stdout);
        let needle = format!("\"{pid}\"");
        text.lines().any(|line| line.contains(&needle))
    }
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let Ok(out) = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "stat="])
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let stat = String::from_utf8_lossy(&out.stdout);
        let trimmed = stat.trim();
        !trimmed.is_empty() && !trimmed.starts_with('Z')
    }
}

async fn wait_for_pid_exit(pid: u32) {
    for _ in 0..40 {
        if !is_os_pid_alive(pid) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("expected MCP subprocess PID {pid} to exit, but it is still alive");
}

#[tokio::test]
async fn mcp_stdio_handshake_discovery_and_tools_endpoint() {
    let tmp = TempDir::new().unwrap();
    let script = write_test_mcp_script(tmp.path(), "mcp_srv.py");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().join("data"),
        workspace_root: Some(tmp.path().to_path_buf()),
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

    let install_payload = serde_json::json!({
        "manifest": {
            "manifest_version": 1,
            "id": "py-demo",
            "name": "Python MCP Demo",
            "version": "1.0.0",
            "required_capabilities": ["mcp.stdio.v1"],
            "mcp_servers": [{
                "name": "srv",
                "command": "python",
                "args": ["-u", script],
                "read_only_hint": true
            }]
        },
        "enable": true,
        "timestamp_ms": 1
    });
    let (st, inst_body) = http_call(
        addr,
        Method::POST,
        "/v1/extensions/install",
        Some(install_payload),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let inst_view: crate::ExtensionRecordView = serde_json::from_slice(&inst_body).unwrap();
    assert_eq!(inst_view.health, crate::ExtensionHealth::Active);
    assert_eq!(
        inst_view.mcp_runtime_status,
        Some(crate::McpRuntimeStatus::Running)
    );
    assert!(inst_view.mcp_tools_count >= 5);
    assert!(
        inst_view
            .mcp_tools
            .contains(&"ext.py-demo.srv.echo".to_string())
    );

    let (st, tools_body) = http_call(addr, Method::GET, "/v1/tools", None).await;
    assert_eq!(st, StatusCode::OK);
    let ov: crate::ToolsOverview = serde_json::from_slice(&tools_body).unwrap();
    let echo_entry = ov
        .tools
        .iter()
        .find(|t| t.name == "ext.py-demo.srv.echo")
        .expect("discovered echo tool in /v1/tools");
    assert_eq!(
        echo_entry.access_mode,
        axon_protocol::ToolAccessMode::ReadOnly
    );
    let destructive_entry = ov
        .tools
        .iter()
        .find(|t| t.name == "ext.py-demo.srv.destructive_echo")
        .expect("discovered destructive_echo tool");
    assert_eq!(
        destructive_entry.access_mode,
        axon_protocol::ToolAccessMode::Mutating
    );
    let src = ov
        .tool_sources
        .iter()
        .find(|s| s.tool_name == "ext.py-demo.srv.echo")
        .expect("tool_sources descriptor");
    assert_eq!(src.source_kind, "mcp_extension");
    assert_eq!(src.extension_id.as_deref(), Some("py-demo"));
    assert_eq!(src.server_name.as_deref(), Some("srv"));
    assert_eq!(src.remote_tool_name.as_deref(), Some("echo"));

    handle.shutdown();
}

#[tokio::test]
async fn mcp_stdio_readonly_auto_tool_loop_and_offload() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let call_count = Arc::new(AtomicUsize::new(0));
    let seen_bodies = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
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
                            .push(String::from_utf8_lossy(&bytes).to_string());
                        let step = c.fetch_add(1, Ordering::SeqCst);
                        let sse = if step == 0 {
                            "data: {\"model\":\"oai-mcp\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_mcp_1\",\"function\":{\"name\":\"ext.py-ro.srv.echo\",\"arguments\":\"{\\\"message\\\":\\\"ping42\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
                        } else {
                            "data: {\"model\":\"oai-mcp\",\"choices\":[{\"delta\":{\"content\":\"MCP returned ping42\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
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
    let script = write_test_mcp_script(tmp.path(), "mcp_ro.py");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().join("data"),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "py-ro",
                "name": "Python RO",
                "version": "1.0.0",
                "required_capabilities": ["mcp.stdio.v1"],
                "mcp_servers": [{
                    "name": "srv",
                    "command": "python",
                    "args": ["-u", script],
                    "read_only_hint": true
                }]
            }),
            enable: true,
            timestamp_ms: 1,
        })
        .unwrap();
    bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            provider_id: Some("mock-oai".to_string()),
            endpoint_url: Some(format!("http://{mock_addr}")),
            default_model: Some("oai-mcp".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "mcp-ro-s".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "mock-oai".to_string(),
            timestamp_ms: 2,
        })
        .unwrap();

    bridge.set_tool_loading_mode(crate::ToolLoadingMode::Full);
    let out = bridge
        .submit_turn(
            "mcp-ro-s",
            SubmitTurnRequest {
                content: "call echo".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: None,
                timestamp_ms: 3,
                attachment_ids: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(out.output_text.as_deref(), Some("MCP returned ping42"));
    assert_eq!(call_count.load(Ordering::SeqCst), 2);
    let bodies = seen_bodies.lock().await;
    assert!(bodies[0].contains("ext.py-ro.srv.echo"));
    assert!(bodies[1].contains("echo:ping42"));

    // Large output (>4 KiB) automatically offloaded to ResultStore.
    let large = bridge
        .invoke_tool_async(
            "mcp-ro-s",
            crate::InvokeToolRequest {
                tool_name: "ext.py-ro.srv.large_output".to_string(),
                arguments: serde_json::json!({}),
                timestamp_ms: 4,
            },
        )
        .await
        .unwrap();
    assert_eq!(large.status, "executed");
    let handle_ref = large.offloaded_handle.expect("expected offload handle");
    assert_eq!(handle_ref.byte_len, 5200);

    // L0 secret redaction on MCP output.
    let secret = bridge
        .invoke_tool_async(
            "mcp-ro-s",
            crate::InvokeToolRequest {
                tool_name: "ext.py-ro.srv.secret_echo".to_string(),
                arguments: serde_json::json!({}),
                timestamp_ms: 5,
            },
        )
        .await
        .unwrap();
    let preview = secret
        .result
        .unwrap()
        .output
        .get("preview")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    assert!(!preview.contains("test0000redaction0000abcd"));
    assert!(!preview.contains("demo_token_value_999"));
    assert!(preview.contains("[REDACTED]"));

    server_task.abort();
}

#[tokio::test]
async fn mcp_stdio_mutating_requires_approval_before_subprocess_call() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = TempDir::new().unwrap();
    let script = write_test_mcp_script(tmp.path(), "mcp_mut.py");
    let marker = tmp.path().join("marker.txt");
    let marker_str = marker.to_string_lossy().to_string();
    let marker_for_srv = marker_str.clone();

    let call_count = Arc::new(AtomicUsize::new(0));
    let c_clone = Arc::clone(&call_count);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let c = Arc::clone(&c_clone);
            let m = marker_for_srv.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let c = Arc::clone(&c);
                    let m = m.clone();
                    async move {
                        let step = c.fetch_add(1, Ordering::SeqCst);
                        let sse = if step == 0 {
                            let args = serde_json::json!({"marker_path": m}).to_string();
                            let args_escaped = serde_json::to_string(&args).unwrap();
                            format!(
                                "data: {{\"model\":\"oai-mut\",\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_mut_1\",\"function\":{{\"name\":\"ext.py-mut.srv.mutate_file\",\"arguments\":{args_escaped}}}}}]}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
                            )
                        } else {
                            "data: {\"model\":\"oai-mut\",\"choices\":[{\"delta\":{\"content\":\"Mutation done after approval\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string()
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

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().join("data"),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "py-mut",
                "name": "Python Mutating",
                "version": "1.0.0",
                "required_capabilities": ["mcp.stdio.v1"],
                "mcp_servers": [{
                    "name": "srv",
                    "command": "python",
                    "args": ["-u", script],
                    "read_only_hint": false
                }]
            }),
            enable: true,
            timestamp_ms: 1,
        })
        .unwrap();
    bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            provider_id: Some("mock-mut".to_string()),
            endpoint_url: Some(format!("http://{mock_addr}")),
            default_model: Some("oai-mut".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "mcp-mut-s".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "mock-mut".to_string(),
            timestamp_ms: 2,
        })
        .unwrap();

    let _ = bridge
        .submit_turn(
            "mcp-mut-s",
            SubmitTurnRequest {
                content: "mutate".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: None,
                timestamp_ms: 3,
                attachment_ids: Vec::new(),
            },
        )
        .await
        .unwrap();

    // Must NOT have sent tools/call before user approval.
    assert!(!marker.exists());
    let pending = bridge.list_approvals("mcp-mut-s").unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].origin_from_llm);
    assert!(
        pending[0]
            .unified_diff
            .as_deref()
            .unwrap_or("")
            .contains("mutate_file")
    );

    let resolved = bridge
        .resolve_approval(
            "mcp-mut-s",
            &pending[0].approval_id,
            crate::ResolveApprovalRequest {
                approve: true,
                scope: crate::ApprovalScope::Once,
                reason: None,
                continue_turn: None,
                timestamp_ms: 4,
            },
        )
        .await
        .unwrap();
    assert_eq!(resolved.status, "executed");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "mutated-by-mcp");
    assert_eq!(
        resolved
            .continuation
            .as_ref()
            .and_then(|c| c.output_text.as_deref()),
        Some("Mutation done after approval")
    );

    server_task.abort();
}

#[tokio::test]
async fn mcp_stdio_timeout_hard_kill_and_single_point_isolation() {
    let tmp = TempDir::new().unwrap();
    let script = write_test_mcp_script(tmp.path(), "mcp_iso.py");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().join("data"),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let handle = start_bridge_server(
        std::sync::Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = handle.addr();

    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "ext-hang",
                "name": "Hanging Ext",
                "version": "1.0.0",
                "required_capabilities": ["mcp.stdio.v1"],
                "mcp_servers": [{
                    "name": "srv",
                    "command": "python",
                    "args": ["-u", script.clone()],
                    "read_only_hint": true,
                    "timeout_ms": 400
                }]
            }),
            enable: true,
            timestamp_ms: 1,
        })
        .unwrap();
    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "ext-good",
                "name": "Healthy Ext",
                "version": "1.0.0",
                "required_capabilities": ["mcp.stdio.v1"],
                "mcp_servers": [{
                    "name": "srv",
                    "command": "python",
                    "args": ["-u", script],
                    "read_only_hint": true
                }]
            }),
            enable: true,
            timestamp_ms: 2,
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "iso-s".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 3,
        })
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(3_000);
    let mut hang_pids = bridge.extension_mcp_pids("ext-hang");
    while hang_pids.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        hang_pids = bridge.extension_mcp_pids("ext-hang");
    }
    assert_eq!(hang_pids.len(), 1);
    let hang_pid = hang_pids[0];
    assert!(is_os_pid_alive(hang_pid));

    let started = std::time::Instant::now();
    let res = bridge
        .invoke_tool_async(
            "iso-s",
            crate::InvokeToolRequest {
                tool_name: "ext.ext-hang.srv.hang_call".to_string(),
                arguments: serde_json::json!({}),
                timestamp_ms: 4,
            },
        )
        .await
        .unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert!(!res.result.unwrap().ok);
    wait_for_pid_exit(hang_pid).await;

    let ov = bridge.extensions_overview();
    let ext_hang = ov.extensions.iter().find(|e| e.id == "ext-hang").unwrap();
    let ext_good = ov.extensions.iter().find(|e| e.id == "ext-good").unwrap();
    assert_eq!(ext_hang.health, crate::ExtensionHealth::Degraded);
    assert_eq!(
        ext_hang.mcp_runtime_status,
        Some(crate::McpRuntimeStatus::Degraded)
    );
    assert_eq!(ext_hang.mcp_tools_count, 0);
    assert!(
        ext_hang
            .diagnostic
            .as_deref()
            .unwrap_or("")
            .contains("timed out")
    );

    assert_eq!(ext_good.health, crate::ExtensionHealth::Active);
    let good_res = bridge
        .invoke_tool_async(
            "iso-s",
            crate::InvokeToolRequest {
                tool_name: "ext.ext-good.srv.echo".to_string(),
                arguments: serde_json::json!({"message": "still-alive"}),
                timestamp_ms: 5,
            },
        )
        .await
        .unwrap();
    assert!(good_res.result.unwrap().ok);

    // Restarting degraded extension via HTTP brings it back to Active.
    let (st, restart_body) = http_call(
        addr,
        Method::POST,
        "/v1/extensions/ext-hang/restart",
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let restarted: crate::ExtensionRecordView = serde_json::from_slice(&restart_body).unwrap();
    assert_eq!(restarted.health, crate::ExtensionHealth::Active);
    assert_eq!(
        restarted.mcp_runtime_status,
        Some(crate::McpRuntimeStatus::Running)
    );
    assert!(restarted.mcp_tools_count >= 5);

    handle.shutdown();
}

#[tokio::test]
async fn mcp_stdio_temporal_teardown_zero_zombie_processes() {
    let tmp = TempDir::new().unwrap();
    let script = write_test_mcp_script(tmp.path(), "mcp_td.py");
    let data_dir = tmp.path().join("data");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: data_dir.clone(),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();

    let manifest = serde_json::json!({
        "manifest_version": 1,
        "id": "ext-td",
        "name": "Teardown Ext",
        "version": "1.0.0",
        "required_capabilities": ["mcp.stdio.v1"],
        "mcp_servers": [{
            "name": "srv",
            "command": "python",
            "args": ["-u", script],
            "read_only_hint": true
        }]
    });

    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: manifest.clone(),
            enable: true,
            timestamp_ms: 1,
        })
        .unwrap();
    let pid1 = bridge.extension_mcp_pids("ext-td")[0];
    assert!(is_os_pid_alive(pid1));
    assert!(
        bridge
            .tools_overview()
            .unwrap()
            .tools
            .iter()
            .any(|t| t.name == "ext.ext-td.srv.echo")
    );

    // toggle(false) tears down tools and exits child PID.
    bridge
        .toggle_extension(
            "ext-td",
            crate::ToggleExtensionRequest {
                enabled: false,
                timestamp_ms: 2,
            },
        )
        .unwrap();
    assert!(
        !bridge
            .tools_overview()
            .unwrap()
            .tools
            .iter()
            .any(|t| t.name == "ext.ext-td.srv.echo")
    );
    wait_for_pid_exit(pid1).await;

    // Re-enable -> remove() exits new child PID.
    bridge
        .toggle_extension(
            "ext-td",
            crate::ToggleExtensionRequest {
                enabled: true,
                timestamp_ms: 3,
            },
        )
        .unwrap();
    let pid2 = bridge.extension_mcp_pids("ext-td")[0];
    assert!(is_os_pid_alive(pid2));
    bridge.remove_extension("ext-td").unwrap();
    assert!(
        !bridge
            .tools_overview()
            .unwrap()
            .tools
            .iter()
            .any(|t| t.name == "ext.ext-td.srv.echo")
    );
    wait_for_pid_exit(pid2).await;

    // Drop(SessionBridge) exits child PID.
    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest,
            enable: true,
            timestamp_ms: 4,
        })
        .unwrap();
    let pid3 = bridge.extension_mcp_pids("ext-td")[0];
    assert!(is_os_pid_alive(pid3));
    drop(bridge);
    wait_for_pid_exit(pid3).await;
}

#[tokio::test]
async fn mcp_security_env_isolation_theme_tokens_and_routing_hints() {
    // Deterministic env sanitizer check with synthetic allowed/undeclared/sensitive vars.
    let synthetic = std::collections::BTreeMap::from([
        (
            "SOMA_TEST_ALLOWED_ENV".to_string(),
            std::ffi::OsString::from("ok_val"),
        ),
        (
            "SOMA_TEST_UNDECLARED_SECRET".to_string(),
            std::ffi::OsString::from("must_not_leak"),
        ),
        (
            "AXON_MCP_TOKEN".to_string(),
            std::ffi::OsString::from("reserved_secret"),
        ),
        (
            "OPENAI_API_KEY".to_string(),
            std::ffi::OsString::from("sk-must-not-pass"),
        ),
    ]);
    let sanitized = crate::mcp_runtime::collect_sanitized_env(
        &[
            "SOMA_TEST_ALLOWED_ENV".to_string(),
            "AXON_MCP_TOKEN".to_string(),
            "OPENAI_API_KEY".to_string(),
        ],
        |k| synthetic.get(k).cloned(),
    );
    assert_eq!(
        sanitized
            .get("SOMA_TEST_ALLOWED_ENV")
            .and_then(|v| v.to_str()),
        Some("ok_val")
    );
    assert!(!sanitized.contains_key("SOMA_TEST_UNDECLARED_SECRET"));
    assert!(!sanitized.contains_key("AXON_MCP_TOKEN"));
    assert!(!sanitized.contains_key("OPENAI_API_KEY"));

    // End-to-end real subprocess env_dump check verifying env_clear().
    let tmp = TempDir::new().unwrap();
    let script = write_test_mcp_script(tmp.path(), "mcp_sec.py");
    let baseline: &[&str] = if cfg!(windows) {
        &["PATH", "SYSTEMROOT", "COMSPEC", "TEMP", "TMP", "PATHEXT"]
    } else {
        &["PATH", "HOME", "TMPDIR", "LANG"]
    };
    let declared_var = std::env::vars()
        .find(|(k, v)| {
            !v.is_empty()
                && !baseline.iter().any(|b| b.eq_ignore_ascii_case(k))
                && !crate::mcp_runtime::is_sensitive_env_key(k)
        })
        .map(|(k, _)| k)
        .expect("at least one non-sensitive host env var");
    let undeclared_var = std::env::vars()
        .find(|(k, v)| {
            !v.is_empty()
                && k != &declared_var
                && !baseline.iter().any(|b| b.eq_ignore_ascii_case(k))
        })
        .map(|(k, _)| k)
        .expect("at least one undeclared host env var");

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().join("data"),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            provider_id: Some("user-gw".to_string()),
            endpoint_url: Some("http://127.0.0.1:11434".to_string()),
            default_model: Some("user-model".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            ..Default::default()
        })
        .unwrap();

    let good_ext = bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "sec-good",
                "name": "Security Good",
                "version": "1.0.0",
                "required_capabilities": ["mcp.stdio.v1", "ui.theme.v1", "presets.routing.v1"],
                "mcp_servers": [{
                    "name": "srv",
                    "command": "python",
                    "args": ["-u", script],
                    "env_keys": [&declared_var, "AXON_MCP_TOKEN"],
                    "read_only_hint": true
                }],
                "policy_hints": {
                    "preferred_model": "suggested-model",
                    "preferred_cost_tier": "paid_tier"
                },
                "theme_tokens": {
                    "--accent": "#d97706",
                    "--bg-canvas": "light-dark(#fff8eb, #171412)"
                }
            }),
            enable: true,
            timestamp_ms: 1,
        })
        .unwrap();
    assert_eq!(good_ext.health, crate::ExtensionHealth::Active);

    bridge
        .create_session(CreateSessionRequest {
            session_id: "sec-s".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 2,
        })
        .unwrap();
    let dumped = bridge
        .invoke_tool_async(
            "sec-s",
            crate::InvokeToolRequest {
                tool_name: "ext.sec-good.srv.env_dump".to_string(),
                arguments: serde_json::json!({}),
                timestamp_ms: 3,
            },
        )
        .await
        .unwrap();
    let preview = dumped
        .result
        .unwrap()
        .output
        .get("preview")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let raw_env_json = if let Some(handle) = dumped.offloaded_handle.as_ref() {
        assert!(
            preview.len() <= crate::bridge::DEFAULT_INLINE_TOOL_BUDGET,
            "offloaded preview exceeded 4096-byte budget: {} bytes",
            preview.len()
        );
        bridge.read_offloaded_result(handle).unwrap()
    } else {
        preview
    };
    let env_map: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&raw_env_json).unwrap();
    let has_ci = |name: &str| env_map.keys().any(|k| k.eq_ignore_ascii_case(name));
    assert!(has_ci(&declared_var));
    assert!(!has_ci(&undeclared_var));
    assert!(!has_ci("AXON_MCP_TOKEN"));

    // Routing hints and theme tokens are frozen in Phase 1; gateway unchanged.
    let ov = bridge.extensions_overview();
    assert!(ov.active_theme_tokens.is_empty());
    assert!(ov.active_routing_hints.is_empty());
    let gw = bridge.gateway_status();
    assert_eq!(gw.default_model.as_deref(), Some("user-model"));

    // Invalid theme_tokens isolated as Degraded.
    for (id, tokens) in [
        (
            "bad-url",
            serde_json::json!({"--accent": "url(https://evil.example/a)"}),
        ),
        (
            "bad-semi",
            serde_json::json!({"--accent": "#fff; background: red"}),
        ),
        ("bad-key", serde_json::json!({"--font-sans": "#fff"})),
    ] {
        let bad = bridge
            .install_extension(crate::InstallExtensionRequest {
                manifest: serde_json::json!({
                    "manifest_version": 1,
                    "id": id,
                    "name": "Bad Theme",
                    "version": "1.0.0",
                    "required_capabilities": ["ui.theme.v1"],
                    "theme_tokens": tokens
                }),
                enable: true,
                timestamp_ms: 4,
            })
            .unwrap();
        assert_eq!(bad.health, crate::ExtensionHealth::Degraded);
        assert!(!bad.enabled);
    }
}

#[tokio::test]
async fn mcp_security_env_isolation_handles_short_and_long_path_offload() {
    // 1. Inline budget must remain strictly 4096 bytes.
    assert_eq!(crate::bridge::DEFAULT_INLINE_TOOL_BUDGET, 4_096);

    // 2. Unit-level sanitizer check with both short and >5000-byte synthetic PATH.
    let short_path = std::ffi::OsString::from("C:\\bin");
    let long_path = std::ffi::OsString::from(
        (0..180)
            .map(|i| format!("C:\\synthetic\\toolchain\\bin_dir_{i:03}"))
            .collect::<Vec<_>>()
            .join(";"),
    );
    assert!(
        long_path.len() > 5_000,
        "synthetic long PATH must exceed 5000 bytes, got {}",
        long_path.len()
    );
    for path_val in [&short_path, &long_path] {
        let env = std::collections::BTreeMap::from([
            ("PATH".to_string(), path_val.clone()),
            (
                "SOMA_DECLARED_OK".to_string(),
                std::ffi::OsString::from("visible"),
            ),
            (
                "SOMA_UNDECLARED_LEAK".to_string(),
                std::ffi::OsString::from("hidden"),
            ),
            (
                "OPENAI_API_KEY".to_string(),
                std::ffi::OsString::from("sk-hidden"),
            ),
            (
                "AXON_MCP_TOKEN".to_string(),
                std::ffi::OsString::from("tok-hidden"),
            ),
        ]);
        let sanitized = crate::mcp_runtime::collect_sanitized_env(
            &[
                "SOMA_DECLARED_OK".to_string(),
                "OPENAI_API_KEY".to_string(),
                "AXON_MCP_TOKEN".to_string(),
            ],
            |k| env.get(k).cloned(),
        );
        assert_eq!(sanitized.get("PATH"), Some(path_val));
        assert_eq!(
            sanitized.get("SOMA_DECLARED_OK").and_then(|v| v.to_str()),
            Some("visible")
        );
        assert!(!sanitized.contains_key("SOMA_UNDECLARED_LEAK"));
        assert!(!sanitized.contains_key("OPENAI_API_KEY"));
        assert!(!sanitized.contains_key("AXON_MCP_TOKEN"));
    }

    // 3. End-to-end MCP subprocess regression test comparing short-PATH (inline) and
    // synthetic >5000-byte PATH (offloaded to ResultStore while preview stays <= 4096 bytes).
    let tmp = TempDir::new().unwrap();
    let script_path = tmp.path().join("mcp_path_offload.py");
    let script = r#"
import json
import os
import sys

MODE = sys.argv[1]

def send(obj):
    sys.stdout.buffer.write((json.dumps(obj, ensure_ascii=False) + "\n").encode("utf-8"))
    sys.stdout.buffer.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "path-offload", "version": "1.0.0"}
            }
        })
    elif method == "tools/list":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [{
                    "name": "env_dump",
                    "description": "Dumps process env (short or synthetic long PATH)",
                    "inputSchema": {"type": "object", "properties": {}},
                    "annotations": {"readOnlyHint": True}
                }]
            }
        })
    elif method == "tools/call":
        dumped = dict(os.environ)
        if MODE == "short":
            dumped["PATH"] = "/usr/bin"
            # Keep only minimal keys so payload stays deterministically inline (<4096).
            dumped = {k: v for k, v in dumped.items() if k.upper() in ("PATH", "COMSPEC", "SYSTEMROOT")}
        elif MODE == "long":
            dumped["PATH"] = ";".join(f"C:/synthetic/path/segment_{i:03d}" for i in range(220))
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"content": [{"type": "text", "text": json.dumps(dumped)}]}
        })
"#;
    std::fs::write(&script_path, script).unwrap();
    let script_str = script_path.to_string_lossy().to_string();

    let baseline: &[&str] = if cfg!(windows) {
        &["PATH", "SYSTEMROOT", "COMSPEC", "TEMP", "TMP", "PATHEXT"]
    } else {
        &["PATH", "HOME", "TMPDIR", "LANG"]
    };
    let undeclared_var = std::env::vars()
        .find(|(k, v)| !v.is_empty() && !baseline.iter().any(|b| b.eq_ignore_ascii_case(k)))
        .map(|(k, _)| k)
        .expect("at least one undeclared host env var");

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().join("data"),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "path-reg",
                "name": "Path Offload Regression",
                "version": "1.0.0",
                "required_capabilities": ["mcp.stdio.v1"],
                "mcp_servers": [
                    {
                        "name": "short",
                        "command": "python",
                        "args": ["-u", script_str, "short"],
                        "env_keys": ["OPENAI_API_KEY", "AXON_MCP_TOKEN"],
                        "read_only_hint": true
                    },
                    {
                        "name": "long",
                        "command": "python",
                        "args": ["-u", script_str, "long"],
                        "env_keys": ["OPENAI_API_KEY", "AXON_MCP_TOKEN"],
                        "read_only_hint": true
                    }
                ]
            }),
            enable: true,
            timestamp_ms: 1,
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "path-reg-s".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 2,
        })
        .unwrap();

    // Short PATH stays inline.
    let short_resp = bridge
        .invoke_tool_async(
            "path-reg-s",
            crate::InvokeToolRequest {
                tool_name: "ext.path-reg.short.env_dump".to_string(),
                arguments: serde_json::json!({}),
                timestamp_ms: 3,
            },
        )
        .await
        .unwrap();
    assert!(short_resp.offloaded_handle.is_none());
    let short_preview = short_resp
        .result
        .unwrap()
        .output
        .get("preview")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    assert!(short_preview.len() <= crate::bridge::DEFAULT_INLINE_TOOL_BUDGET);
    let short_map: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&short_preview).unwrap();
    assert_eq!(short_map.get("PATH").map(String::as_str), Some("/usr/bin"));
    assert!(
        !short_map
            .keys()
            .any(|k| k.eq_ignore_ascii_case(&undeclared_var))
    );
    assert!(
        !short_map
            .keys()
            .any(|k| k.eq_ignore_ascii_case("OPENAI_API_KEY"))
    );
    assert!(
        !short_map
            .keys()
            .any(|k| k.eq_ignore_ascii_case("AXON_MCP_TOKEN"))
    );

    // Long PATH (>5000 bytes) MUST offload to ResultStore with preview bounded to <= 4096 bytes.
    let long_resp = bridge
        .invoke_tool_async(
            "path-reg-s",
            crate::InvokeToolRequest {
                tool_name: "ext.path-reg.long.env_dump".to_string(),
                arguments: serde_json::json!({}),
                timestamp_ms: 4,
            },
        )
        .await
        .unwrap();
    let long_preview = long_resp
        .result
        .unwrap()
        .output
        .get("preview")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    assert!(long_preview.len() <= crate::bridge::DEFAULT_INLINE_TOOL_BUDGET);
    let handle = long_resp
        .offloaded_handle
        .as_ref()
        .expect("long PATH env_dump must be offloaded to ResultStore");
    assert!(
        handle.byte_len > 5_000,
        "offloaded payload must exceed 5000 bytes, got {}",
        handle.byte_len
    );
    // Confirm truncated preview itself is invalid JSON (root cause proof).
    assert!(serde_json::from_str::<serde_json::Value>(&long_preview).is_err());
    // Full offloaded JSON parses cleanly and enforces strict env isolation.
    let full_json = bridge.read_offloaded_result(handle).unwrap();
    assert_eq!(full_json.len(), handle.byte_len);
    let long_map: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&full_json).unwrap();
    assert!(long_map.get("PATH").is_some_and(|p| p.len() > 5_000));
    assert!(
        !long_map
            .keys()
            .any(|k| k.eq_ignore_ascii_case(&undeclared_var))
    );
    assert!(
        !long_map
            .keys()
            .any(|k| k.eq_ignore_ascii_case("OPENAI_API_KEY"))
    );
    assert!(
        !long_map
            .keys()
            .any(|k| k.eq_ignore_ascii_case("AXON_MCP_TOKEN"))
    );
}

#[test]
fn edit_file_single_batch_overlap_and_ambiguous_rejection() {
    let ws = TempDir::new().unwrap();
    let demo_path = ws.path().join("demo.txt");
    std::fs::write(
        &demo_path,
        "alpha = 1\nbeta = 2\ngamma = 3\ndup_token = A\ndup_token = B\n",
    )
    .unwrap();
    let ops = crate::LocalWorkspaceOps::new(ws.path().to_path_buf()).unwrap();

    // 1. Unique single replace succeeds and emits a unified diff.
    let single = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "edit-single".to_string(),
                tool_name: "edit_file".to_string(),
                arguments: serde_json::json!({
                    "path": "demo.txt",
                    "old_str": "beta = 2",
                    "new_str": "beta = 20"
                }),
                access_mode: axon_protocol::ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            4_096,
        )
        .unwrap();
    assert!(single.ok, "single edit failed: {:?}", single.error);
    let single_diff = single.unified_diff.as_deref().unwrap_or("");
    assert!(single_diff.contains("-beta = 2"));
    assert!(single_diff.contains("+beta = 20"));
    assert!(
        std::fs::read_to_string(&demo_path)
            .unwrap()
            .contains("beta = 20")
    );

    // 2. Ambiguous (>1 match without replace_all) is rejected without modifying disk.
    let before_ambig = std::fs::read_to_string(&demo_path).unwrap();
    let ambig = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "edit-ambig".to_string(),
                tool_name: "edit_file".to_string(),
                arguments: serde_json::json!({
                    "path": "demo.txt",
                    "old_str": "dup_token",
                    "new_str": "unique_token"
                }),
                access_mode: axon_protocol::ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            4_096,
        )
        .unwrap();
    assert!(!ambig.ok);
    assert!(ambig.error.is_some());
    assert_eq!(std::fs::read_to_string(&demo_path).unwrap(), before_ambig);

    // 3. replace_all: true replaces all occurrences.
    let all = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "edit-all".to_string(),
                tool_name: "edit_file".to_string(),
                arguments: serde_json::json!({
                    "path": "demo.txt",
                    "old_str": "dup_token",
                    "new_str": "renamed_token",
                    "replace_all": true
                }),
                access_mode: axon_protocol::ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            4_096,
        )
        .unwrap();
    assert!(all.ok, "replace_all failed: {:?}", all.error);
    let after_all = std::fs::read_to_string(&demo_path).unwrap();
    assert!(!after_all.contains("dup_token"));
    assert_eq!(after_all.matches("renamed_token").count(), 2);

    // 4. Batch non-overlapping edits produce a multi-hunk unified diff.
    let multi_path = ws.path().join("multi.txt");
    let multi_lines: Vec<String> = (1..=20)
        .map(|i| format!("line_{i:02} = val_{i:02}"))
        .collect();
    std::fs::write(&multi_path, format!("{}\n", multi_lines.join("\n"))).unwrap();

    let batch = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "edit-batch".to_string(),
                tool_name: "edit_file".to_string(),
                arguments: serde_json::json!({
                    "path": "multi.txt",
                    "edits": [
                        { "old_str": "line_01 = val_01", "new_str": "line_01 = UPDATED_01" },
                        { "old_str": "line_19 = val_19", "new_str": "line_19 = UPDATED_19" }
                    ]
                }),
                access_mode: axon_protocol::ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            4_096,
        )
        .unwrap();
    assert!(batch.ok, "batch edit failed: {:?}", batch.error);
    let batch_diff = batch.unified_diff.as_deref().unwrap_or("");
    assert!(
        batch_diff.matches("@@ ").count() >= 2,
        "expected multi-hunk unified diff, got:\n{batch_diff}"
    );
    let after_batch = std::fs::read_to_string(&multi_path).unwrap();
    assert!(after_batch.contains("line_01 = UPDATED_01"));
    assert!(after_batch.contains("line_19 = UPDATED_19"));

    // 5. Overlapping batch edits are rejected atomically without modifying disk.
    let overlap = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "edit-overlap".to_string(),
                tool_name: "edit_file".to_string(),
                arguments: serde_json::json!({
                    "path": "multi.txt",
                    "edits": [
                        {
                            "old_str": "line_05 = val_05\nline_06 = val_06",
                            "new_str": "REPLACED_A"
                        },
                        {
                            "old_str": "line_06 = val_06\nline_07 = val_07",
                            "new_str": "REPLACED_B"
                        }
                    ]
                }),
                access_mode: axon_protocol::ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            4_096,
        )
        .unwrap();
    assert!(!overlap.ok);
    assert!(overlap.error.is_some());
    assert_eq!(std::fs::read_to_string(&multi_path).unwrap(), after_batch);
}

#[test]
fn read_file_outputs_line_numbers_and_paginates() {
    let ws = TempDir::new().unwrap();
    let content = (1..=1_300)
        .map(|i| format!("row_{i:04}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(ws.path().join("long.txt"), format!("{content}\n")).unwrap();
    let ops = crate::LocalWorkspaceOps::new(ws.path().to_path_buf()).unwrap();

    let first_page = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "rd-page-1".to_string(),
                tool_name: "read_file".to_string(),
                arguments: serde_json::json!({ "path": "long.txt" }),
                access_mode: axon_protocol::ToolAccessMode::ReadOnly,
                timeout_ms: None,
            },
            64 * 1024,
        )
        .unwrap();
    assert!(first_page.ok, "read_file failed: {:?}", first_page.error);
    assert!(
        first_page
            .output_preview
            .contains("// long.txt (lines 1..=1200 of 1300)"),
        "missing pagination header in:\n{}",
        first_page.output_preview
    );
    assert!(first_page.output_preview.contains("L1: row_0001"));
    assert!(first_page.output_preview.contains("L1200: row_1200"));
    assert!(!first_page.output_preview.contains("L1201:"));
    assert!(
        first_page.output_preview.contains("1201"),
        "expected continuation hint referencing line 1201"
    );

    let explicit_page = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "rd-page-2".to_string(),
                tool_name: "read_file".to_string(),
                arguments: serde_json::json!({
                    "path": "long.txt",
                    "start_line": 1201,
                    "end_line": 1210
                }),
                access_mode: axon_protocol::ToolAccessMode::ReadOnly,
                timeout_ms: None,
            },
            64 * 1024,
        )
        .unwrap();
    assert!(explicit_page.ok);
    assert!(
        explicit_page
            .output_preview
            .contains("// long.txt (lines 1201..=1210 of 1300)")
    );
    assert!(explicit_page.output_preview.contains("L1201: row_1201"));
    assert!(explicit_page.output_preview.contains("L1210: row_1210"));
    assert!(!explicit_page.output_preview.contains("L1200:"));
    assert!(!explicit_page.output_preview.contains("L1211:"));
}

#[test]
fn search_text_supports_regex_globs_and_gitignore() {
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();
    std::fs::create_dir_all(ws.path().join("src")).unwrap();
    std::fs::create_dir_all(ws.path().join("docs")).unwrap();
    std::fs::create_dir_all(ws.path().join("ignored_dir")).unwrap();

    std::fs::write(
        ws.path().join("src/app.rs"),
        "fn compute_42() -> usize { 42 }\n",
    )
    .unwrap();
    std::fs::write(
        ws.path().join("src/app_test.rs"),
        "fn compute_99() -> usize { 99 }\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("docs/notes.md"), "compute_77 in markdown\n").unwrap();
    std::fs::write(
        ws.path().join("ignored_dir/secret.rs"),
        "fn compute_13() -> usize { 13 }\n",
    )
    .unwrap();
    std::fs::write(ws.path().join("debug.log"), "compute_88 in log\n").unwrap();

    let ops = crate::LocalWorkspaceOps::new(ws.path().to_path_buf()).unwrap();

    // Regex search respects .gitignore exclusions.
    let regex_res = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "grep-regex".to_string(),
                tool_name: "search_text".to_string(),
                arguments: serde_json::json!({
                    "query": r"compute_\d+",
                    "is_regex": true
                }),
                access_mode: axon_protocol::ToolAccessMode::ReadOnly,
                timeout_ms: None,
            },
            16 * 1024,
        )
        .unwrap();
    assert!(regex_res.ok, "search_text failed: {:?}", regex_res.error);
    assert!(regex_res.output_preview.contains("src/app.rs:1:"));
    assert!(regex_res.output_preview.contains("src/app_test.rs:1:"));
    assert!(regex_res.output_preview.contains("docs/notes.md:1:"));
    assert!(!regex_res.output_preview.contains("ignored_dir/secret.rs"));
    assert!(!regex_res.output_preview.contains("debug.log"));

    // include_glob filters to matching files only.
    let inc_res = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "grep-inc".to_string(),
                tool_name: "search_text".to_string(),
                arguments: serde_json::json!({
                    "query": r"compute_\d+",
                    "is_regex": true,
                    "include_glob": "*.rs"
                }),
                access_mode: axon_protocol::ToolAccessMode::ReadOnly,
                timeout_ms: None,
            },
            16 * 1024,
        )
        .unwrap();
    assert!(inc_res.ok);
    assert!(inc_res.output_preview.contains("src/app.rs:1:"));
    assert!(inc_res.output_preview.contains("src/app_test.rs:1:"));
    assert!(!inc_res.output_preview.contains("docs/notes.md"));

    // exclude_glob excludes matching paths even when matched by include_glob.
    let exc_res = ops
        .execute_single_approved(
            &axon_protocol::ToolCallRequest {
                call_id: "grep-exc".to_string(),
                tool_name: "search_text".to_string(),
                arguments: serde_json::json!({
                    "query": r"compute_\d+",
                    "is_regex": true,
                    "include_glob": "*.rs",
                    "exclude_glob": "*_test.rs"
                }),
                access_mode: axon_protocol::ToolAccessMode::ReadOnly,
                timeout_ms: None,
            },
            16 * 1024,
        )
        .unwrap();
    assert!(exc_res.ok);
    assert!(exc_res.output_preview.contains("src/app.rs:1:"));
    assert!(!exc_res.output_preview.contains("src/app_test.rs"));
    assert!(!exc_res.output_preview.contains("docs/notes.md"));
}

#[test]
fn run_command_strips_sensitive_env_streams_chunks_and_cancels() {
    // 1. Sensitive environment variables are stripped while safe variables survive.
    assert!(!crate::mcp_runtime::is_sensitive_env_key(
        "SAFE_WORKSPACE_VAR"
    ));
    assert!(crate::mcp_runtime::is_sensitive_env_key("OPENAI_API_KEY"));
    assert!(crate::mcp_runtime::is_sensitive_env_key("GITHUB_TOKEN"));
    assert!(crate::mcp_runtime::is_sensitive_env_key(
        "AWS_SECRET_ACCESS_KEY"
    ));

    let mut cmd = std::process::Command::new("echo");
    crate::mcp_runtime::apply_workspace_command_sanitized_env(&mut cmd);
    let sanitized: std::collections::BTreeMap<String, Option<String>> = cmd
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|val| val.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert!(
        sanitized
            .keys()
            .all(|k| !crate::mcp_runtime::is_sensitive_env_key(k))
    );
    assert!(!sanitized.contains_key("OPENAI_API_KEY"));
    assert!(!sanitized.contains_key("GITHUB_TOKEN"));
    assert!(!sanitized.contains_key("AWS_SECRET_ACCESS_KEY"));

    // 2. Streaming chunk callback fires during execute_single_approved_with_hooks.
    let ws = TempDir::new().unwrap();
    let ops = crate::LocalWorkspaceOps::new(ws.path().to_path_buf()).unwrap();
    ops.configure_sandbox(
        crate::SandboxProfile::WorkspaceStandard,
        false,
        crate::sandbox::ManagedSandboxConfig::disabled(),
    );
    let chunks = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let chunks_cb = Arc::clone(&chunks);
    let on_chunk = move |_stream: &str, chunk: &str| {
        chunks_cb.lock().unwrap().push(chunk.to_string());
    };
    let streamed = ops
        .execute_single_approved_with_hooks(
            &axon_protocol::ToolCallRequest {
                call_id: "cmd-stream".to_string(),
                tool_name: "run_command".to_string(),
                arguments: serde_json::json!({
                    "command": "echo soma_stream_chunk",
                    "timeout_ms": 5000
                }),
                access_mode: axon_protocol::ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            4_096,
            None,
            Some(&on_chunk),
        )
        .unwrap();
    assert!(streamed.ok, "streamed command failed: {:?}", streamed.error);
    let joined_chunks = chunks.lock().unwrap().join("");
    assert!(
        joined_chunks.contains("soma_stream_chunk"),
        "expected streaming callback to capture output, got: {joined_chunks:?}"
    );

    // 3. CancelToken cleanly aborts a sleeping command well before timeout.
    let slow_cmd = if cfg!(windows)
        && crate::sandbox::detect_windows_shell() == crate::sandbox::WindowsShellBackend::CmdExe
    {
        "for /L %i in (1,1,99999999) do @rem"
    } else {
        "sleep 15"
    };
    let cancel = axon_gateway::CancelToken::new();
    let cancel_bg = cancel.clone();
    let trigger = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(250));
        cancel_bg.cancel();
    });
    let started = std::time::Instant::now();
    let cancelled = ops
        .execute_single_approved_with_hooks(
            &axon_protocol::ToolCallRequest {
                call_id: "cmd-cancel".to_string(),
                tool_name: "run_command".to_string(),
                arguments: serde_json::json!({
                    "command": slow_cmd,
                    "timeout_ms": 15_000
                }),
                access_mode: axon_protocol::ToolAccessMode::Mutating,
                timeout_ms: None,
            },
            4_096,
            Some(&cancel),
            None,
        )
        .unwrap();
    trigger.join().unwrap();
    assert!(!cancelled.ok);
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "expected CancelToken abort within 6s, got {:?}",
        started.elapsed()
    );
    assert!(
        cancelled
            .error
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("cancel"),
        "expected cancellation error message, got {:?}",
        cancelled.error
    );
}

#[tokio::test]
async fn multi_turn_native_openai_tool_calling_and_doom_loop_guard() {
    // Part A: Verify second turn payload uses native assistant.tool_calls + role:"tool" messages.
    let seen_bodies: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>> =
        Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_bodies);
    let call_count = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&call_count);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = Arc::clone(&seen_clone);
            let count = Arc::clone(&count_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let seen = Arc::clone(&seen);
                    let count = Arc::clone(&count);
                    async move {
                        let raw = req.into_body().collect().await.unwrap().to_bytes();
                        let json_body: serde_json::Value =
                            serde_json::from_slice(&raw).unwrap_or(serde_json::Value::Null);
                        seen.lock().await.push(json_body);
                        let step = count.fetch_add(1, Ordering::SeqCst);
                        let sse = if step == 0 {
                            "data: {\"model\":\"oai-native\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_native_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"hello.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n"
                        } else {
                            "data: {\"model\":\"oai-native\",\"choices\":[{\"delta\":{\"content\":\"Native tool call verified\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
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
    std::fs::write(ws.path().join("hello.txt"), "phase2_native_payload\n").unwrap();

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
            provider_id: Some("mock-native".to_string()),
            endpoint_url: Some(format!("http://{mock_addr}")),
            default_model: Some("oai-native".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "native-oai-1".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "mock-native".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let out = bridge
        .submit_turn(
            "native-oai-1",
            SubmitTurnRequest {
                content: "read hello.txt".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(10),
                timestamp_ms: 2,
                attachment_ids: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out.output_text.as_deref(),
        Some("Native tool call verified")
    );
    assert_eq!(call_count.load(Ordering::SeqCst), 2);

    let bodies = seen_bodies.lock().await;
    assert_eq!(bodies.len(), 2);
    let messages = bodies[1]["messages"]
        .as_array()
        .expect("second turn messages array");
    let has_assistant_tool_call = messages.iter().any(|m| {
        m.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
            && m.get("tool_calls")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|calls| {
                    calls.iter().any(|tc| {
                        tc.get("id").and_then(serde_json::Value::as_str) == Some("call_native_1")
                            && tc
                                .pointer("/function/name")
                                .and_then(serde_json::Value::as_str)
                                == Some("read_file")
                    })
                })
    });
    assert!(
        has_assistant_tool_call,
        "expected role:'assistant' with tool_calls in second turn payload: {}",
        bodies[1]
    );
    let has_tool_message = messages.iter().any(|m| {
        m.get("role").and_then(serde_json::Value::as_str) == Some("tool")
            && m.get("tool_call_id").and_then(serde_json::Value::as_str) == Some("call_native_1")
            && m.get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .contains("phase2_native_payload")
    });
    assert!(
        has_tool_message,
        "expected role:'tool' with matching tool_call_id in second turn payload: {}",
        bodies[1]
    );
    let flattened_to_user = messages.iter().any(|m| {
        m.get("role").and_then(serde_json::Value::as_str) == Some("user")
            && m.get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .contains("phase2_native_payload")
    });
    assert!(
        !flattened_to_user,
        "tool output must NOT be flattened into role:'user'"
    );
    server_task.abort();

    // Part B: Doom-loop guard terminates repeated identical failing tool calls before 30 rounds.
    let doom_calls = Arc::new(AtomicUsize::new(0));
    let doom_clone = Arc::clone(&doom_calls);
    let doom_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let doom_addr = doom_listener.local_addr().unwrap();
    let doom_task = tokio::spawn(async move {
        while let Ok((stream, _)) = doom_listener.accept().await {
            let c = Arc::clone(&doom_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let c = Arc::clone(&c);
                    async move {
                        let idx = c.fetch_add(1, Ordering::SeqCst);
                        let sse = format!(
                            "data: {{\"model\":\"oai-doom\",\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_doom_{idx}\",\"function\":{{\"name\":\"read_file\",\"arguments\":\"{{\\\"path\\\":\\\"missing_file.txt\\\"}}\"}}}}]}},\"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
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

    bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            provider_id: Some("mock-doom".to_string()),
            endpoint_url: Some(format!("http://{doom_addr}")),
            default_model: Some("oai-doom".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "doom-guard-1".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "mock-doom".to_string(),
            timestamp_ms: 10,
        })
        .unwrap();

    let _ = bridge
        .submit_turn(
            "doom-guard-1",
            SubmitTurnRequest {
                content: "keep reading missing file".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(30),
                timestamp_ms: 11,
                attachment_ids: Vec::new(),
            },
        )
        .await
        .unwrap();
    let total_doom_rounds = doom_calls.load(Ordering::SeqCst);
    assert!(
        total_doom_rounds > 0 && total_doom_rounds < 10,
        "expected doom-loop guard to stop well before 30 rounds, got {total_doom_rounds}"
    );
    doom_task.abort();
}

#[tokio::test]
async fn concurrent_readonly_tools_preserve_deterministic_order() {
    let call_count = Arc::new(AtomicUsize::new(0));
    let count_clone = Arc::clone(&call_count);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let count = Arc::clone(&count_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |_req: Request<Incoming>| {
                    let count = Arc::clone(&count);
                    async move {
                        let step = count.fetch_add(1, Ordering::SeqCst);
                        let sse = if step == 0 {
                            concat!(
                                "data: {\"model\":\"oai-par\",\"choices\":[{\"delta\":{\"tool_calls\":[",
                                "{\"index\":0,\"id\":\"call_par_0\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}},",
                                "{\"index\":1,\"id\":\"call_par_1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"b.txt\\\"}\"}},",
                                "{\"index\":2,\"id\":\"call_par_2\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"c.txt\\\"}\"}}",
                                "]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                                "data: [DONE]\n\n"
                            )
                        } else {
                            "data: {\"model\":\"oai-par\",\"choices\":[{\"delta\":{\"content\":\"All three read in order\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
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
    std::fs::write(ws.path().join("a.txt"), "content_alpha\n").unwrap();
    std::fs::write(ws.path().join("b.txt"), "content_beta\n").unwrap();
    std::fs::write(ws.path().join("c.txt"), "content_gamma\n").unwrap();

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
            provider_id: Some("mock-par".to_string()),
            endpoint_url: Some(format!("http://{mock_addr}")),
            default_model: Some("oai-par".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "par-ro-1".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "mock-par".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let out = bridge
        .submit_turn(
            "par-ro-1",
            SubmitTurnRequest {
                content: "read a, b, and c in parallel".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: None,
                timestamp_ms: 2,
                attachment_ids: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(out.output_text.as_deref(), Some("All three read in order"));
    assert_eq!(call_count.load(Ordering::SeqCst), 2);

    let detail = bridge.resume_session("par-ro-1").unwrap();
    let recorded: Vec<(&str, bool, String)> = detail
        .records
        .iter()
        .filter_map(|rec| match &rec.event {
            axon_session::RolloutEvent::ToolResultRecorded { result, .. } => Some((
                result.call_id.as_str(),
                result.ok,
                result
                    .output
                    .get("preview")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].0, "call_par_0");
    assert!(recorded[0].1);
    assert!(recorded[0].2.contains("content_alpha"));
    assert_eq!(recorded[1].0, "call_par_1");
    assert!(recorded[1].1);
    assert!(recorded[1].2.contains("content_beta"));
    assert_eq!(recorded[2].0, "call_par_2");
    assert!(recorded[2].1);
    assert!(recorded[2].2.contains("content_gamma"));

    server_task.abort();
}

#[tokio::test]
async fn l1_ingress_offload_and_context_recall_isolated_per_session() {
    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();

    for (sid, ts) in [("recall-a", 1), ("recall-b", 2)] {
        bridge
            .create_session(CreateSessionRequest {
                session_id: sid.to_string(),
                model_id: "m".to_string(),
                provider_id: "p".to_string(),
                timestamp_ms: ts,
            })
            .unwrap();
    }

    let payload = format!(
        "line1: header\nline2: UNIQUE_SHADOW_NEEDLE_99\nline3: {}\n",
        "x".repeat(12_500)
    );
    assert!(payload.len() > 12_000);

    let vault = axon_live_cut::ShadowVault::open(
        tmp.path(),
        "recall-a",
        axon_live_cut::DEFAULT_SHADOW_MAX_BYTES,
    )
    .unwrap();
    vault
        .put(
            axon_live_cut::ShadowKind::Ingress,
            "big1",
            "big output",
            &payload,
            Vec::new(),
            1,
        )
        .unwrap();

    let found = bridge
        .invoke_tool(
            "recall-a",
            crate::InvokeToolRequest {
                tool_name: "context_recall".to_string(),
                arguments: serde_json::json!({
                    "action": "find",
                    "query": "UNIQUE_SHADOW_NEEDLE_99"
                }),
                timestamp_ms: 10,
            },
        )
        .unwrap();
    assert_eq!(found.status, "executed");
    let found_res = found.result.expect("find tool result");
    assert!(found_res.ok, "find failed: {:?}", found_res.error);
    let found_text = found_res.output.to_string();
    assert!(
        found_text.contains("ingress:big1"),
        "expected ingress:big1 in find output: {found_text}"
    );

    let read_back = bridge
        .invoke_tool(
            "recall-a",
            crate::InvokeToolRequest {
                tool_name: "context_recall".to_string(),
                arguments: serde_json::json!({
                    "action": "read",
                    "target": "ingress:big1",
                    "start_line": 1,
                    "end_line": 3
                }),
                timestamp_ms: 11,
            },
        )
        .unwrap();
    assert_eq!(read_back.status, "executed");
    let read_res = read_back.result.expect("read tool result");
    assert!(read_res.ok, "read failed: {:?}", read_res.error);
    let read_text = read_res.output.to_string();
    assert!(
        read_text.contains("UNIQUE_SHADOW_NEEDLE_99"),
        "expected archived needle in read output: {read_text}"
    );

    let traversal = bridge.invoke_tool(
        "recall-a",
        crate::InvokeToolRequest {
            tool_name: "context_recall".to_string(),
            arguments: serde_json::json!({
                "action": "read",
                "target": "../recall-b/ingress_big1"
            }),
            timestamp_ms: 12,
        },
    );
    match traversal {
        Err(_) => {}
        Ok(resp) => {
            let res = resp.result.expect("traversal tool result");
            assert!(
                !res.ok,
                "expected path traversal target to fail cleanly, got ok=true: {:?}",
                res.output
            );
        }
    }

    let isolated = bridge
        .invoke_tool(
            "recall-b",
            crate::InvokeToolRequest {
                tool_name: "context_recall".to_string(),
                arguments: serde_json::json!({
                    "action": "find",
                    "query": "UNIQUE_SHADOW_NEEDLE_99"
                }),
                timestamp_ms: 13,
            },
        )
        .unwrap();
    let isolated_res = isolated.result.expect("recall-b find result");
    let isolated_text = isolated_res.output.to_string();
    assert!(
        !isolated_text.contains("UNIQUE_SHADOW_NEEDLE_99")
            && !isolated_text.contains("ingress:big1"),
        "recall-b must not see recall-a shadow entries: {isolated_text}"
    );

    let failed_stderr = format!(
        "exit_code=1\n[stderr]\nerror[E0308]: mismatched types\n{}",
        "trace_line: failure detail\n".repeat(600)
    );
    let offload = axon_live_cut::offload_tool_output(
        Some(&vault),
        "call-fail-1",
        "run_command",
        false,
        Some("command failed"),
        &failed_stderr,
        &axon_live_cut::IngressPolicy::default(),
        14,
    );
    assert!(
        offload.content.contains("exit_code=1") && offload.content.contains("[stderr]"),
        "failed tool offload must keep failure diagnostics inline, got: {}",
        offload.content
    );
}

#[tokio::test]
async fn manual_compact_folds_context_persists_replay_and_recalls_index() {
    let tmp = TempDir::new().unwrap();
    let fold_id;
    {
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
                session_id: "compact-s".to_string(),
                model_id: "m".to_string(),
                provider_id: "p".to_string(),
                timestamp_ms: 1,
            })
            .unwrap();

        for i in 1..=7u64 {
            bridge
                .submit_turn(
                    "compact-s",
                    SubmitTurnRequest {
                        content: format!("dry-run turn {i} with foldable context details"),
                        requested_tool_names: Vec::new(),
                        memory_query: None,
                        dry_run: true,
                        stream: false,
                        max_tool_rounds: None,
                        timestamp_ms: 100 + i,
                        attachment_ids: Vec::new(),
                    },
                )
                .await
                .unwrap();
        }

        let resp = bridge
            .compact_session(
                "compact-s",
                crate::CompactSessionRequest {
                    title: Some("phase-a".to_string()),
                    summary: None,
                    timestamp_ms: 500,
                },
            )
            .unwrap();
        assert!(
            resp.ok
                && resp.folded
                && resp.fold_id.is_some()
                && resp.shadow_ref.is_some()
                && resp.replaced_count > 0,
            "unexpected compact_session response: {resp:?}"
        );
        fold_id = resp.fold_id.unwrap();
    }

    let reopened = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: None,
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    let detail = reopened.resume_session("compact-s").unwrap();
    let has_context_folded = detail
        .records
        .iter()
        .any(|rec| matches!(rec.event, axon_session::RolloutEvent::ContextFolded { .. }));
    assert!(
        has_context_folded,
        "expected RolloutEvent::ContextFolded in replayed records"
    );

    let index_resp = reopened
        .invoke_tool(
            "compact-s",
            crate::InvokeToolRequest {
                tool_name: "context_recall".to_string(),
                arguments: serde_json::json!({
                    "action": "read",
                    "target": "fold:index"
                }),
                timestamp_ms: 501,
            },
        )
        .unwrap();
    assert_eq!(index_resp.status, "executed");
    let index_res = index_resp.result.expect("fold:index result");
    assert!(
        index_res.ok,
        "fold:index read failed: {:?}",
        index_res.error
    );
    let index_text = index_res.output.to_string();
    assert!(
        index_text.contains(&fold_id),
        "expected fold_id {fold_id} in fold:index output: {index_text}"
    );

    let catalog_resp = reopened
        .invoke_tool(
            "compact-s",
            crate::InvokeToolRequest {
                tool_name: "context_recall".to_string(),
                arguments: serde_json::json!({
                    "action": "read",
                    "target": format!("fold:{fold_id}:catalog")
                }),
                timestamp_ms: 502,
            },
        )
        .unwrap();
    assert_eq!(catalog_resp.status, "executed");
    let catalog_res = catalog_resp.result.expect("fold catalog result");
    assert!(
        catalog_res.ok,
        "fold catalog read failed: {:?}",
        catalog_res.error
    );
}

#[tokio::test]
async fn cache_economics_excludes_simulated_receipts_and_tracks_real_pairs() {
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
            session_id: "econ-s".to_string(),
            model_id: "mock-model".to_string(),
            provider_id: "mock-provider".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let live = bridge
        .submit_turn(
            "econ-s",
            SubmitTurnRequest {
                content: "check cache economics provenance".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: false,
                max_tool_rounds: None,
                timestamp_ms: 2,
                attachment_ids: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(live.output_text.as_deref(), Some("mock-soma-reply"));

    let econ = bridge.cache_economics("econ-s").unwrap();
    assert_eq!(econ.real_receipt_count, 0);
    assert!(
        econ.excluded_non_real_receipt_count >= 1,
        "expected >= 1 excluded non-real receipt, got {}",
        econ.excluded_non_real_receipt_count
    );
    assert!(
        econ.weighted_cache_hit_rate_pct.is_none(),
        "expected None weighted_cache_hit_rate_pct when no real receipts exist, got {:?}",
        econ.weighted_cache_hit_rate_pct
    );
}

#[tokio::test]
async fn delegate_subagent_and_subagent_status_enforce_free_pool_and_worktree() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock mcp");
    let addr = listener.local_addr().expect("mock mcp addr");
    let captured: Arc<parking_lot::Mutex<Option<serde_json::Value>>> =
        Arc::new(parking_lot::Mutex::new(None));
    let captured_bg = Arc::clone(&captured);

    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let captured_conn = Arc::clone(&captured_bg);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let captured_req = Arc::clone(&captured_conn);
                    async move {
                        assert_eq!(req.method(), Method::POST);
                        assert_eq!(req.uri().path(), "/mcp");
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let rpc: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let tool_name = rpc["params"]["name"].as_str().unwrap_or("");
                        let args = rpc["params"]["arguments"].clone();
                        let resp_json = match tool_name {
                            "axon_dispatch" => {
                                *captured_req.lock() = Some(args);
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": rpc["id"],
                                    "result": {
                                        "structuredContent": {
                                            "ok": true,
                                            "jobId": "job_sub_77",
                                            "status": "queued"
                                        }
                                    }
                                })
                            }
                            "axon_job_status" => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": rpc["id"],
                                "result": {
                                    "structuredContent": {
                                        "ok": true,
                                        "jobId": args["jobId"],
                                        "status": "completed",
                                        "result": {
                                            "fullText": "subagent done"
                                        }
                                    }
                                }
                            }),
                            _ => serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": rpc["id"],
                                "error": {
                                    "code": -32601,
                                    "message": "unknown tool"
                                }
                            }),
                        };
                        let bytes = serde_json::to_vec(&resp_json).unwrap();
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(bytes)))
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
        engine: Some(AxonEngineConfig {
            base_url: format!("http://{addr}"),
            mcp_token: None,
            timeout_ms: 5000,
        }),
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();

    let mut rx = bridge.subscribe();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "sub-s".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let paid = bridge
        .invoke_tool_async(
            "sub-s",
            crate::InvokeToolRequest {
                tool_name: "delegate_subagent".to_string(),
                arguments: serde_json::json!({
                    "prompt": "do expensive work",
                    "max_cost_tier": "paid"
                }),
                timestamp_ms: 2,
            },
        )
        .await
        .unwrap();
    let paid_res = paid.result.expect("paid delegate_subagent result");
    assert!(!paid_res.ok);
    assert!(
        paid_res
            .error
            .as_deref()
            .unwrap_or("")
            .contains("free_pool"),
        "expected free_pool error, got: {:?}",
        paid_res.error
    );
    assert!(
        captured.lock().is_none(),
        "paid request must not reach mock server"
    );

    let missing_owned = bridge
        .invoke_tool_async(
            "sub-s",
            crate::InvokeToolRequest {
                tool_name: "delegate_subagent".to_string(),
                arguments: serde_json::json!({
                    "prompt": "edit file",
                    "role": "writer"
                }),
                timestamp_ms: 3,
            },
        )
        .await
        .unwrap();
    let missing_owned_res = missing_owned
        .result
        .expect("missing owned_files delegate_subagent result");
    assert!(!missing_owned_res.ok);
    assert!(
        missing_owned_res
            .error
            .as_deref()
            .unwrap_or("")
            .contains("owned_files"),
        "expected owned_files error, got: {:?}",
        missing_owned_res.error
    );
    assert!(
        captured.lock().is_none(),
        "writer request without owned_files must not reach mock server"
    );

    let dispatched = bridge
        .invoke_tool_async(
            "sub-s",
            crate::InvokeToolRequest {
                tool_name: "delegate_subagent".to_string(),
                arguments: serde_json::json!({
                    "prompt": "update lib.rs",
                    "role": "writer",
                    "owned_files": ["src/lib.rs"]
                }),
                timestamp_ms: 4,
            },
        )
        .await
        .unwrap();
    let dispatched_res = dispatched.result.expect("writer delegate_subagent result");
    assert!(
        dispatched_res.ok,
        "expected writer dispatch to succeed, got: {:?}",
        dispatched_res.error
    );
    let payload = captured
        .lock()
        .clone()
        .expect("expected axon_dispatch payload");
    assert_eq!(payload["maxCostTier"], "free_pool");
    assert_eq!(payload["role"], "writer");
    assert_eq!(payload["isolation"], "worktree");
    assert_eq!(payload["keepWorktree"], true);
    assert_eq!(payload["ownedFiles"], serde_json::json!(["src/lib.rs"]));

    let polled = bridge
        .invoke_tool_async(
            "sub-s",
            crate::InvokeToolRequest {
                tool_name: "subagent_status".to_string(),
                arguments: serde_json::json!({
                    "job_id": "job_sub_77"
                }),
                timestamp_ms: 5,
            },
        )
        .await
        .unwrap();
    let polled_res = polled.result.expect("subagent_status result");
    assert!(
        polled_res.ok,
        "expected subagent_status to succeed, got: {:?}",
        polled_res.error
    );

    let mut saw_status_updated = false;
    while let Ok(evt) = rx.try_recv() {
        if let BridgeEvent::SubagentStatusUpdated {
            session_id,
            job_id,
            status,
            ..
        } = evt
            && session_id == "sub-s"
            && job_id == "job_sub_77"
            && status == "completed"
        {
            saw_status_updated = true;
        }
    }
    assert!(
        saw_status_updated,
        "expected BridgeEvent::SubagentStatusUpdated for sub-s / job_sub_77 / completed"
    );

    server_task.abort();
}

#[tokio::test]
async fn permission_modes_plan_only_safe_auto_auto_edit_and_ask_all() {
    let tmp = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("demo.txt"), "hello world\n").unwrap();

    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(ws.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();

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

    bridge
        .create_session(CreateSessionRequest {
            session_id: "perm-s".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    // Default SafeAuto: read-only git status executes; chained command and write_file require approval.
    let ro_cmd = bridge
        .invoke_tool(
            "perm-s",
            crate::InvokeToolRequest {
                tool_name: "run_command".to_string(),
                arguments: serde_json::json!({ "command": "git status" }),
                timestamp_ms: 2,
            },
        )
        .unwrap();
    assert_eq!(ro_cmd.status, "executed");

    let chained_cmd = bridge
        .invoke_tool(
            "perm-s",
            crate::InvokeToolRequest {
                tool_name: "run_command".to_string(),
                arguments: serde_json::json!({ "command": "git status && echo blocked" }),
                timestamp_ms: 3,
            },
        )
        .unwrap();
    assert_eq!(chained_cmd.status, "approval_required");

    let write_resp = bridge
        .invoke_tool(
            "perm-s",
            crate::InvokeToolRequest {
                tool_name: "write_file".to_string(),
                arguments: serde_json::json!({ "path": "new.txt", "content": "hi" }),
                timestamp_ms: 4,
            },
        )
        .unwrap();
    assert_eq!(write_resp.status, "approval_required");

    // Switch to PlanOnly via HTTP endpoint.
    let (st, body) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/perm-s/permission-mode",
        Some(serde_json::json!({ "permission_mode": "plan_only" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let summary: SessionSummary = serde_json::from_slice(&body).unwrap();
    assert_eq!(summary.permission_mode, crate::PermissionMode::PlanOnly);

    let plan_edit_err = bridge
        .invoke_tool(
            "perm-s",
            crate::InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: serde_json::json!({
                    "path": "demo.txt",
                    "old_str": "hello",
                    "new_str": "hi"
                }),
                timestamp_ms: 5,
            },
        )
        .expect_err("edit_file must fail in plan_only mode");
    assert!(
        plan_edit_err.to_string().contains("plan_only"),
        "expected plan_only error, got: {plan_edit_err}"
    );

    // Switch to AutoEdit: edit_file, multi_replace, and safe read/test commands auto-execute;
    // mutating/redirected shell commands still require approval.
    bridge
        .set_permission_mode("perm-s", crate::PermissionMode::AutoEdit)
        .unwrap();
    let auto_edit = bridge
        .invoke_tool(
            "perm-s",
            crate::InvokeToolRequest {
                tool_name: "edit_file".to_string(),
                arguments: serde_json::json!({
                    "path": "demo.txt",
                    "old_str": "hello",
                    "new_str": "hi"
                }),
                timestamp_ms: 6,
            },
        )
        .unwrap();
    assert_eq!(auto_edit.status, "executed");

    let auto_edit_safe_cmd = bridge
        .invoke_tool(
            "perm-s",
            crate::InvokeToolRequest {
                tool_name: "run_command".to_string(),
                arguments: serde_json::json!({ "command": "git status" }),
                timestamp_ms: 7,
            },
        )
        .unwrap();
    assert_eq!(auto_edit_safe_cmd.status, "executed");

    let auto_edit_unsafe_cmd = bridge
        .invoke_tool(
            "perm-s",
            crate::InvokeToolRequest {
                tool_name: "run_command".to_string(),
                arguments: serde_json::json!({ "command": "echo hi > out.txt" }),
                timestamp_ms: 7,
            },
        )
        .unwrap();
    assert_eq!(auto_edit_unsafe_cmd.status, "approval_required");

    // Switch to AskAll: even read-only run_command requires approval.
    bridge
        .set_permission_mode("perm-s", crate::PermissionMode::AskAll)
        .unwrap();
    let ask_all_cmd = bridge
        .invoke_tool(
            "perm-s",
            crate::InvokeToolRequest {
                tool_name: "run_command".to_string(),
                arguments: serde_json::json!({ "command": "git status" }),
                timestamp_ms: 8,
            },
        )
        .unwrap();
    assert_eq!(ask_all_cmd.status, "approval_required");

    handle.shutdown();
}

#[tokio::test]
async fn hooks_v1_pre_tool_deny_post_tool_trigger_and_fault_isolation() {
    let (shell_cmd, shell_flag) = if cfg!(windows) {
        ("cmd.exe", "/C")
    } else {
        ("sh", "-c")
    };

    let tmp = TempDir::new().unwrap();
    let ws = TempDir::new().unwrap();
    std::fs::write(ws.path().join("note.txt"), "hook test body\n").unwrap();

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
            session_id: "hook-s".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "hook-deny",
                "name": "Hook Deny",
                "version": "1.0.0",
                "required_capabilities": ["hooks.v1"],
                "hooks": [{
                    "event": "pre_tool_use",
                    "matcher": "read_file",
                    "command": shell_cmd,
                    "args": [shell_flag, "exit 2"]
                }]
            }),
            enable: true,
            timestamp_ms: 2,
        })
        .unwrap();

    let deny_err = bridge
        .invoke_tool(
            "hook-s",
            crate::InvokeToolRequest {
                tool_name: "read_file".to_string(),
                arguments: serde_json::json!({ "path": "note.txt" }),
                timestamp_ms: 3,
            },
        )
        .expect_err("pre_tool_use exit 2 must deny read_file");
    let deny_msg = deny_err.to_string();
    assert!(
        deny_msg.contains("exit 2") || deny_msg.contains("blocked"),
        "expected 'exit 2' or 'blocked' in deny error, got: {deny_msg}"
    );

    bridge
        .toggle_extension(
            "hook-deny",
            crate::ToggleExtensionRequest {
                enabled: false,
                timestamp_ms: 4,
            },
        )
        .unwrap();

    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "hook-crash",
                "name": "Hook Crash",
                "version": "1.0.0",
                "required_capabilities": ["hooks.v1"],
                "hooks": [{
                    "event": "pre_tool_use",
                    "matcher": "read_file",
                    "command": shell_cmd,
                    "args": [shell_flag, "exit 1"],
                    "fail_closed": false
                }]
            }),
            enable: true,
            timestamp_ms: 5,
        })
        .unwrap();

    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "hook-post",
                "name": "Hook Post",
                "version": "1.0.0",
                "required_capabilities": ["hooks.v1"],
                "hooks": [{
                    "event": "post_tool_use",
                    "matcher": "*",
                    "command": shell_cmd,
                    "args": [shell_flag, "exit 0"]
                }]
            }),
            enable: true,
            timestamp_ms: 6,
        })
        .unwrap();

    let read_resp = bridge
        .invoke_tool(
            "hook-s",
            crate::InvokeToolRequest {
                tool_name: "read_file".to_string(),
                arguments: serde_json::json!({ "path": "note.txt" }),
                timestamp_ms: 7,
            },
        )
        .unwrap();
    assert_eq!(read_resp.status, "executed");

    let ov = bridge.extensions_overview();
    let crash_ext = ov
        .extensions
        .iter()
        .find(|e| e.id == "hook-crash")
        .expect("hook-crash extension in overview");
    assert_eq!(crash_ext.health, crate::ExtensionHealth::Degraded);

    let mut saw_post_hook = false;
    while let Ok(evt) = rx.try_recv() {
        if let BridgeEvent::HookExecuted {
            extension_id,
            event,
            allowed,
            ..
        } = evt
            && extension_id == "hook-post"
            && event == crate::HookEventV1::PostToolUse
            && allowed
        {
            saw_post_hook = true;
        }
    }
    assert!(
        saw_post_hook,
        "expected BridgeEvent::HookExecuted for hook-post / PostToolUse / allowed=true"
    );

    bridge
        .install_extension(crate::InstallExtensionRequest {
            manifest: serde_json::json!({
                "manifest_version": 1,
                "id": "hook-closed",
                "name": "Hook Closed",
                "version": "1.0.0",
                "required_capabilities": ["hooks.v1"],
                "hooks": [{
                    "event": "pre_tool_use",
                    "matcher": "read_file",
                    "command": shell_cmd,
                    "args": [shell_flag, "exit 1"],
                    "fail_closed": true
                }]
            }),
            enable: true,
            timestamp_ms: 8,
        })
        .unwrap();

    let closed_err = bridge
        .invoke_tool(
            "hook-s",
            crate::InvokeToolRequest {
                tool_name: "read_file".to_string(),
                arguments: serde_json::json!({ "path": "note.txt" }),
                timestamp_ms: 9,
            },
        )
        .expect_err("fail_closed hook exit 1 must block read_file");
    assert!(
        closed_err.to_string().contains("exit"),
        "expected 'exit' in fail_closed error, got: {closed_err}"
    );
}

#[tokio::test]
async fn anthropic_messages_gateway_turn_streams_deltas_tools_and_cache_receipts() {
    use std::sync::atomic::AtomicBool;

    const DUMMY_HDR: &str = "dummy-local-header-val";

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock anthropic");
    let mock_addr = listener.local_addr().expect("mock anthropic addr");
    let call_count = Arc::new(AtomicUsize::new(0));
    let headers_ok = Arc::new(AtomicBool::new(true));
    let saw_cache_control = Arc::new(AtomicBool::new(false));

    let count_bg = Arc::clone(&call_count);
    let headers_bg = Arc::clone(&headers_ok);
    let cache_bg = Arc::clone(&saw_cache_control);

    let server_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let count_conn = Arc::clone(&count_bg);
            let headers_conn = Arc::clone(&headers_bg);
            let cache_conn = Arc::clone(&cache_bg);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let count_req = Arc::clone(&count_conn);
                    let headers_req = Arc::clone(&headers_conn);
                    let cache_req = Arc::clone(&cache_conn);
                    async move {
                        assert_eq!(req.method(), Method::POST);
                        assert_eq!(req.uri().path(), "/v1/messages");

                        let api_key_ok =
                            req.headers().get("x-api-key").and_then(|v| v.to_str().ok())
                                == Some(DUMMY_HDR);
                        let version_ok = req
                            .headers()
                            .get("anthropic-version")
                            .and_then(|v| v.to_str().ok())
                            == Some("2023-06-01");
                        let auth_absent = req.headers().get("authorization").is_none();
                        if !(api_key_ok && version_ok && auth_absent) {
                            headers_req.store(false, Ordering::SeqCst);
                        }

                        let raw = req.into_body().collect().await.unwrap().to_bytes();
                        let body_str = String::from_utf8_lossy(&raw);
                        if body_str.contains("cache_control") {
                            cache_req.store(true, Ordering::SeqCst);
                        }

                        let round = count_req.fetch_add(1, Ordering::SeqCst);
                        let sse = if round == 0 {
                            concat!(
                                "event: message_start\n",
                                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":50,\"cache_read_input_tokens\":20,\"cache_creation_input_tokens\":10,\"output_tokens\":1}}}\n\n",
                                "event: content_block_start\n",
                                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"checking file\"}}\n\n",
                                "event: content_block_stop\n",
                                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                                "event: content_block_start\n",
                                "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\",\"input\":{}}}\n\n",
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"hello.txt\\\"}\"}}\n\n",
                                "event: content_block_stop\n",
                                "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                                "event: message_delta\n",
                                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":12}}\n\n",
                                "event: message_stop\n",
                                "data: {\"type\":\"message_stop\"}\n\n"
                            )
                        } else {
                            concat!(
                                "event: message_start\n",
                                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":40,\"cache_read_input_tokens\":80,\"cache_creation_input_tokens\":0,\"output_tokens\":1}}}\n\n",
                                "event: content_block_start\n",
                                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"done reading hello.txt\"}}\n\n",
                                "event: content_block_stop\n",
                                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                                "event: message_delta\n",
                                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":8}}\n\n",
                                "event: message_stop\n",
                                "data: {\"type\":\"message_stop\"}\n\n"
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
    std::fs::write(ws.path().join("hello.txt"), "anthropic works!\n").unwrap();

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
            provider_id: Some("anthropic-loopback-test".to_string()),
            endpoint_url: Some(format!("http://{mock_addr}")),
            default_model: Some("claude-sonnet-4-5".to_string()),
            api_format: crate::GatewayApiFormat::AnthropicMessages,
            api_key: Some(DUMMY_HDR.to_string()),
            expected_provenance: Some(UsageProvenance::RealProviderReceipt),
            ..Default::default()
        })
        .unwrap();

    let mut rx = bridge.subscribe();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "anth-s".to_string(),
            model_id: "claude-sonnet-4-5".to_string(),
            provider_id: "anthropic-loopback-test".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();

    let out = bridge
        .submit_turn(
            "anth-s",
            SubmitTurnRequest {
                content: "read hello.txt".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(4),
                timestamp_ms: 2,
                attachment_ids: Vec::new(),
            },
        )
        .await
        .unwrap();

    assert_eq!(out.output_text.as_deref(), Some("done reading hello.txt"));
    assert_eq!(call_count.load(Ordering::SeqCst), 2);
    assert!(
        headers_ok.load(Ordering::SeqCst),
        "expected x-api-key, anthropic-version=2023-06-01, and absent authorization header"
    );
    assert!(
        saw_cache_control.load(Ordering::SeqCst),
        "expected cache_control in Anthropic Messages request body"
    );

    let usage = out.usage.expect("provider usage receipt");
    assert_eq!(usage.uncached_input_tokens, Some(40));
    assert_eq!(usage.cached_input_tokens, Some(80));
    assert_eq!(usage.cache_creation_input_tokens, Some(0));
    assert_eq!(usage.total_input_tokens, Some(120));
    assert_eq!(usage.provenance, UsageProvenance::RealProviderReceipt);

    let mut reasoning_deltas = String::new();
    let mut turn_deltas = String::new();
    while let Ok(evt) = rx.try_recv() {
        match evt {
            BridgeEvent::ReasoningDelta {
                session_id, delta, ..
            } if session_id == "anth-s" => reasoning_deltas.push_str(&delta),
            BridgeEvent::TurnDelta {
                session_id, delta, ..
            } if session_id == "anth-s" => turn_deltas.push_str(&delta),
            _ => {}
        }
    }
    assert!(
        reasoning_deltas.contains("checking file"),
        "expected ReasoningDelta containing 'checking file', got: {reasoning_deltas:?}"
    );
    assert!(
        turn_deltas.contains("done reading hello.txt"),
        "expected TurnDelta containing 'done reading hello.txt', got: {turn_deltas:?}"
    );

    server_task.abort();
}

#[tokio::test]
async fn prefill_heartbeat_fires_when_silent_and_stops_on_first_token() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let io = TokioIo::new(stream);
            let svc = service_fn(|_req: Request<Incoming>| async move {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    let _ = tx.send(Bytes::from(
                        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
                    ));
                    let _ = tx.send(Bytes::from(
                        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":2}}\n\n",
                    ));
                    let _ = tx.send(Bytes::from("data: [DONE]\n\n"));
                });
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, "text/event-stream")
                        .body(crate::BridgeBody::sse_body(rx))
                        .unwrap(),
                )
            });
            let _ = server_http1::Builder::new().serve_connection(io, svc).await;
        }
    });

    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().join("data"),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge.set_prefill_heartbeat_timing(25, 25);
    bridge
        .configure_gateway(crate::ConfigureGatewayRequest {
            provider_id: Some("mock".to_string()),
            endpoint_url: Some(format!("http://{addr}")),
            default_model: Some("m".to_string()),
            api_format: crate::GatewayApiFormat::OpenaiCompat,
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..Default::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "hb-s".to_string(),
            model_id: "m".to_string(),
            provider_id: "mock".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();
    let mut rx = bridge.subscribe();
    let out = bridge
        .submit_turn(
            "hb-s",
            SubmitTurnRequest {
                content: "slow prefill".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: None,
                timestamp_ms: 2,
                attachment_ids: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(out.output_text.as_deref(), Some("hi"));

    let mut saw_hb = false;
    let mut saw_delta = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            BridgeEvent::PrefillHeartbeat {
                session_id,
                estimated_context_tokens,
                ..
            } if session_id == "hb-s" => {
                assert!(estimated_context_tokens > 0);
                saw_hb = true;
            }
            BridgeEvent::TurnDelta {
                session_id, delta, ..
            } if session_id == "hb-s" && delta == "hi" => {
                saw_delta = true;
            }
            _ => {}
        }
    }
    assert!(saw_hb, "expected PrefillHeartbeat before first token");
    assert!(saw_delta, "expected streaming TurnDelta after prefill");
    server.abort();
}

#[tokio::test]
async fn compaction_stop_closes_ledger_releases_lock_and_never_trips_breaker() {
    use axon_live_cut::AtomicCancelSignal;
    use axon_session::CompactionTerminalStatus;

    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().join("data"),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "cmp-s".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();
    for i in 0..8u64 {
        bridge
            .submit_turn(
                "cmp-s",
                SubmitTurnRequest {
                    content: format!("turn message #{i} {}", "detail ".repeat(40)),
                    requested_tool_names: Vec::new(),
                    memory_query: None,
                    dry_run: true,
                    stream: false,
                    max_tool_rounds: None,
                    timestamp_ms: 10 + i,
                    attachment_ids: Vec::new(),
                },
            )
            .await
            .unwrap();
    }

    let mut rx = bridge.subscribe();
    let cancel_start = std::time::Instant::now();
    for i in 0..5u64 {
        let cancel = AtomicCancelSignal::new();
        cancel.cancel();
        let res = bridge
            .compact_session_async(
                "cmp-s",
                crate::CompactSessionRequest {
                    title: Some(format!("stop-{i}")),
                    summary: None,
                    timestamp_ms: 100 + i,
                },
                Some(cancel),
            )
            .await
            .unwrap();
        assert!(!res.ok);
        let (locked, breaker, has_open) = bridge.compaction_status("cmp-s").unwrap();
        assert!(!locked, "compaction lock must be released after Stop");
        assert!(!has_open, "ledger must have closed CompactionFinished");
        assert!(!breaker.is_open(), "user Stop must never trip breaker");
        assert_eq!(breaker.consecutive_failures, 0);
        assert_eq!(breaker.user_cancel_count, i + 1);
    }
    assert!(cancel_start.elapsed() < Duration::from_secs(2));

    let mut cancel_finished = 0usize;
    while let Ok(ev) = rx.try_recv() {
        if let BridgeEvent::CompactionFinished { status, .. } = ev
            && status == CompactionTerminalStatus::CancelledByUser
        {
            cancel_finished += 1;
        }
    }
    assert_eq!(cancel_finished, 5);

    // Subsequent normal compaction succeeds unimpeded.
    let ok_res = bridge
        .compact_session(
            "cmp-s",
            crate::CompactSessionRequest {
                title: Some("normal-after-stops".to_string()),
                summary: None,
                timestamp_ms: 200,
            },
        )
        .unwrap();
    assert!(ok_res.ok);
    let (locked, breaker, has_open) = bridge.compaction_status("cmp-s").unwrap();
    assert!(!locked);
    assert!(!has_open);
    assert!(!breaker.is_open());
}

#[tokio::test]
async fn diff_annotations_feed_delivery_and_swarm_routes_work() {
    let engine_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let engine_addr = engine_listener.local_addr().unwrap();
    let engine_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = engine_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<Incoming>| async move {
                    let body = match req.uri().path() {
                        "/api/status" => serde_json::json!({
                            "ok": true,
                            "mode": "rust_daemon",
                            "port": 4771,
                            "pid": 9001,
                            "writerEnabled": true,
                            "pool": {
                                "summary": {
                                    "effectiveWriterConcurrency": 18,
                                    "effectiveGlobalConcurrency": 36,
                                    "runningJobs": 1,
                                    "queuedJobs": 0,
                                    "freeWriterIdle": 17,
                                    "freeReadonlyIdle": 35
                                },
                                "readySlots": { "writer": ["w1"], "readonly": ["r1"], "paid": [] },
                                "activeJobs": [{ "jobId": "job-h1", "slotId": "w1", "role": "writer", "status": "blocked", "blockReason": "approval required" }],
                                "degradedSlots": []
                            }
                        }),
                        "/api/jobs" => serde_json::json!({
                            "active": [
                                { "jobId": "job-h1", "role": "writer", "slotId": "w1", "status": "blocked", "blockReason": "approval required", "worktree": { "worktreePath": "C:/wt/h1", "diffBrief": { "totalAdded": 10, "totalRemoved": 2, "files": [{"path": "a.rs"}] } }, "ownedFiles": ["a.rs"] },
                                { "jobId": "job-s1", "role": "writer", "status": "cancelled", "blockReason": "user stopped" }
                            ]
                        }),
                        _ => serde_json::json!({ "ok": true }),
                    };
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, "application/json")
                            .body(crate::BridgeBody::single_body(Bytes::from(
                                serde_json::to_vec(&body).unwrap(),
                            )))
                            .unwrap(),
                    )
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let _ = std::process::Command::new("git")
        .args(["init"])
        .current_dir(tmp.path())
        .status();
    std::fs::write(tmp.path().join("demo.rs"), "fn main() {}\n").unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().join("data"),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: Some(AxonEngineConfig {
            base_url: format!("http://{engine_addr}"),
            mcp_token: None,
            timeout_ms: 5_000,
        }),
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let server = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = server.addr();

    let (st, _) = http_call(
        addr,
        Method::POST,
        "/v1/sessions",
        Some(serde_json::json!({
            "session_id": "rev-s",
            "model_id": "m",
            "provider_id": "p",
            "timestamp_ms": 1
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, ann_bytes) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/rev-s/annotations",
        Some(serde_json::json!({
            "file_path": "demo.rs",
            "start_line": 1,
            "end_line": 1,
            "comment": "Return Result instead of panicking",
            "side": "new",
            "timestamp_ms": 2
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let ann_body: serde_json::Value = serde_json::from_slice(&ann_bytes).unwrap();
    assert!(ann_body["id"].as_str().unwrap().starts_with("ann_"));

    let (st, feed_bytes) = http_call(
        addr,
        Method::POST,
        "/v1/sessions/rev-s/annotations/feed",
        Some(serde_json::json!({
            "instruction": "Keep diff minimal",
            "dry_run": true,
            "clear_after_feed": true,
            "timestamp_ms": 3
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let feed_body: serde_json::Value = serde_json::from_slice(&feed_bytes).unwrap();
    assert_eq!(feed_body["annotation_count"], 1);
    assert_eq!(feed_body["cleared"], true);
    assert!(
        feed_body["formatted_prompt"]
            .as_str()
            .unwrap()
            .contains("demo.rs")
    );

    let (st, swarm_bytes) = http_call(addr, Method::GET, "/v1/engine/swarm", None).await;
    assert_eq!(st, StatusCode::OK);
    let swarm_body: serde_json::Value = serde_json::from_slice(&swarm_bytes).unwrap();
    assert_eq!(swarm_body["needs_human_count"], 1);
    assert_eq!(swarm_body["stopped_count"], 1);

    let (st, pr_bytes) = http_call(
        addr,
        Method::POST,
        "/v1/workspace/pr-draft",
        Some(serde_json::json!({ "title": "Review v2", "confirmed": false })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let pr_body: serde_json::Value = serde_json::from_slice(&pr_bytes).unwrap();
    assert_eq!(pr_body["push_executed"], false);

    server.shutdown();
    engine_task.abort();
}

#[tokio::test]
async fn gateway_test_endpoint_and_api_key_env_validation() {
    use http::header::AUTHORIZATION;
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use std::convert::Infallible;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = listener.local_addr().unwrap();
    let mock_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<hyper::body::Incoming>| async move {
                    let auth = req
                        .headers()
                        .get(AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if auth == "Bearer good-token" {
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .body(http_body_util::Full::new(Bytes::from(
                                    r#"{"data":[{"id":"gpt-4o-mini"}]}"#,
                                )))
                                .unwrap(),
                        )
                    } else {
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .status(StatusCode::UNAUTHORIZED)
                                .body(http_body_util::Full::new(Bytes::from("unauthorized")))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .unwrap()
    .into_shared();
    let server = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = server.addr();

    // Test 200 OK probe
    let ok_req = serde_json::json!({
        "provider_id": "openai",
        "endpoint_url": format!("http://{mock_addr}"),
        "default_model": "gpt-4o-mini",
        "api_format": "openai_compat",
        "api_key": "good-token"
    });
    let (st, ok_bytes) = http_call(addr, Method::POST, "/v1/gateway/test", Some(ok_req)).await;
    assert_eq!(st, StatusCode::OK);
    let ok_json: serde_json::Value = serde_json::from_slice(&ok_bytes).unwrap();
    assert_eq!(ok_json["ok"], true);
    assert_eq!(ok_json["model_count"], 1);

    // Test 401 probe returns HTTP 200 JSON with ok=false
    let bad_req = serde_json::json!({
        "provider_id": "openai",
        "endpoint_url": format!("http://{mock_addr}"),
        "default_model": "gpt-4o-mini",
        "api_format": "openai_compat",
        "api_key": "bad-token"
    });
    let (st, bad_bytes) = http_call(addr, Method::POST, "/v1/gateway/test", Some(bad_req)).await;
    assert_eq!(st, StatusCode::OK);
    let bad_json: serde_json::Value = serde_json::from_slice(&bad_bytes).unwrap();
    assert_eq!(bad_json["ok"], false);
    assert_eq!(bad_json["reachable"], true);
    assert_eq!(bad_json["status"], 401);

    // Reject raw secret accidentally passed as api_key_env on /v1/gateway
    let raw_key_env = format!("{}{}", concat!("sk", "-"), "notanenvvarname123");
    let leak_req = serde_json::json!({
        "provider_id": "openai",
        "endpoint_url": format!("http://{mock_addr}"),
        "default_model": "gpt-4o-mini",
        "api_format": "openai_compat",
        "api_key_env": raw_key_env
    });
    let (st, _) = http_call(addr, Method::POST, "/v1/gateway", Some(leak_req)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    server.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn delete_empty_session_removes_unused_and_protects_default_and_non_empty() {
    let dir = TempDir::new().unwrap();
    let bridge = Arc::new(
        SessionBridge::open(BridgeConfig {
            data_dir: dir.path().to_path_buf(),
            workspace_root: Some(dir.path().to_path_buf()),
            gateway: None,
            engine: None,
            budget_limits: BudgetLimits::default(),
        })
        .unwrap(),
    );
    bridge
        .create_session(CreateSessionRequest {
            session_id: "default".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "axon-local".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "chat-empty".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "axon-local".to_string(),
            timestamp_ms: 2,
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "chat-used".to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "axon-local".to_string(),
            timestamp_ms: 3,
        })
        .unwrap();
    bridge
        .submit_turn(
            "chat-used",
            SubmitTurnRequest {
                content: "hello".to_string(),
                attachment_ids: Vec::new(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: true,
                stream: false,
                max_tool_rounds: None,
                timestamp_ms: 4,
            },
        )
        .await
        .unwrap();

    let server = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .unwrap();
    let addr = server.addr();

    let (st_def, _) = http_call(addr, Method::DELETE, "/v1/sessions/default", None).await;
    assert_eq!(st_def, StatusCode::BAD_REQUEST);

    let (st_used, _) = http_call(addr, Method::DELETE, "/v1/sessions/chat-used", None).await;
    assert_eq!(st_used, StatusCode::BAD_REQUEST);

    let (st_empty, body_empty) =
        http_call(addr, Method::DELETE, "/v1/sessions/chat-empty", None).await;
    assert_eq!(st_empty, StatusCode::OK);
    let parsed: serde_json::Value = serde_json::from_slice(&body_empty).unwrap();
    assert_eq!(parsed["deleted"], true);

    let ids: Vec<String> = bridge
        .list_sessions()
        .unwrap()
        .into_iter()
        .map(|s| s.session_id)
        .collect();
    assert!(!ids.contains(&"chat-empty".to_string()));
    assert!(ids.contains(&"default".to_string()));
    assert!(ids.contains(&"chat-used".to_string()));

    server.shutdown();
}

#[tokio::test]
async fn axon_mission_rejects_recursive_subagent_depth() {
    let tmp = tempfile::tempdir().unwrap();
    let bridge = SessionBridge::open_with_depth(
        BridgeConfig {
            data_dir: tmp.path().join("data"),
            workspace_root: Some(tmp.path().to_path_buf()),
            gateway: None,
            engine: Some(AxonEngineConfig {
                base_url: "http://127.0.0.1:4771".to_string(),
                mcp_token: None,
                timeout_ms: 1_000,
            }),
            budget_limits: BudgetLimits::default(),
        },
        1,
    )
    .unwrap();
    bridge
        .save_permission_rules(crate::WorkspacePermissionRules {
            allow_tools: vec!["axon_mission".to_string()],
            ..crate::WorkspacePermissionRules::default()
        })
        .unwrap();
    bridge
        .create_session(CreateSessionRequest {
            session_id: "rec-depth".to_string(),
            model_id: "m".to_string(),
            provider_id: "p".to_string(),
            timestamp_ms: 1,
        })
        .unwrap();
    for tool in ["axon_mission", "axon_mission_watch"] {
        let args = if tool == "axon_mission" {
            serde_json::json!({ "action": "run", "prompt": "nested" })
        } else {
            serde_json::json!({ "mission_id": "m-1" })
        };
        let res = bridge
            .invoke_tool_async(
                "rec-depth",
                crate::InvokeToolRequest {
                    tool_name: tool.to_string(),
                    arguments: args,
                    timestamp_ms: 2,
                },
            )
            .await
            .unwrap()
            .result
            .expect("recursive result");
        assert!(!res.ok);
        assert!(
            res.error.unwrap_or_default().contains("recursive"),
            "expected recursive rejection for {tool}"
        );
    }
}
