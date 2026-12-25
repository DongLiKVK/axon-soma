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
    AttachClientRequest, BridgeConfig, BridgeEvent, BridgeServerConfig, CreateSessionRequest,
    SessionBridge, SessionDetail, SessionSummary, SomaError, SubmitTurnRequest,
    SwitchViewModeRequest, ViewMode, WriteMemoryRequest, start_bridge_server, validate_session_id,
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
        gateway: Some(mock.gateway_config()),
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
        gateway: Some(mock.gateway_config()),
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
            gateway: Some(mock.gateway_config()),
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
                    timestamp_ms: 11,
                },
            )
            .await
            .unwrap();
        wm_hash = turn.confirmed_watermark.unwrap().prefix_sha256;
    }

    let reopened = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        gateway: None,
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
        gateway: None,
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
        gateway: None,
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
        gateway: None,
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
        gateway: None,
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
        gateway: None,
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
