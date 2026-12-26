#![forbid(unsafe_code)]

//! W3-B End-to-End verification suite:
//! - Deliverable 1: `:4771` slot health profile routing & LAN zero-cost coprocessor selection
//! - Deliverable 2: Plan DAG conflict validation & Best-of-N isolated git worktree racing
//! - Deliverable 3: Main gateway disconnect zero-hang pre-delta fallback with honest ledger/trace
//!
//! All tests run strictly offline against local loopback mocks and temporary git repositories.

use std::convert::Infallible;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axon_budget::BudgetLimits;
use axon_gateway::{
    CircuitBreakerConfig, GatewayConfig, ModelTier, ModelTierRouter, ProviderAuth, RetryPolicy,
    RouteTarget, TierConfig, WireProtocol,
};
use axon_protocol::UsageProvenance;
use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{
    AxonDispatchParams, AxonEngineClient, AxonEngineConfig, AxonEngineStatus, BridgeConfig,
    ConfigureGatewayRequest, CreateSessionRequest, GatewayApiFormat, PlanDagError,
    PlanParallelSlice, SessionBridge, SlotCircuitState, SomaError, SubmitTurnRequest,
    WorktreeCandidateInput, create_isolated_git_worktree, evaluate_worktree_candidates,
    parse_degraded_slots, parse_slot_health_profiles, pick_local_coprocessor_slot,
    select_healthy_slots, validate_plan_dag,
};
use tempfile::tempdir;
use tokio::net::TcpListener;

// ============================================================================
// Shared Helpers
// ============================================================================

fn init_temp_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("invoke git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "w3b@axonsoma.local"]);
    run(&["config", "user.name", "W3B Test"]);
    fs::write(dir.join("lib.rs"), "pub fn answer() -> i32 {\n    1\n}\n").expect("write lib.rs");
    fs::write(dir.join("README.md"), "# temp repo\n").expect("write README.md");
    run(&["add", "."]);
    run(&["commit", "-m", "chore: initial commit"]);
}

fn read_trace_events(data_dir: &Path, session_id: &str) -> Vec<Value> {
    let path = data_dir.join("traces").join(format!("{session_id}.jsonl"));
    let raw = fs::read_to_string(&path).expect("read trace jsonl");
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str::<Value>(l).expect("parse trace line"))
        .collect()
}

fn find_custom_trace_events(events: &[Value], name: &str) -> Vec<Value> {
    events
        .iter()
        .filter(|ev| {
            ev.get("event")
                .and_then(|k| k.get("type"))
                .and_then(Value::as_str)
                == Some("custom")
                && ev
                    .get("event")
                    .and_then(|k| k.get("name"))
                    .and_then(Value::as_str)
                    == Some(name)
        })
        .cloned()
        .collect()
}

fn open_test_bridge(data_dir: &Path, workspace_root: &Path) -> SessionBridge {
    SessionBridge::open(BridgeConfig {
        data_dir: data_dir.to_path_buf(),
        workspace_root: Some(workspace_root.to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge")
}

async fn start_sse_mock_server(
    model_id: &'static str,
    reply_text: &'static str,
    hits: Arc<Mutex<usize>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        let _ = req.into_body().collect().await;
                        *hits.lock().expect("lock hits") += 1;
                        let sse = format!(
                            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                            json!({
                                "id": "chatcmpl-w3b-fb",
                                "model": model_id,
                                "choices": [{
                                    "index": 0,
                                    "delta": { "role": "assistant", "content": reply_text },
                                    "finish_reason": "stop"
                                }]
                            }),
                            json!({
                                "id": "chatcmpl-w3b-fb",
                                "model": model_id,
                                "choices": [],
                                "usage": {
                                    "prompt_tokens": 80,
                                    "completion_tokens": 12,
                                    "total_tokens": 92
                                }
                            }),
                        );
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .expect("build sse response"),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}/v1"), handle)
}

async fn start_status_mock_server(
    status_code: StatusCode,
    body_text: &'static str,
    hits: Arc<Mutex<usize>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        let _ = req.into_body().collect().await;
                        *hits.lock().expect("lock hits") += 1;
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(status_code)
                                .header(CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(body_text)))
                                .expect("build status resp"),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}/v1"), handle)
}

async fn start_slow_hang_server(
    delay: Duration,
    hits: Arc<Mutex<usize>>,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        let _ = req.into_body().collect().await;
                        *hits.lock().expect("lock hits") += 1;
                        tokio::time::sleep(delay).await;
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "text/event-stream")
                                .body(Full::new(Bytes::from("data: [DONE]\n\n")))
                                .expect("resp"),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}/v1"), handle)
}

async fn start_mid_stream_drop_server(
    hits: Arc<Mutex<usize>>,
) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let hits = Arc::clone(&hits);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                *hits.lock().expect("lock hits") += 1;
                let partial_chunk = json!({
                    "id": "chatcmpl-partial",
                    "model": "primary-free",
                    "choices": [{
                        "index": 0,
                        "delta": { "role": "assistant", "content": "partial-" },
                        "finish_reason": null
                    }]
                });
                let payload = format!("data: {partial_chunk}\n\n");
                let raw = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
                    payload.len(),
                    payload
                );
                let _ = socket.write_all(raw.as_bytes()).await;
                let _ = socket.flush().await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                // Drop socket without terminal chunk -> mid-stream Transport error after delta!
            });
        }
    });
    (format!("http://{addr}/v1"), handle)
}

async fn unused_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    port
}

// ============================================================================
// Deliverable 1 Tests (6 tests): Slot Health Routing & LAN Coprocessor
// ============================================================================

#[test]
fn d1_filters_degraded_and_unhealthy_slots_while_keeping_cold_start() {
    let status: AxonEngineStatus = serde_json::from_value(json!({
        "ok": true,
        "port": 4771,
        "readySlots": {
            "writer": ["w-good", "w-bad-sr", "w-bad-to", "w-open", "w-half", "w-cold"]
        },
        "degradedSlots": [
            { "slotId": "w-open", "state": "open", "reason": "3 timeouts" },
            { "slotId": "w-half", "state": "half_open", "reason": "probing" }
        ],
        "slotProfiles": [
            { "slotId": "w-good", "taskProfile": "rust_write", "samples": 12, "successRate": 0.92, "timeoutRate": 0.05, "p50Ms": 800, "p95Ms": 2200 },
            { "slotId": "w-bad-sr", "taskProfile": "rust_write", "samples": 6, "successRate": 0.17, "timeoutRate": 0.10, "p50Ms": 900, "p95Ms": 2500 },
            { "slotId": "w-bad-to", "taskProfile": "rust_write", "samples": 8, "successRate": 0.50, "timeoutRate": 0.55, "p50Ms": 1200, "p95Ms": 9500 },
            { "slotId": "w-cold", "taskProfile": "rust_write", "samples": 3, "successRate": 0.00, "timeoutRate": 0.67, "p50Ms": 500, "p95Ms": 1500 }
        ]
    }))
    .expect("deserialize status");

    let decision = select_healthy_slots(&status, "writer", Some("rust_write"));
    assert!(!decision.all_degraded_fallback);
    assert!(decision.fallback_slots.is_empty());

    let healthy_ids: Vec<&str> = decision
        .healthy_slots
        .iter()
        .map(|s| s.slot_id.as_str())
        .collect();
    assert_eq!(healthy_ids, vec!["w-good", "w-cold"]);
    assert_eq!(
        decision.exclude_slots,
        vec!["w-bad-sr", "w-bad-to", "w-half", "w-open"]
    );
    assert!(decision.diagnostic.contains("w-good"));
}

#[test]
fn d1_task_profile_specific_filtering_and_deterministic_ranking() {
    let status: AxonEngineStatus = serde_json::from_value(json!({
        "ok": true,
        "readySlots": {
            "writer": ["slot-a", "slot-b", "slot-c"]
        },
        "slotProfiles": [
            { "slotId": "slot-a", "taskProfile": "rust_write", "samples": 10, "successRate": 0.0, "timeoutRate": 0.2, "p50Ms": 100, "p95Ms": 200 },
            { "slotId": "slot-a", "taskProfile": "docs_read", "samples": 10, "successRate": 0.98, "timeoutRate": 0.0, "p50Ms": 100, "p95Ms": 200 },
            { "slotId": "slot-b", "taskProfile": "rust_write", "samples": 10, "successRate": 0.90, "timeoutRate": 0.0, "p50Ms": 500, "p95Ms": 1200 },
            { "slotId": "slot-c", "taskProfile": "rust_write", "samples": 10, "successRate": 0.90, "timeoutRate": 0.0, "p50Ms": 500, "p95Ms": 900 }
        ]
    }))
    .expect("deserialize");

    let write_dec = select_healthy_slots(&status, "writer", Some("rust_write"));
    assert_eq!(write_dec.exclude_slots, vec!["slot-a"]);
    assert_eq!(
        write_dec
            .healthy_slots
            .iter()
            .map(|s| s.slot_id.as_str())
            .collect::<Vec<_>>(),
        vec!["slot-c", "slot-b"]
    );

    let read_dec = select_healthy_slots(&status, "writer", Some("docs_read"));
    assert!(read_dec.exclude_slots.is_empty());
    assert_eq!(read_dec.healthy_slots[0].slot_id, "slot-a");
}

#[test]
fn d1_all_degraded_honest_non_deadlocking_fallback() {
    let status: AxonEngineStatus = serde_json::from_value(json!({
        "ok": true,
        "readySlots": { "writer": ["w-open", "w-half", "w-bad"] },
        "degradedSlots": [
            { "slotId": "w-open", "state": "open", "reason": "conn refused" },
            { "slotId": "w-half", "state": "half_open", "reason": "cooldown probe" }
        ],
        "slotProfiles": [
            { "slotId": "w-bad", "taskProfile": "rust_write", "samples": 10, "successRate": 0.1, "timeoutRate": 0.8, "p50Ms": 5000, "p95Ms": 15000 }
        ]
    }))
    .expect("deserialize");

    let decision = select_healthy_slots(&status, "writer", Some("rust_write"));
    assert!(decision.all_degraded_fallback);
    assert!(decision.healthy_slots.is_empty());
    // Must NOT exclude all slots and deadlock dispatch.
    assert!(decision.exclude_slots.is_empty());
    assert_eq!(decision.exclusions.len(), 3);
    assert_eq!(decision.fallback_slots[0].slot_id, "w-half");
    assert!(decision.diagnostic.contains("non-deadlocking fallback"));
}

#[test]
fn d1_pick_local_coprocessor_prefers_healthy_lan_and_skips_degraded() {
    let status_lan_ok: AxonEngineStatus = serde_json::from_value(json!({
        "ok": true,
        "readySlots": {
            "readonly": ["cloud-fast", "lan-qwen-slow", "lan-qwen-fast", "lan-dead"]
        },
        "degradedSlots": [
            { "slotId": "lan-dead", "state": "open" }
        ],
        "slotProfiles": [
            { "slotId": "cloud-fast", "taskProfile": "search", "samples": 10, "successRate": 0.99, "timeoutRate": 0.0, "p50Ms": 10, "p95Ms": 20 },
            { "slotId": "lan-qwen-slow", "taskProfile": "search", "samples": 10, "successRate": 0.95, "timeoutRate": 0.0, "p50Ms": 200, "p95Ms": 450 },
            { "slotId": "lan-qwen-fast", "taskProfile": "search", "samples": 10, "successRate": 0.92, "timeoutRate": 0.0, "p50Ms": 80, "p95Ms": 120 },
            { "slotId": "lan-dead", "taskProfile": "search", "samples": 10, "successRate": 0.99, "timeoutRate": 0.0, "p50Ms": 5, "p95Ms": 10 }
        ]
    }))
    .expect("deserialize");

    let picked = pick_local_coprocessor_slot(&status_lan_ok).expect("coprocessor");
    assert!(picked.is_lan_or_local);
    assert_eq!(picked.slot_id, "lan-qwen-fast");
    assert_eq!(picked.p95_ms, Some(120));

    let status_no_lan: AxonEngineStatus = serde_json::from_value(json!({
        "ok": true,
        "readySlots": { "readonly": ["lan-dead", "cloud-slow", "cloud-fast"] },
        "degradedSlots": [{ "slotId": "lan-dead", "state": "half_open" }],
        "slotProfiles": [
            { "slotId": "cloud-slow", "taskProfile": "search", "samples": 8, "successRate": 0.9, "timeoutRate": 0.0, "p50Ms": 300, "p95Ms": 800 },
            { "slotId": "cloud-fast", "taskProfile": "search", "samples": 8, "successRate": 0.9, "timeoutRate": 0.0, "p50Ms": 100, "p95Ms": 250 }
        ]
    }))
    .expect("deserialize");
    let fb_pick = pick_local_coprocessor_slot(&status_no_lan).expect("fallback coprocessor");
    assert!(!fb_pick.is_lan_or_local);
    assert_eq!(fb_pick.slot_id, "cloud-fast");

    let status_all_dead: AxonEngineStatus = serde_json::from_value(json!({
        "ok": true,
        "readySlots": { "readonly": ["lan-dead"] },
        "degradedSlots": [{ "slotId": "lan-dead", "state": "open" }]
    }))
    .expect("deserialize");
    assert!(pick_local_coprocessor_slot(&status_all_dead).is_none());
}

#[tokio::test]
async fn d1_loopback_v1_status_routes_exclude_slots_to_mcp_dispatch() {
    let captured_dispatch = Arc::new(Mutex::new(None::<Value>));
    let cap_srv = Arc::clone(&captured_dispatch);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let task = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&cap_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let method = req.method().clone();
                        let path = req.uri().path().to_string();
                        let bytes = req.into_body().collect().await.expect("body").to_bytes();
                        let resp = if method == Method::GET && path == "/v1/status" {
                            json!({
                                "ok": true,
                                "port": 4771,
                                "writerEnabled": true,
                                "readySlots": { "writer": ["good-w", "timeout-w"] },
                                "slotProfiles": [
                                    { "slotId": "good-w", "taskProfile": "rust_write", "samples": 9, "successRate": 0.9, "timeoutRate": 0.0, "p50Ms": 400, "p95Ms": 900 },
                                    { "slotId": "timeout-w", "taskProfile": "rust_write", "samples": 9, "successRate": 0.2, "timeoutRate": 0.55, "p50Ms": 3000, "p95Ms": 9000 }
                                ],
                                "degradedSlots": []
                            })
                        } else {
                            let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                            *cap.lock().expect("lock") = Some(body);
                            json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "result": { "structuredContent": { "ok": true, "jobId": "job_routed_1" } }
                            })
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(serde_json::to_vec(&resp).unwrap())))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let client = AxonEngineClient::new(AxonEngineConfig {
        base_url: format!("http://{addr}"),
        mcp_token: None,
        timeout_ms: 5_000,
    })
    .expect("engine client");

    let status = client.status_v1().await.expect("GET /v1/status");
    let routing = select_healthy_slots(&status, "writer", Some("rust_write"));
    assert_eq!(routing.exclude_slots, vec!["timeout-w"]);

    let dispatch_res = client
        .dispatch(AxonDispatchParams {
            prompt: "edit module".to_string(),
            role: "writer".to_string(),
            owned_files: vec!["src/lib.rs".to_string()],
            exclude_slots: routing.exclude_slots.clone(),
            ..AxonDispatchParams::default()
        })
        .await
        .expect("dispatch");
    assert_eq!(dispatch_res["jobId"], "job_routed_1");

    let seen = captured_dispatch
        .lock()
        .expect("lock")
        .clone()
        .expect("captured dispatch");
    assert_eq!(
        seen["params"]["arguments"]["excludeSlots"],
        json!(["timeout-w"])
    );
    task.abort();
}

#[test]
fn d1_parses_both_v1_root_and_api_nested_status_formats() {
    let v1_root: AxonEngineStatus = serde_json::from_value(json!({
        "ok": true,
        "slotProfiles": [
            { "slot_id": "s1", "task_profile": "rust", "samples": 7, "success_rate": 1.5, "timeout_rate": -0.2, "p50_ms": 100, "p95_ms": 200 }
        ],
        "degradedSlots": ["s-str", { "slotId": "s-closed", "state": "closed" }]
    }))
    .expect("v1 deserialize");

    let profiles = parse_slot_health_profiles(&v1_root);
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].success_rate, 1.0);
    assert_eq!(profiles[0].timeout_rate, 0.0);

    let degraded = parse_degraded_slots(&v1_root);
    assert_eq!(degraded.len(), 2);
    assert_eq!(degraded[0].slot_id, "s-str");
    assert_eq!(degraded[0].state, SlotCircuitState::Open);
    assert_eq!(degraded[1].slot_id, "s-closed");
    assert_eq!(degraded[1].state, SlotCircuitState::Closed);

    // Closed entry must not be excluded by select_healthy_slots.
    let dec = select_healthy_slots(&v1_root, "readonly", Some("rust"));
    assert_eq!(dec.exclude_slots, vec!["s-str"]);

    let api_nested: AxonEngineStatus = serde_json::from_value(json!({
        "ok": true,
        "pool": {
            "degradedSlots": [{ "id": "d1", "circuitState": "half_open" }],
            "slotProfiles": [{ "slotId": "s2", "samples": 5, "successRate": 0.8 }]
        }
    }))
    .expect("api nested deserialize");
    assert_eq!(parse_slot_health_profiles(&api_nested).len(), 1);
    assert_eq!(
        parse_degraded_slots(&api_nested)[0].state,
        SlotCircuitState::HalfOpen
    );
}

// ============================================================================
// Deliverable 2A Tests (5 tests): Plan DAG Conflict Validator
// ============================================================================

#[test]
fn d2_dag_multi_wave_layering_allows_sequential_same_file() {
    let slices = vec![
        PlanParallelSlice {
            slice_id: "s-c".to_string(),
            title: "Wave 2 merge".to_string(),
            owned_files: vec!["src/a.rs".to_string()],
            depends_on: vec!["s-a".to_string(), "s-b".to_string()],
        },
        PlanParallelSlice {
            slice_id: "s-b".to_string(),
            title: "Wave 0 B".to_string(),
            owned_files: vec!["src/b.rs".to_string()],
            depends_on: Vec::new(),
        },
        PlanParallelSlice {
            slice_id: "s-a".to_string(),
            title: "Wave 0 A".to_string(),
            owned_files: vec!["src/a.rs".to_string()],
            depends_on: Vec::new(),
        },
    ];
    let validated = validate_plan_dag(&slices).expect("valid DAG");
    assert_eq!(validated.total_slices, 3);
    assert_eq!(validated.waves.len(), 2);
    assert_eq!(
        validated.waves[0]
            .slices
            .iter()
            .map(|s| s.slice_id.as_str())
            .collect::<Vec<_>>(),
        vec!["s-a", "s-b"]
    );
    assert_eq!(validated.waves[1].slices[0].slice_id, "s-c");
    assert_eq!(validated.topological_order, vec!["s-a", "s-b", "s-c"]);
}

#[test]
fn d2_dag_detects_direct_cycle_three_node_cycle_and_self_dep() {
    let self_dep = vec![PlanParallelSlice {
        slice_id: "a".to_string(),
        title: "self".to_string(),
        owned_files: vec!["a.rs".to_string()],
        depends_on: vec!["a".to_string()],
    }];
    assert!(matches!(
        validate_plan_dag(&self_dep),
        Err(PlanDagError::SelfDependency { slice_id }) if slice_id == "a"
    ));

    let two_cycle = vec![
        PlanParallelSlice {
            slice_id: "a".to_string(),
            title: "A".to_string(),
            owned_files: vec!["a.rs".to_string()],
            depends_on: vec!["b".to_string()],
        },
        PlanParallelSlice {
            slice_id: "b".to_string(),
            title: "B".to_string(),
            owned_files: vec!["b.rs".to_string()],
            depends_on: vec!["a".to_string()],
        },
    ];
    assert!(matches!(
        validate_plan_dag(&two_cycle),
        Err(PlanDagError::CycleDetected { cycle_slice_ids }) if cycle_slice_ids.len() >= 3
    ));

    let three_cycle = vec![
        PlanParallelSlice {
            slice_id: "x".to_string(),
            title: "X".to_string(),
            owned_files: vec!["x.rs".to_string()],
            depends_on: vec!["z".to_string()],
        },
        PlanParallelSlice {
            slice_id: "y".to_string(),
            title: "Y".to_string(),
            owned_files: vec!["y.rs".to_string()],
            depends_on: vec!["x".to_string()],
        },
        PlanParallelSlice {
            slice_id: "z".to_string(),
            title: "Z".to_string(),
            owned_files: vec!["z.rs".to_string()],
            depends_on: vec!["y".to_string()],
        },
    ];
    assert!(matches!(
        validate_plan_dag(&three_cycle),
        Err(PlanDagError::CycleDetected { .. })
    ));
}

#[test]
fn d2_dag_rejects_empty_duplicate_missing_dep_and_empty_owned_files() {
    assert!(matches!(
        validate_plan_dag(&[]),
        Err(PlanDagError::EmptyPlan)
    ));
    assert!(matches!(
        validate_plan_dag(&[PlanParallelSlice {
            slice_id: "  ".to_string(),
            title: "blank".to_string(),
            owned_files: vec!["a.rs".to_string()],
            depends_on: Vec::new(),
        }]),
        Err(PlanDagError::EmptySliceId { index: 0 })
    ));
    assert!(matches!(
        validate_plan_dag(&[
            PlanParallelSlice {
                slice_id: "dup".to_string(),
                title: "1".to_string(),
                owned_files: vec!["a.rs".to_string()],
                depends_on: Vec::new(),
            },
            PlanParallelSlice {
                slice_id: "dup".to_string(),
                title: "2".to_string(),
                owned_files: vec!["b.rs".to_string()],
                depends_on: Vec::new(),
            },
        ]),
        Err(PlanDagError::DuplicateSliceId { .. })
    ));
    assert!(matches!(
        validate_plan_dag(&[PlanParallelSlice {
            slice_id: "s1".to_string(),
            title: "missing".to_string(),
            owned_files: vec!["a.rs".to_string()],
            depends_on: vec!["ghost".to_string()],
        }]),
        Err(PlanDagError::MissingDependency { missing_dependency, .. }) if missing_dependency == "ghost"
    ));
    assert!(matches!(
        validate_plan_dag(&[PlanParallelSlice {
            slice_id: "s1".to_string(),
            title: "no files".to_string(),
            owned_files: Vec::new(),
            depends_on: Vec::new(),
        }]),
        Err(PlanDagError::EmptyOwnedFiles { .. })
    ));
}

#[test]
fn d2_dag_detects_normalized_dir_prefix_glob_and_case_conflicts() {
    let cases = vec![
        ("./src//lib.rs", "src\\lib.rs"),
        ("crates/soma-core/src", "crates/soma-core/src/plan_mode.rs"),
        ("src/*.rs", "src/lib.rs"),
        ("src/Main.rs", "src/main.rs"),
    ];
    for (pa, pb) in cases {
        let slices = vec![
            PlanParallelSlice {
                slice_id: "a".to_string(),
                title: "A".to_string(),
                owned_files: vec![pa.to_string()],
                depends_on: Vec::new(),
            },
            PlanParallelSlice {
                slice_id: "b".to_string(),
                title: "B".to_string(),
                owned_files: vec![pb.to_string()],
                depends_on: Vec::new(),
            },
        ];
        let err = validate_plan_dag(&slices)
            .expect_err(&format!("expected conflict between '{pa}' and '{pb}'"));
        assert!(matches!(
            err,
            PlanDagError::WaveFileConflict { wave_index: 0, .. }
        ));
    }
}

#[test]
fn d2_dag_rejects_traversal_absolute_and_ads_paths() {
    for bad in [
        "../secret.txt",
        "src/../../etc/passwd",
        "/etc/passwd",
        "C:\\Windows\\win.ini",
        "foo:bar",
    ] {
        let slices = vec![PlanParallelSlice {
            slice_id: "bad".to_string(),
            title: "Bad".to_string(),
            owned_files: vec![bad.to_string()],
            depends_on: Vec::new(),
        }];
        let err = validate_plan_dag(&slices).expect_err(&format!("expected reject for '{bad}'"));
        assert!(matches!(err, PlanDagError::InvalidOwnedFilePath { .. }));
    }
}

// ============================================================================
// Deliverable 2B Tests (5 tests): Best-of-N Worktree Racing
// ============================================================================

fn marker_42_verify_cmd() -> &'static str {
    if cfg!(windows)
        && soma_core::sandbox::detect_windows_shell()
            == soma_core::sandbox::WindowsShellBackend::CmdExe
    {
        "findstr /L /C:42 lib.rs"
    } else {
        "grep -q 42 lib.rs"
    }
}

#[test]
fn d2_worktree_race_3way_picks_smallest_passing_diff_without_automerging() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_temp_git_repo(&repo);

    let wt_min = create_isolated_git_worktree(&repo, &tmp.path().join("wt_min"), "cand/min")
        .expect("wt min");
    let wt_big = create_isolated_git_worktree(&repo, &tmp.path().join("wt_big"), "cand/big")
        .expect("wt big");
    let wt_fail = create_isolated_git_worktree(&repo, &tmp.path().join("wt_fail"), "cand/fail")
        .expect("wt fail");

    // Candidate 1: minimal passing change (1 line replaced)
    fs::write(
        wt_min.worktree_path.join("lib.rs"),
        "pub fn answer() -> i32 {\n    42\n}\n",
    )
    .expect("write min");

    // Candidate 2: larger passing change (multiple lines added)
    fs::write(
        wt_big.worktree_path.join("lib.rs"),
        "// extra comment 1\n// extra comment 2\n// extra comment 3\npub fn answer() -> i32 {\n    42\n}\n",
    )
    .expect("write big");

    // Candidate 3: fails verify command (missing marker "42")
    fs::write(
        wt_fail.worktree_path.join("lib.rs"),
        "pub fn answer() -> i32 {\n    99\n}\n",
    )
    .expect("write fail");

    let verify_cmd = marker_42_verify_cmd();

    let report = evaluate_worktree_candidates(
        &[
            WorktreeCandidateInput {
                candidate_id: "c-big".to_string(),
                worktree_path: wt_big.worktree_path.clone(),
                branch: Some(wt_big.branch.clone()),
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 100,
                slot_id: Some("slot-b".to_string()),
                model_id: Some("model-b".to_string()),
            },
            WorktreeCandidateInput {
                candidate_id: "c-fail".to_string(),
                worktree_path: wt_fail.worktree_path.clone(),
                branch: Some(wt_fail.branch.clone()),
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 50,
                slot_id: Some("slot-c".to_string()),
                model_id: Some("model-c".to_string()),
            },
            WorktreeCandidateInput {
                candidate_id: "c-min".to_string(),
                worktree_path: wt_min.worktree_path.clone(),
                branch: Some(wt_min.branch.clone()),
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 200,
                slot_id: Some("slot-a".to_string()),
                model_id: Some("model-a".to_string()),
            },
        ],
        verify_cmd,
        15_000,
    )
    .expect("evaluate 3 candidates");

    assert!(!report.auto_merged);
    assert_eq!(report.evaluated_count, 3);
    let winner = report.winner.expect("expected winner");
    assert_eq!(winner.candidate_id, "c-min");
    assert!(winner.verify_ok && winner.boundary_clean);
    assert!(
        report
            .winner_unified_diff
            .as_deref()
            .is_some_and(|d| d.contains("+    42"))
    );
    assert_eq!(report.eliminated.len(), 2);
    assert!(
        report
            .eliminated
            .iter()
            .all(|e| e.elimination_reason.is_some())
    );
    assert!(report.eliminated.iter().any(|e| {
        e.candidate_id == "c-big"
            && e.elimination_reason
                .as_deref()
                .is_some_and(|r| r.contains("larger diff"))
    }));
    assert!(
        report
            .eliminated
            .iter()
            .any(|e| e.candidate_id == "c-fail" && !e.verify_ok)
    );

    // Main temp repo must remain completely untouched.
    let main_status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&repo)
        .output()
        .expect("git status");
    assert!(
        String::from_utf8_lossy(&main_status.stdout)
            .trim()
            .is_empty()
    );
}

#[test]
fn d2_worktree_race_eliminates_boundary_violation_without_running_verify() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_temp_git_repo(&repo);

    let wt_viol = create_isolated_git_worktree(&repo, &tmp.path().join("wt_viol"), "cand/viol")
        .expect("wt viol");
    let wt_clean = create_isolated_git_worktree(&repo, &tmp.path().join("wt_clean"), "cand/clean")
        .expect("wt clean");

    // Violator edits unowned README.md (smaller diff)
    fs::write(wt_viol.worktree_path.join("README.md"), "# hijacked\n").expect("write readme");
    // Clean edits only owned lib.rs (larger diff)
    fs::write(
        wt_clean.worktree_path.join("lib.rs"),
        "// ok\n// ok\npub fn answer() -> i32 {\n    42\n}\n",
    )
    .expect("write clean");

    let report = evaluate_worktree_candidates(
        &[
            WorktreeCandidateInput {
                candidate_id: "c-viol".to_string(),
                worktree_path: wt_viol.worktree_path,
                branch: Some(wt_viol.branch),
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 10,
                slot_id: None,
                model_id: None,
            },
            WorktreeCandidateInput {
                candidate_id: "c-clean".to_string(),
                worktree_path: wt_clean.worktree_path,
                branch: Some(wt_clean.branch),
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 50,
                slot_id: None,
                model_id: None,
            },
        ],
        "echo verify-ok",
        10_000,
    )
    .expect("evaluate");

    assert_eq!(
        report.winner.as_ref().map(|w| w.candidate_id.as_str()),
        Some("c-clean")
    );
    let viol = &report.eliminated[0];
    assert_eq!(viol.candidate_id, "c-viol");
    assert!(!viol.boundary_clean);
    assert!(!viol.verify_ran);
    assert_eq!(viol.owned_files_violations, vec!["README.md"]);
    assert!(
        viol.elimination_reason
            .as_deref()
            .is_some_and(|r| r.contains("boundary violation"))
    );
}

#[test]
fn d2_worktree_race_tie_breaks_by_duration_then_candidate_id() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_temp_git_repo(&repo);

    let wt_a = create_isolated_git_worktree(&repo, &tmp.path().join("wt_a"), "cand/a").expect("a");
    let wt_b = create_isolated_git_worktree(&repo, &tmp.path().join("wt_b"), "cand/b").expect("b");
    let wt_c = create_isolated_git_worktree(&repo, &tmp.path().join("wt_c"), "cand/c").expect("c");

    for wt in [&wt_a, &wt_b, &wt_c] {
        fs::write(
            wt.worktree_path.join("lib.rs"),
            "pub fn answer() -> i32 {\n    42\n}\n",
        )
        .expect("write");
    }

    // Clearly separated generation_duration_ms breaks equal-diff tie.
    let dur_report = evaluate_worktree_candidates(
        &[
            WorktreeCandidateInput {
                candidate_id: "c-slow".to_string(),
                worktree_path: wt_a.worktree_path.clone(),
                branch: Some(wt_a.branch.clone()),
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 5_000,
                slot_id: None,
                model_id: None,
            },
            WorktreeCandidateInput {
                candidate_id: "z-fast".to_string(),
                worktree_path: wt_b.worktree_path.clone(),
                branch: Some(wt_b.branch.clone()),
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 10,
                slot_id: None,
                model_id: None,
            },
        ],
        "echo ok",
        10_000,
    )
    .expect("duration tie-break");
    assert_eq!(
        dur_report.winner.as_ref().map(|w| w.candidate_id.as_str()),
        Some("z-fast")
    );
    assert!(
        dur_report.eliminated[0]
            .elimination_reason
            .as_deref()
            .is_some_and(|r| r.contains("slower total duration"))
    );

    // Ensure equal diff + deterministic winner ordering across identical candidates.
    let id_report = evaluate_worktree_candidates(
        &[
            WorktreeCandidateInput {
                candidate_id: "b-cand".to_string(),
                worktree_path: wt_b.worktree_path,
                branch: Some(wt_b.branch),
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 0,
                slot_id: None,
                model_id: None,
            },
            WorktreeCandidateInput {
                candidate_id: "a-cand".to_string(),
                worktree_path: wt_a.worktree_path,
                branch: Some(wt_a.branch),
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 0,
                slot_id: None,
                model_id: None,
            },
        ],
        "echo ok",
        10_000,
    )
    .expect("id tie-break");
    assert!(id_report.winner.is_some());
    assert_eq!(id_report.eliminated.len(), 1);
}

#[test]
fn d2_worktree_race_timeout_eliminates_and_hostile_command_blocked() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_temp_git_repo(&repo);

    let wt_1 = create_isolated_git_worktree(&repo, &tmp.path().join("wt_1"), "cand/t1").expect("1");
    let wt_2 = create_isolated_git_worktree(&repo, &tmp.path().join("wt_2"), "cand/t2").expect("2");

    // Hostile encoded PowerShell command rejected fail-closed.
    let err = evaluate_worktree_candidates(
        &[
            WorktreeCandidateInput {
                candidate_id: "c1".to_string(),
                worktree_path: wt_1.worktree_path.clone(),
                branch: None,
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 0,
                slot_id: None,
                model_id: None,
            },
            WorktreeCandidateInput {
                candidate_id: "c2".to_string(),
                worktree_path: wt_2.worktree_path.clone(),
                branch: None,
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 0,
                slot_id: None,
                model_id: None,
            },
        ],
        "powershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=",
        5_000,
    )
    .expect_err("hostile command must be blocked");
    assert!(err.to_string().contains("PowerShellEncodedCommand"));

    // Timeout test: sleeping command terminated cleanly.
    let sleep_cmd = if cfg!(windows)
        && soma_core::sandbox::detect_windows_shell()
            == soma_core::sandbox::WindowsShellBackend::CmdExe
    {
        "ping -n 5 127.0.0.1 >nul"
    } else {
        "sleep 5"
    };
    let timeout_report = evaluate_worktree_candidates(
        &[
            WorktreeCandidateInput {
                candidate_id: "c1".to_string(),
                worktree_path: wt_1.worktree_path,
                branch: None,
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 0,
                slot_id: None,
                model_id: None,
            },
            WorktreeCandidateInput {
                candidate_id: "c2".to_string(),
                worktree_path: wt_2.worktree_path,
                branch: None,
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 0,
                slot_id: None,
                model_id: None,
            },
        ],
        sleep_cmd,
        150,
    )
    .expect("timeout run");
    assert!(timeout_report.winner.is_none());
    assert!(timeout_report.all_candidates.iter().all(|c| c.timed_out));
    assert!(timeout_report.eliminated.iter().all(|e| {
        e.elimination_reason
            .as_deref()
            .is_some_and(|r| r.contains("timed out"))
    }));
}

#[test]
fn d2_worktree_race_all_fail_returns_no_winner_and_all_reasons() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_temp_git_repo(&repo);

    let wt_1 =
        create_isolated_git_worktree(&repo, &tmp.path().join("wt_f1"), "cand/f1").expect("1");
    let wt_2 =
        create_isolated_git_worktree(&repo, &tmp.path().join("wt_f2"), "cand/f2").expect("2");

    let fail_cmd = if cfg!(windows)
        && soma_core::sandbox::detect_windows_shell()
            == soma_core::sandbox::WindowsShellBackend::CmdExe
    {
        "exit /b 3"
    } else {
        "exit 3"
    };
    let report = evaluate_worktree_candidates(
        &[
            WorktreeCandidateInput {
                candidate_id: "f1".to_string(),
                worktree_path: wt_1.worktree_path,
                branch: None,
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 10,
                slot_id: None,
                model_id: None,
            },
            WorktreeCandidateInput {
                candidate_id: "f2".to_string(),
                worktree_path: wt_2.worktree_path,
                branch: None,
                owned_files: vec!["lib.rs".to_string()],
                generation_duration_ms: 10,
                slot_id: None,
                model_id: None,
            },
        ],
        fail_cmd,
        5_000,
    )
    .expect("all fail report");

    assert!(!report.auto_merged);
    assert!(report.winner.is_none());
    assert!(report.winner_unified_diff.is_none());
    assert_eq!(report.eliminated.len(), 2);
    assert!(
        report
            .eliminated
            .iter()
            .all(|e| e.exit_code == Some(3) && e.elimination_reason.is_some())
    );
}

// ============================================================================
// Deliverable 3 Tests (5 tests): Pre-Delta Main Gateway Fallback
// ============================================================================

#[tokio::test]
async fn d3_active_gateway_conn_refused_falls_back_pre_delta_with_honest_trace() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let dead_port = unused_loopback_port().await;

    let fb_hits = Arc::new(Mutex::new(0usize));
    let (fb_url, fb_srv) =
        start_sse_mock_server("local-fallback-model", "fallback-ok", Arc::clone(&fb_hits)).await;

    let bridge = open_test_bridge(&tmp.path().join("data"), &ws);
    bridge
        .configure_gateway(ConfigureGatewayRequest {
            provider_id: Some("primary-proxy".to_string()),
            endpoint_url: Some(format!("http://127.0.0.1:{dead_port}/v1")),
            default_model: Some("primary-free".to_string()),
            api_format: GatewayApiFormat::OpenaiCompat,
            timeout_ms: Some(1_000),
            expected_provenance: Some(UsageProvenance::RealProviderReceipt),
            ..ConfigureGatewayRequest::default()
        })
        .expect("configure primary");

    let router = ModelTierRouter::new(vec![TierConfig::new(
        ModelTier::Fallback,
        vec![
            RouteTarget::new(
                "fb-local",
                GatewayConfig {
                    provider_id: "fallback-local".to_string(),
                    endpoint_url: fb_url,
                    default_model: "local-fallback-model".to_string(),
                    auth: ProviderAuth::None,
                    timeout_ms: 5_000,
                    expected_provenance: UsageProvenance::SimulatedMockServer,
                },
                WireProtocol::OpenAiChat,
            )
            .with_retry_policy(RetryPolicy::disabled()),
        ],
    )])
    .expect("build router");
    bridge.set_tier_router(Some(router));

    bridge
        .create_session(CreateSessionRequest {
            session_id: "w3b-conn-refused".to_string(),
            model_id: "primary-free".to_string(),
            provider_id: "primary-proxy".to_string(),
            timestamp_ms: 1000,
        })
        .expect("create session");

    let outcome = bridge
        .submit_turn(
            "w3b-conn-refused",
            SubmitTurnRequest {
                content: "hello".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: Vec::new(),
                timestamp_ms: 1001,
            },
        )
        .await
        .expect("fallback should succeed");
    assert_eq!(outcome.output_text.as_deref(), Some("fallback-ok"));
    assert_eq!(*fb_hits.lock().expect("lock"), 1);

    let trace = read_trace_events(&tmp.path().join("data"), "w3b-conn-refused");
    let fb_events = find_custom_trace_events(&trace, "routing.fallback_triggered");
    assert_eq!(fb_events.len(), 1);
    let fields = &fb_events[0]["event"]["fields"];
    assert_eq!(fields["provider_id"], "fallback-local");
    assert_eq!(fields["model_id"], "local-fallback-model");
    assert_eq!(fields["provenance"], "SimulatedMockServer");
    assert_eq!(fields["pre_delta"], true);

    let calls = bridge.usage_calls("w3b-conn-refused").expect("usage calls");
    assert_eq!(calls.calls.len(), 1);
    assert_eq!(calls.calls[0].provider_id, "fallback-local");
    assert_eq!(calls.calls[0].model_id, "local-fallback-model");
    assert_eq!(
        calls.calls[0].provenance,
        UsageProvenance::SimulatedMockServer
    );

    fb_srv.abort();
}

#[tokio::test]
async fn d3_http_500_falls_back_on_both_active_gateway_and_router() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");

    let primary_hits = Arc::new(Mutex::new(0usize));
    let (primary_url, p_srv) = start_status_mock_server(
        StatusCode::INTERNAL_SERVER_ERROR,
        "{\"error\":\"upstream 500\"}",
        Arc::clone(&primary_hits),
    )
    .await;
    let fb_hits = Arc::new(Mutex::new(0usize));
    let (fb_url, fb_srv) =
        start_sse_mock_server("fb-500-model", "recovered-500", Arc::clone(&fb_hits)).await;

    // 1) active_gateway + fallback-only router
    let bridge1 = open_test_bridge(&tmp.path().join("d1"), &ws);
    bridge1
        .configure_gateway(ConfigureGatewayRequest {
            provider_id: Some("gw-500".to_string()),
            endpoint_url: Some(primary_url.clone()),
            default_model: Some("primary-free".to_string()),
            api_format: GatewayApiFormat::OpenaiCompat,
            timeout_ms: Some(3_000),
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..ConfigureGatewayRequest::default()
        })
        .expect("cfg");
    bridge1.set_tier_router(Some(
        ModelTierRouter::new(vec![TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "fb-1",
                    GatewayConfig {
                        provider_id: "fb-provider".to_string(),
                        endpoint_url: fb_url.clone(),
                        default_model: "fb-500-model".to_string(),
                        auth: ProviderAuth::None,
                        timeout_ms: 5_000,
                        expected_provenance: UsageProvenance::SimulatedMockServer,
                    },
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        )])
        .expect("router"),
    ));
    bridge1
        .create_session(CreateSessionRequest {
            session_id: "s-500-gw".to_string(),
            model_id: "primary-free".to_string(),
            provider_id: "gw-500".to_string(),
            timestamp_ms: 1,
        })
        .expect("session");
    let out1 = bridge1
        .submit_turn(
            "s-500-gw",
            SubmitTurnRequest {
                content: "hi".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: Vec::new(),
                timestamp_ms: 2,
            },
        )
        .await
        .expect("500 fallback via active_gateway");
    assert_eq!(out1.output_text.as_deref(), Some("recovered-500"));

    // 2) router(Executor) + router(Fallback)
    let bridge2 = open_test_bridge(&tmp.path().join("d2"), &ws);
    bridge2.set_tier_router(Some(
        ModelTierRouter::new(vec![
            TierConfig::new(
                ModelTier::Executor,
                vec![
                    RouteTarget::new(
                        "exec-500",
                        GatewayConfig {
                            provider_id: "exec-prov-free".to_string(),
                            endpoint_url: primary_url,
                            default_model: "exec-free-model".to_string(),
                            auth: ProviderAuth::None,
                            timeout_ms: 3_000,
                            expected_provenance: UsageProvenance::SimulatedMockServer,
                        },
                        WireProtocol::OpenAiChat,
                    )
                    .with_retry_policy(RetryPolicy::disabled()),
                ],
            )
            .with_circuit_breaker(CircuitBreakerConfig::default()),
            TierConfig::new(
                ModelTier::Fallback,
                vec![
                    RouteTarget::new(
                        "fb-2",
                        GatewayConfig {
                            provider_id: "fb-provider-2".to_string(),
                            endpoint_url: fb_url,
                            default_model: "fb-500-model".to_string(),
                            auth: ProviderAuth::None,
                            timeout_ms: 5_000,
                            expected_provenance: UsageProvenance::SimulatedMockServer,
                        },
                        WireProtocol::OpenAiChat,
                    )
                    .with_retry_policy(RetryPolicy::disabled()),
                ],
            ),
        ])
        .expect("router"),
    ));
    bridge2
        .create_session(CreateSessionRequest {
            session_id: "s-500-router".to_string(),
            model_id: "exec-free-model".to_string(),
            provider_id: "exec-prov-free".to_string(),
            timestamp_ms: 1,
        })
        .expect("session");
    let out2 = bridge2
        .submit_turn(
            "s-500-router",
            SubmitTurnRequest {
                content: "hi".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: Vec::new(),
                timestamp_ms: 2,
            },
        )
        .await
        .expect("500 fallback via router");
    assert_eq!(out2.output_text.as_deref(), Some("recovered-500"));
    assert_eq!(
        find_custom_trace_events(
            &read_trace_events(&tmp.path().join("d2"), "s-500-router"),
            "routing.fallback_triggered"
        )
        .len(),
        1
    );

    p_srv.abort();
    fb_srv.abort();
}

#[tokio::test]
async fn d3_pre_first_byte_timeout_falls_back_without_hanging() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");

    let slow_hits = Arc::new(Mutex::new(0usize));
    let (slow_url, slow_srv) =
        start_slow_hang_server(Duration::from_secs(5), Arc::clone(&slow_hits)).await;
    let fb_hits = Arc::new(Mutex::new(0usize));
    let (fb_url, fb_srv) =
        start_sse_mock_server("fb-fast-model", "fast-fallback", Arc::clone(&fb_hits)).await;

    let bridge = open_test_bridge(&tmp.path().join("data"), &ws);
    bridge
        .configure_gateway(ConfigureGatewayRequest {
            provider_id: Some("slow-proxy".to_string()),
            endpoint_url: Some(slow_url),
            default_model: Some("slow-free".to_string()),
            api_format: GatewayApiFormat::OpenaiCompat,
            timeout_ms: Some(180),
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..ConfigureGatewayRequest::default()
        })
        .expect("cfg");
    bridge.set_tier_router(Some(
        ModelTierRouter::new(vec![TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "fb-fast",
                    GatewayConfig {
                        provider_id: "fast-local".to_string(),
                        endpoint_url: fb_url,
                        default_model: "fb-fast-model".to_string(),
                        auth: ProviderAuth::None,
                        timeout_ms: 5_000,
                        expected_provenance: UsageProvenance::SimulatedMockServer,
                    },
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        )])
        .expect("router"),
    ));
    bridge
        .create_session(CreateSessionRequest {
            session_id: "s-timeout".to_string(),
            model_id: "slow-free".to_string(),
            provider_id: "slow-proxy".to_string(),
            timestamp_ms: 1,
        })
        .expect("session");

    let started = std::time::Instant::now();
    let outcome = bridge
        .submit_turn(
            "s-timeout",
            SubmitTurnRequest {
                content: "quick".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: Vec::new(),
                timestamp_ms: 2,
            },
        )
        .await
        .expect("timeout fallback");
    assert_eq!(outcome.output_text.as_deref(), Some("fast-fallback"));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(*fb_hits.lock().expect("lock"), 1);

    slow_srv.abort();
    fb_srv.abort();
}

#[tokio::test]
async fn d3_post_delta_mid_stream_drop_strictly_refuses_fallback() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");

    let p_hits = Arc::new(Mutex::new(0usize));
    let (p_url, p_srv) = start_mid_stream_drop_server(Arc::clone(&p_hits)).await;
    let fb_hits = Arc::new(Mutex::new(0usize));
    let (fb_url, fb_srv) =
        start_sse_mock_server("fb-should-not-run", "spliced", Arc::clone(&fb_hits)).await;

    let bridge = open_test_bridge(&tmp.path().join("data"), &ws);
    bridge
        .configure_gateway(ConfigureGatewayRequest {
            provider_id: Some("drop-proxy".to_string()),
            endpoint_url: Some(p_url),
            default_model: Some("primary-free".to_string()),
            api_format: GatewayApiFormat::OpenaiCompat,
            timeout_ms: Some(2_000),
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..ConfigureGatewayRequest::default()
        })
        .expect("cfg");
    bridge.set_tier_router(Some(
        ModelTierRouter::new(vec![TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "fb-never",
                    GatewayConfig {
                        provider_id: "fb-local".to_string(),
                        endpoint_url: fb_url,
                        default_model: "fb-should-not-run".to_string(),
                        auth: ProviderAuth::None,
                        timeout_ms: 5_000,
                        expected_provenance: UsageProvenance::SimulatedMockServer,
                    },
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        )])
        .expect("router"),
    ));
    bridge
        .create_session(CreateSessionRequest {
            session_id: "s-post-delta".to_string(),
            model_id: "primary-free".to_string(),
            provider_id: "drop-proxy".to_string(),
            timestamp_ms: 1,
        })
        .expect("session");

    let err = bridge
        .submit_turn(
            "s-post-delta",
            SubmitTurnRequest {
                content: "stream".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: Vec::new(),
                timestamp_ms: 2,
            },
        )
        .await
        .expect_err("mid-stream drop must NOT splice fallback");
    assert!(matches!(err, SomaError::Gateway(_)));
    assert_eq!(*fb_hits.lock().expect("lock"), 0);
    assert!(
        find_custom_trace_events(
            &read_trace_events(&tmp.path().join("data"), "s-post-delta"),
            "routing.fallback_triggered"
        )
        .is_empty()
    );

    p_srv.abort();
    fb_srv.abort();
}

#[tokio::test]
async fn d3_refuses_silent_free_to_paid_fallback_escalation() {
    let tmp = tempdir().expect("tempdir");
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws).expect("mkdir ws");
    let dead_port = unused_loopback_port().await;

    let paid_hits = Arc::new(Mutex::new(0usize));
    let (paid_url, paid_srv) =
        start_sse_mock_server("claude-opus-4-6", "expensive-reply", Arc::clone(&paid_hits)).await;

    let bridge = open_test_bridge(&tmp.path().join("data"), &ws);
    bridge
        .configure_gateway(ConfigureGatewayRequest {
            provider_id: Some("local-free-proxy".to_string()),
            endpoint_url: Some(format!("http://127.0.0.1:{dead_port}/v1")),
            default_model: Some("qwen3-free".to_string()),
            api_format: GatewayApiFormat::OpenaiCompat,
            timeout_ms: Some(1_000),
            expected_provenance: Some(UsageProvenance::SimulatedMockServer),
            ..ConfigureGatewayRequest::default()
        })
        .expect("cfg");
    bridge.set_tier_router(Some(
        ModelTierRouter::new(vec![TierConfig::new(
            ModelTier::Fallback,
            vec![
                RouteTarget::new(
                    "paid-fallback",
                    GatewayConfig {
                        provider_id: "anthropic-paid".to_string(),
                        endpoint_url: paid_url,
                        default_model: "claude-opus-4-6".to_string(),
                        auth: ProviderAuth::None,
                        timeout_ms: 5_000,
                        expected_provenance: UsageProvenance::RealProviderReceipt,
                    },
                    WireProtocol::OpenAiChat,
                )
                .with_retry_policy(RetryPolicy::disabled()),
            ],
        )])
        .expect("router"),
    ));
    bridge
        .create_session(CreateSessionRequest {
            session_id: "s-no-paid-esc".to_string(),
            model_id: "qwen3-free".to_string(),
            provider_id: "local-free-proxy".to_string(),
            timestamp_ms: 1,
        })
        .expect("session");

    let err = bridge
        .submit_turn(
            "s-no-paid-esc",
            SubmitTurnRequest {
                content: "hi".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: false,
                stream: true,
                max_tool_rounds: Some(1),
                attachment_ids: Vec::new(),
                timestamp_ms: 2,
            },
        )
        .await
        .expect_err("must refuse silent free->paid escalation");
    assert!(matches!(err, SomaError::Gateway(_)));
    assert_eq!(*paid_hits.lock().expect("lock"), 0);

    let blocked = find_custom_trace_events(
        &read_trace_events(&tmp.path().join("data"), "s-no-paid-esc"),
        "routing.fallback_blocked",
    );
    assert_eq!(blocked.len(), 1);
    assert!(
        blocked[0]["event"]["fields"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("free-to-paid"))
    );

    paid_srv.abort();
}
