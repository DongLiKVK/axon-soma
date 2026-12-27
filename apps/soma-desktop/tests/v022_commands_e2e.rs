#![cfg(feature = "embedded-bridge")]

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axon_budget::BudgetLimits;
use http::header::{CONTENT_TYPE, HOST};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1 as client_http1;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{
    BridgeConfig, CommandOutput, ResourceProfileMode, SessionBridge, SomaFailureCategory,
    SomaFailureLineageEvent, append_failure_lineage_jsonl,
};
use soma_desktop::{
    DEFAULT_FAILURE_LINEAGE_REL_PATH, DesktopBackend, DesktopServerConfig, DesktopServerHandle,
    DryRunTuiSpawner, EmergencyStopCommandRequest, TOKEN_HEADER_NAME, start_desktop_server,
    trigger_v022_emergency_stop_with,
};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};

struct MockV022Server {
    addr: SocketAddr,
    profile: Arc<Mutex<String>>,
    post_profile_calls: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl MockV022Server {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("mock addr");
        let profile = Arc::new(Mutex::new("balanced".to_string()));
        let post_calls = Arc::new(AtomicUsize::new(0));
        let (p_srv, c_srv) = (Arc::clone(&profile), Arc::clone(&post_calls));
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (p, c) = (Arc::clone(&p_srv), Arc::clone(&c_srv));
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let (p, c) = (Arc::clone(&p), Arc::clone(&c));
                        async move {
                            let (method, path) =
                                (req.method().clone(), req.uri().path().to_string());
                            let raw = req.into_body().collect().await.expect("body").to_bytes();
                            let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
                            let (status, payload) = match (method, path.as_str()) {
                                (Method::GET, "/api/usage/summary") => {
                                    (StatusCode::OK, usage_summary_json())
                                }
                                (Method::GET, "/api/resource-profile") => {
                                    (StatusCode::OK, profile_json(&p.lock().expect("lock"), None))
                                }
                                (Method::POST, "/api/resource-profile") => {
                                    c.fetch_add(1, Ordering::SeqCst);
                                    let next =
                                        body["profile"].as_str().unwrap_or("balanced").to_string();
                                    let mut g = p.lock().expect("lock");
                                    let prev = g.clone();
                                    *g = next.clone();
                                    (StatusCode::OK, profile_json(&next, Some(&prev)))
                                }
                                _ => (StatusCode::NOT_FOUND, json!({ "ok": false })),
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(
                                        serde_json::to_vec(&payload).expect("json"),
                                    )))
                                    .expect("resp"),
                            )
                        }
                    });
                    let _ = server_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        Self {
            addr,
            profile,
            post_profile_calls: post_calls,
            task,
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockV022Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn usage_summary_json() -> Value {
    json!({
        "ok": true,
        "global": {
            "calls": 12, "completed": 10, "failed": 1, "running": 1, "cancelled": 0,
            "successRate": 0.909, "promptTokens": 1200, "uncachedPromptTokens": 300,
            "cachedPromptTokens": 900, "completionTokens": 450, "totalTokens": 1650,
            "tokenKnownCalls": 12, "cacheKnownCalls": 12, "cacheHitRate": 0.75,
            "cacheHitRatePct": 75.0, "costKnownCalls": 0, "costUnknownCalls": 12,
            "knownCostByUnit": {}, "avgLatencyMs": 140, "p50LatencyMs": 110, "p95LatencyMs": 320
        },
        "bySlot": {}, "byModel": {}
    })
}

fn profile_json(cur: &str, prev: Option<&str>) -> Value {
    let (g, w, c) = match cur {
        "light" => (2, 1, 1),
        "full" => (12, 6, 4),
        _ => (6, 2, 2),
    };
    json!({
        "ok": true, "profile": cur, "previousProfile": prev,
        "allowedProfiles": ["light", "balanced", "full"],
        "configuredSlots": { "global": 12, "writer": 6, "cli": 4 },
        "runnableConcurrency": { "global": g, "writer": w, "cli": c },
        "admission": {
            "readonly": true, "heavyWriter": cur != "light",
            "controlPlaneReserved": true, "ownedFilesExclusive": true, "costTierObservationalOnly": true
        }
    })
}

async fn start_test_desktop(tmp: &TempDir, engine_url: Option<String>) -> DesktopServerHandle {
    let bridge = SessionBridge::open_without_env_discovery(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("bridge")
    .into_shared();
    start_desktop_server(
        DesktopBackend::Embedded(bridge),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("desktop server")
}

async fn send_req(
    addr: SocketAddr,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let stream = TcpStream::connect(addr).await.expect("connect");
    let (mut sender, conn) = client_http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, addr.to_string())
        .header(TOKEN_HEADER_NAME, token);
    let payload = if let Some(v) = body {
        b = b.header(CONTENT_TYPE, "application/json");
        Bytes::from(serde_json::to_vec(&v).expect("json"))
    } else {
        Bytes::new()
    };
    let resp = sender
        .send_request(b.body(Full::new(payload)).expect("req"))
        .await
        .expect("send");
    let status = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn usage_summary_and_profile_http_roundtrip() {
    let mock = MockV022Server::start().await;
    let tmp = TempDir::new().expect("tempdir");
    let handle = start_test_desktop(&tmp, Some(mock.url())).await;
    let addr = handle.addr();
    let tok = handle.auth_token();

    let (st, usage) = send_req(addr, tok, Method::GET, "/desktop/v022/usage-summary", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        (
            usage["ok"].as_bool(),
            usage["calls"].as_u64(),
            usage["totalTokens"].as_u64()
        ),
        (Some(true), Some(12), Some(1650))
    );
    assert_eq!(usage["cacheHitRatePct"], 75.0);

    let (st, prof) = send_req(
        addr,
        tok,
        Method::GET,
        "/desktop/v022/resource-profile",
        None,
    )
    .await;
    assert_eq!(
        (st, prof["profile"].as_str()),
        (StatusCode::OK, Some("balanced"))
    );

    let (st, bad) = send_req(
        addr,
        tok,
        Method::POST,
        "/desktop/v022/resource-profile",
        Some(json!({ "profile": "turbo" })),
    )
    .await;
    assert_eq!(
        (st, bad["errorCode"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_resource_profile"))
    );
    assert_eq!(mock.post_profile_calls.load(Ordering::SeqCst), 0);

    let (st, full) = send_req(
        addr,
        tok,
        Method::POST,
        "/desktop/v022/resource-profile",
        Some(json!({ "profile": "full" })),
    )
    .await;
    assert_eq!(
        (
            st,
            full["profile"].as_str(),
            full["previousProfile"].as_str()
        ),
        (StatusCode::OK, Some("full"), Some("balanced"))
    );
    assert_eq!(*mock.profile.lock().expect("lock"), "full");

    let (st, light) = send_req(
        addr,
        tok,
        Method::POST,
        "/desktop/v022/resource-profile",
        Some(json!({ "profile": ResourceProfileMode::Light.as_str() })),
    )
    .await;
    assert_eq!(
        (st, light["profile"].as_str()),
        (StatusCode::OK, Some("light"))
    );
    handle.shutdown();

    let tmp_off = TempDir::new().expect("tempdir");
    let handle_off = start_test_desktop(&tmp_off, None).await;
    let (st, err) = send_req(
        handle_off.addr(),
        handle_off.auth_token(),
        Method::GET,
        "/desktop/v022/usage-summary",
        None,
    )
    .await;
    assert_eq!(
        (st, err["errorCode"].as_str()),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("engine_not_configured")
        )
    );
    handle_off.shutdown();
}

#[tokio::test]
async fn emergency_stop_requires_confirm_and_parses_mock_receipt() {
    let tmp = TempDir::new().expect("tempdir");
    let handle = start_test_desktop(&tmp, None).await;
    for payload in [json!({}), json!({ "confirmed": false })] {
        let (st, res) = send_req(
            handle.addr(),
            handle.auth_token(),
            Method::POST,
            "/desktop/v022/emergency-stop",
            Some(payload),
        )
        .await;
        assert_eq!(
            (st, res["errorCode"].as_str()),
            (StatusCode::BAD_REQUEST, Some("confirmation_required"))
        );
    }
    handle.shutdown();

    let called = AtomicBool::new(false);
    let err = trigger_v022_emergency_stop_with(
        &EmergencyStopCommandRequest {
            confirmed: false,
            ..Default::default()
        },
        |_, _, _| {
            called.store(true, Ordering::SeqCst);
            Err(soma_core::SomaError::Io("must not run".into()))
        },
    )
    .expect_err("must refuse unconfirmed");
    assert_eq!(err.error_code, "confirmation_required");
    assert!(!called.load(Ordering::SeqCst));

    let mock_json = serde_json::to_vec(&json!({
        "ok": true, "stopped": true, "daemonIndependent": true,
        "summary": { "total": 1, "stopped": 1, "alreadyExited": 0, "stillAlive": 0, "unknown": 0 },
        "results": [{ "runId": "run-42", "pid": 1234, "expectedCreateTime": 100, "stopped": true, "state": "stopped", "reason": "terminated" }]
    }))
    .expect("json");
    let mut seen_args = Vec::new();
    let receipt = trigger_v022_emergency_stop_with(
        &EmergencyStopCommandRequest {
            confirmed: true,
            run_id: Some("run-42".into()),
            ..Default::default()
        },
        |_, args, _| {
            seen_args = args.to_vec();
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: mock_json.clone(),
                stderr: Vec::new(),
                timed_out: false,
            })
        },
    )
    .expect("parsed receipt");
    assert!(receipt.ok && receipt.stopped && receipt.daemon_independent);
    assert!(
        seen_args.contains(&"--run-id".to_string()) && seen_args.contains(&"run-42".to_string())
    );
    assert_eq!(receipt.results.len(), 1);

    // Fail-closed on stillAlive > 0.
    let alive_json = serde_json::to_vec(&json!({
        "ok": true, "stopped": true, "daemonIndependent": true,
        "summary": { "total": 1, "stopped": 0, "alreadyExited": 0, "stillAlive": 1, "unknown": 0 },
        "results": []
    }))
    .expect("json");
    let fail = trigger_v022_emergency_stop_with(
        &EmergencyStopCommandRequest {
            confirmed: true,
            ..Default::default()
        },
        |_, _, _| {
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: alive_json.clone(),
                stderr: Vec::new(),
                timed_out: false,
            })
        },
    )
    .expect_err("stillAlive must fail closed");
    assert_eq!(fail.error_code, "emergency_stop_failed");
}

#[tokio::test]
async fn failure_lineage_status_and_panel_static_security() {
    let tmp = TempDir::new().expect("tempdir");
    let handle = start_test_desktop(&tmp, None).await;
    let (st, before) = send_req(
        handle.addr(),
        handle.auth_token(),
        Method::GET,
        "/desktop/v022/failure-lineage",
        None,
    )
    .await;
    assert_eq!(
        (
            st,
            before["exists"].as_bool(),
            before["recordCount"].as_u64(),
            before["redactionEnabled"].as_bool()
        ),
        (StatusCode::OK, Some(false), Some(0), Some(true))
    );

    let jsonl_path = tmp.path().join(DEFAULT_FAILURE_LINEAGE_REL_PATH);
    let ev = SomaFailureLineageEvent {
        schema_version: 1,
        source: "axon-soma".into(),
        failure_class: SomaFailureCategory::Timeout,
        failure_signature: "sig-timeout-1".into(),
        failure_reason: None,
        target_module: Some("apps/soma-desktop".into()),
        summary: "mock timeout event".into(),
        sanitized_summary: String::new(),
        occurred_at_ms: 1_700_000_000_000,
        created_at_ms: 0,
        request_id: Some("req-1".into()),
        slot_id: None,
        model: None,
    };
    append_failure_lineage_jsonl(&jsonl_path, &ev).expect("append jsonl");

    let (st, after) = send_req(
        handle.addr(),
        handle.auth_token(),
        Method::GET,
        "/desktop/v022/failure-lineage",
        None,
    )
    .await;
    assert_eq!(
        (st, after["exists"].as_bool(), after["recordCount"].as_u64()),
        (StatusCode::OK, Some(true), Some(1))
    );
    handle.shutdown();

    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let js = std::fs::read_to_string(ui_dir.join("pool_v022_panel.js")).expect("read js");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read html");
    assert!(
        js.lines().count() <= 400,
        "pool_v022_panel.js exceeds 400 lines"
    );
    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
        "eval(",
        "http://",
        "https://",
    ] {
        assert!(
            !js.contains(forbidden),
            "pool_v022_panel.js contains forbidden token: {forbidden}"
        );
    }
    assert!(html.contains("<script src=\"/pool_v022_panel.js\"></script>"));
    assert!(html.contains("id=\"pool-v022-panel-root\""));
}
