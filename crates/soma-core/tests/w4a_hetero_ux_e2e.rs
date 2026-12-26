#![forbid(unsafe_code)]

//! W4-A End-to-End verification suite:
//! - Progressive schema zero-bloat + dynamic `load_tools` activation of `plan_validate_dag` & `race_worktree_candidates`
//! - `plan_validate_dag` tool & `POST /v1/sessions/{id}/plan/validate-dag` (valid waves, cycle, conflict, 404)
//! - `race_worktree_candidates` tool & `POST/GET /v1/sessions/{id}/race` on real 3-way temp git worktrees
//!   with SSE `best_of_n_race_completed` broadcast and zero auto-merge into main workspace
//! - `GET /v1/engine/healthy-slots` online ranking, `exclude_slots`, all-degraded fallback, LAN coprocessor,
//!   and graceful offline/unconfigured `standalone_mode` (HTTP 200, never 500)
//! - Optional zero-cost LAN coprocessor pre-summarization (`SOMA_LOCAL_COPROCESSOR=1`), non-LAN refusal,
//!   non-blocking hang timeout fallback, and offline silent fallback
//!
//! All tests run strictly offline against local loopback mocks and temporary git repositories.

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axon_budget::BudgetLimits;
use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::config::load_effective_config_with_env;
use soma_core::{
    ApplyWorktreeRequest, AxonEngineConfig, BridgeConfig, BridgeEvent, BridgeServerConfig,
    CreateSessionRequest, HealthySlotsResponse, InvokeToolRequest, LocalWorkspaceOps,
    PROGRESSIVE_CORE_TOOLS, SessionBridge, SubmitTurnRequest, ToolLoadingMode,
    ValidatePlanDagResponse, create_isolated_git_worktree, start_bridge_server,
};
use tempfile::tempdir;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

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
    run(&["config", "user.email", "w4a@axonsoma.local"]);
    run(&["config", "user.name", "W4A Test"]);
    fs::write(dir.join("lib.rs"), "pub fn answer() -> i32 {\n    1\n}\n").expect("write lib.rs");
    fs::write(dir.join("README.md"), "# temp repo\n").expect("write README.md");
    run(&["add", "."]);
    run(&["commit", "-m", "chore: initial commit"]);
}

fn open_bridge(
    data_dir: &Path,
    workspace_root: &Path,
    engine: Option<AxonEngineConfig>,
) -> SessionBridge {
    SessionBridge::open(BridgeConfig {
        data_dir: data_dir.to_path_buf(),
        workspace_root: Some(workspace_root.to_path_buf()),
        gateway: None,
        engine,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge")
}

fn create_sess(bridge: &SessionBridge, session_id: &str) {
    bridge
        .create_session(CreateSessionRequest {
            session_id: session_id.to_string(),
            model_id: "mock-model".to_string(),
            provider_id: "mock-provider".to_string(),
            timestamp_ms: 1,
        })
        .expect("create session");
}

fn verify_cmd_42() -> &'static str {
    if cfg!(windows)
        && soma_core::sandbox::detect_windows_shell()
            == soma_core::sandbox::WindowsShellBackend::CmdExe
    {
        "findstr /L /C:42 lib.rs"
    } else {
        "grep -q 42 lib.rs"
    }
}

async fn send_http(
    addr: SocketAddr,
    method: Method,
    path: &str,
    json_body: Option<Value>,
) -> (StatusCode, Bytes) {
    let stream = TcpStream::connect(addr).await.expect("connect");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io).await.expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(http::header::HOST, addr.to_string());
    let body = if let Some(val) = json_body {
        builder = builder.header(CONTENT_TYPE, "application/json");
        Bytes::from(serde_json::to_vec(&val).expect("serialize body"))
    } else {
        Bytes::new()
    };
    let req = builder.body(Full::new(body)).expect("build req");
    let resp = sender.send_request(req).await.expect("send req");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, bytes)
}

async fn start_mock_engine_server(
    status_payload: Value,
    dispatch_reply: Value,
    dispatch_delay: Duration,
) -> (
    String,
    Arc<Mutex<Vec<(String, String, Value)>>>,
    tokio::task::JoinHandle<()>,
) {
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let captured_conn = Arc::clone(&captured_srv);
            let status_json = status_payload.clone();
            let dispatch_json = dispatch_reply.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let captured_req = Arc::clone(&captured_conn);
                    let status_req = status_json.clone();
                    let dispatch_req = dispatch_json.clone();
                    async move {
                        let method = req.method().as_str().to_string();
                        let path = req.uri().path().to_string();
                        let raw = req
                            .into_body()
                            .collect()
                            .await
                            .map(|c| c.to_bytes())
                            .unwrap_or_default();
                        let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
                        captured_req
                            .lock()
                            .expect("lock")
                            .push((method, path.clone(), body));
                        let resp_body = match path.as_str() {
                            "/v1/status" | "/api/status" => status_req,
                            "/mcp" => {
                                if !dispatch_delay.is_zero() {
                                    tokio::time::sleep(dispatch_delay).await;
                                }
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 1,
                                    "result": {
                                        "structuredContent": dispatch_req
                                    }
                                })
                            }
                            "/health" => json!({ "ok": true, "mode": "daemon", "port": 4771 }),
                            _ => {
                                return Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(StatusCode::NOT_FOUND)
                                        .header(CONTENT_TYPE, "application/json")
                                        .body(Full::new(Bytes::from_static(
                                            b"{\"error\":\"not found\"}",
                                        )))
                                        .expect("404"),
                                );
                            }
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(
                                    serde_json::to_vec(&resp_body).expect("json"),
                                )))
                                .expect("200"),
                        )
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (format!("http://{addr}"), captured, handle)
}

// ============================================================================
// 1. Progressive Schema Zero-Bloat & load_tools Activation (Tests 1-3)
// ============================================================================

#[test]
fn t01_progressive_core_tools_unchanged_and_new_tools_excluded() {
    assert_eq!(PROGRESSIVE_CORE_TOOLS.len(), 11);
    assert!(!PROGRESSIVE_CORE_TOOLS.contains(&"plan_validate_dag"));
    assert!(!PROGRESSIVE_CORE_TOOLS.contains(&"race_worktree_candidates"));

    let tmp = tempdir().expect("tempdir");
    let ops = LocalWorkspaceOps::new(tmp.path().to_path_buf()).expect("ops");
    let all_schemas = ops.all_schemas();
    assert!(all_schemas.iter().any(|s| s.name == "plan_validate_dag"));
    assert!(
        all_schemas
            .iter()
            .any(|s| s.name == "race_worktree_candidates")
    );

    let r1_bytes: usize = all_schemas
        .iter()
        .filter(|s| PROGRESSIVE_CORE_TOOLS.contains(&s.name.as_str()))
        .map(|s| serde_json::to_vec(s).expect("serialize").len())
        .sum();
    let full_bytes: usize = all_schemas
        .iter()
        .map(|s| serde_json::to_vec(s).expect("serialize").len())
        .sum();
    assert!(r1_bytes < full_bytes);
}

#[tokio::test]
async fn t02_round1_progressive_tool_list_zero_bloat() {
    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), None);
    assert_eq!(bridge.tool_loading_mode(), ToolLoadingMode::Progressive);
    create_sess(&bridge, "prog-zero");

    let eff = bridge
        .effective_tool_names_for_session("prog-zero")
        .expect("eff");
    let expected: Vec<String> = PROGRESSIVE_CORE_TOOLS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(eff, expected);

    let outcome = bridge
        .submit_turn(
            "prog-zero",
            SubmitTurnRequest {
                content: "inspect workspace".to_string(),
                requested_tool_names: eff,
                memory_query: None,
                dry_run: true,
                stream: false,
                max_tool_rounds: None,
                attachment_ids: Vec::new(),
                timestamp_ms: 10,
            },
        )
        .await
        .expect("dry turn");
    let names: Vec<&str> = outcome
        .plan
        .active_tools
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    assert_eq!(names, PROGRESSIVE_CORE_TOOLS);
    assert!(!names.contains(&"plan_validate_dag"));
    assert!(!names.contains(&"race_worktree_candidates"));
}

#[tokio::test]
async fn t03_load_tools_dynamically_activates_dag_and_race_tools() {
    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), None);
    create_sess(&bridge, "load-w4a");

    // Discover via query
    let q_res = bridge
        .invoke_tool_async(
            "load-w4a",
            InvokeToolRequest {
                tool_name: "load_tools".to_string(),
                arguments: json!({ "query": "dag" }),
                timestamp_ms: 1,
            },
        )
        .await
        .expect("query load_tools");
    let q_preview = q_res.result.expect("result").output["preview"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(q_preview.contains("plan_validate_dag"));

    // Activate race_worktree_candidates by exact name
    let n_res = bridge
        .invoke_tool_async(
            "load-w4a",
            InvokeToolRequest {
                tool_name: "load_tools".to_string(),
                arguments: json!({ "names": ["race_worktree_candidates"] }),
                timestamp_ms: 2,
            },
        )
        .await
        .expect("names load_tools");
    let n_preview = n_res.result.expect("result").output["preview"]
        .as_str()
        .unwrap_or("")
        .to_string();
    assert!(n_preview.contains("race_worktree_candidates"));

    let active = bridge
        .session_activated_tools("load-w4a")
        .expect("activated");
    assert!(active.contains(&"plan_validate_dag".to_string()));
    assert!(active.contains(&"race_worktree_candidates".to_string()));
}

// ============================================================================
// 2. plan_validate_dag Built-in Tool (Tests 4-6)
// ============================================================================

#[tokio::test]
async fn t04_plan_validate_dag_tool_returns_parallel_waves() {
    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), None);
    create_sess(&bridge, "dag-ok");

    let res = bridge
        .invoke_tool_async(
            "dag-ok",
            InvokeToolRequest {
                tool_name: "plan_validate_dag".to_string(),
                arguments: json!({
                    "slices": [
                        { "slice_id": "core", "title": "Core", "owned_files": ["crates/core/src/a.rs"], "depends_on": [] },
                        { "slice_id": "ui", "title": "UI", "owned_files": ["apps/ui/index.html"], "depends_on": [] },
                        { "slice_id": "test", "title": "Test", "owned_files": ["crates/core/tests/e2e.rs"], "depends_on": ["core", "ui"] }
                    ]
                }),
                timestamp_ms: 10,
            },
        )
        .await
        .expect("invoke plan_validate_dag");
    let tr = res.result.expect("tool result");
    assert!(tr.ok);
    let parsed: ValidatePlanDagResponse =
        serde_json::from_str(tr.output["preview"].as_str().expect("preview")).expect("parse");
    assert!(parsed.valid);
    let dag = parsed.dag.expect("dag");
    assert_eq!(dag.total_slices, 3);
    assert_eq!(dag.waves.len(), 2);
    assert_eq!(dag.waves[0].slices.len(), 2);
    assert_eq!(dag.waves[1].slices.len(), 1);
}

#[tokio::test]
async fn t05_plan_validate_dag_tool_rejects_cycle() {
    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), None);
    create_sess(&bridge, "dag-cyc");

    let res = bridge
        .invoke_tool_async(
            "dag-cyc",
            InvokeToolRequest {
                tool_name: "plan_validate_dag".to_string(),
                arguments: json!({
                    "slices": [
                        { "slice_id": "a", "title": "A", "owned_files": ["src/a.rs"], "depends_on": ["b"] },
                        { "slice_id": "b", "title": "B", "owned_files": ["src/b.rs"], "depends_on": ["a"] }
                    ]
                }),
                timestamp_ms: 10,
            },
        )
        .await
        .expect("invoke");
    let tr = res.result.expect("tool result");
    assert!(!tr.ok);
    assert!(tr.error.as_deref().is_some_and(|e| e.contains("cycle")));
}

#[tokio::test]
async fn t06_plan_validate_dag_tool_rejects_owned_files_conflict() {
    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), None);
    create_sess(&bridge, "dag-conf");

    let res = bridge
        .invoke_tool_async(
            "dag-conf",
            InvokeToolRequest {
                tool_name: "plan_validate_dag".to_string(),
                arguments: json!({
                    "slices": [
                        { "slice_id": "s1", "title": "S1", "owned_files": ["src/**"], "depends_on": [] },
                        { "slice_id": "s2", "title": "S2", "owned_files": ["src/main.rs"], "depends_on": [] }
                    ]
                }),
                timestamp_ms: 10,
            },
        )
        .await
        .expect("invoke");
    let tr = res.result.expect("tool result");
    assert!(!tr.ok);
    assert!(
        tr.error
            .as_deref()
            .is_some_and(|e| e.contains("conflict") || e.contains("owned_files"))
    );
}

// ============================================================================
// 3. race_worktree_candidates Built-in Tool & 3-Way Git Worktrees (Tests 7-8)
// ============================================================================

#[tokio::test]
async fn t07_race_tool_three_git_worktrees_picks_minimal_passing_winner_no_automerge() {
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

    fs::write(
        wt_min.worktree_path.join("lib.rs"),
        "pub fn answer() -> i32 {\n    42\n}\n",
    )
    .unwrap();
    fs::write(
        wt_big.worktree_path.join("lib.rs"),
        "// c1\n// c2\n// c3\npub fn answer() -> i32 {\n    42\n}\n",
    )
    .unwrap();
    fs::write(
        wt_fail.worktree_path.join("lib.rs"),
        "pub fn answer() -> i32 {\n    99\n}\n",
    )
    .unwrap();

    let bridge = open_bridge(&tmp.path().join("data"), &repo, None);
    create_sess(&bridge, "race-tool");
    let mut rx = bridge.subscribe();

    let res = bridge
        .invoke_tool_async(
            "race-tool",
            InvokeToolRequest {
                tool_name: "race_worktree_candidates".to_string(),
                arguments: json!({
                    "candidates": [
                        { "candidate_id": "c-big", "worktree_path": wt_big.worktree_path, "branch": wt_big.branch, "owned_files": ["lib.rs"], "generation_duration_ms": 80, "slot_id": "s-b" },
                        { "candidate_id": "c-fail", "worktree_path": wt_fail.worktree_path, "branch": wt_fail.branch, "owned_files": ["lib.rs"], "generation_duration_ms": 40, "slot_id": "s-c" },
                        { "candidate_id": "c-min", "worktree_path": wt_min.worktree_path, "branch": wt_min.branch, "owned_files": ["lib.rs"], "generation_duration_ms": 120, "slot_id": "s-a" }
                    ],
                    "verify_command": verify_cmd_42(),
                    "timeout_ms": 10000
                }),
                timestamp_ms: 20,
            },
        )
        .await
        .expect("invoke race");
    let tr = res.result.expect("tool result");
    assert!(tr.ok, "unexpected error: {:?}", tr.error);

    let report = bridge
        .latest_race_report("race-tool")
        .expect("latest")
        .expect("some report");
    assert!(!report.auto_merged);
    assert_eq!(report.evaluated_count, 3);
    assert_eq!(
        report.winner.as_ref().map(|w| w.candidate_id.as_str()),
        Some("c-min")
    );
    assert_eq!(report.eliminated.len(), 2);

    // Main workspace MUST remain untouched (zero auto-merge).
    let main_content = fs::read_to_string(repo.join("lib.rs")).expect("read main lib.rs");
    assert!(
        main_content.contains("1"),
        "main repo must not auto-merge: {main_content}"
    );
    assert!(!main_content.contains("42"));

    // Broadcast event fired
    let mut saw_race_event = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, BridgeEvent::BestOfNRaceCompleted { .. }) {
            saw_race_event = true;
        }
    }
    assert!(saw_race_event, "expected BestOfNRaceCompleted event");
}

#[tokio::test]
async fn t08_race_tool_rejects_invalid_candidate_count() {
    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), None);
    create_sess(&bridge, "race-bad");

    let res = bridge
        .invoke_tool_async(
            "race-bad",
            InvokeToolRequest {
                tool_name: "race_worktree_candidates".to_string(),
                arguments: json!({
                    "candidates": [
                        { "candidate_id": "only-one", "worktree_path": tmp.path(), "owned_files": ["a.rs"] }
                    ],
                    "verify_command": verify_cmd_42(),
                    "timeout_ms": 5000
                }),
                timestamp_ms: 10,
            },
        )
        .await
        .expect("invoke");
    let tr = res.result.expect("result");
    assert!(!tr.ok);
    assert!(tr.error.as_deref().is_some_and(|e| e.contains("2..=3")));
}

// ============================================================================
// 4. HTTP Routes: healthy-slots, validate-dag, race (Tests 9-14)
// ============================================================================

#[tokio::test]
async fn t09_http_healthy_slots_online_ranking_exclusions_and_lan_coprocessor() {
    let status = json!({
        "ok": true,
        "port": 4771,
        "readySlots": {
            "writer": ["w-good", "w-bad-open", "w-cold"],
            "readonly": ["cloud-fast", "lan-qwen35-9b", "lan-dead"]
        },
        "degradedSlots": [
            { "slotId": "w-bad-open", "state": "open", "reason": "3 consecutive timeouts" },
            { "slotId": "lan-dead", "state": "open", "reason": "conn refused" }
        ],
        "slotProfiles": [
            { "slotId": "w-good", "taskProfile": "rust_write", "samples": 10, "successRate": 0.95, "timeoutRate": 0.02, "p50Ms": 400, "p95Ms": 900 },
            { "slotId": "cloud-fast", "taskProfile": "default", "samples": 10, "successRate": 0.99, "timeoutRate": 0.0, "p50Ms": 10, "p95Ms": 20 },
            { "slotId": "lan-qwen35-9b", "taskProfile": "default", "samples": 8, "successRate": 0.92, "timeoutRate": 0.0, "p50Ms": 90, "p95Ms": 180 }
        ]
    });
    let (mock_url, _cap, mock_task) =
        start_mock_engine_server(status, json!({}), Duration::ZERO).await;

    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(
        &tmp.path().join("data"),
        &tmp.path().join("ws"),
        Some(AxonEngineConfig {
            base_url: mock_url,
            mcp_token: None,
            timeout_ms: 2_000,
        }),
    )
    .into_shared();
    let srv = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start server");

    let (st, bytes) = send_http(
        srv.addr(),
        Method::GET,
        "/v1/engine/healthy-slots?role=writer&task_profile=rust_write",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let resp: HealthySlotsResponse = serde_json::from_slice(&bytes).expect("parse");
    assert!(resp.online);
    assert!(!resp.standalone_mode);
    assert_eq!(resp.mode, "pool_connected");
    let w = resp.writer.expect("writer decision");
    assert_eq!(w.healthy_slots[0].slot_id, "w-good");
    assert_eq!(w.exclude_slots, vec!["w-bad-open"]);
    let cp = resp.local_coprocessor.expect("coprocessor");
    assert!(cp.is_lan_or_local);
    assert_eq!(cp.slot_id, "lan-qwen35-9b");

    srv.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn t10_http_healthy_slots_all_degraded_reports_non_deadlocking_fallback() {
    let status = json!({
        "ok": true,
        "readySlots": { "writer": ["w-open", "w-half"] },
        "degradedSlots": [
            { "slotId": "w-open", "state": "open", "reason": "down" },
            { "slotId": "w-half", "state": "half_open", "reason": "probing" }
        ]
    });
    let (mock_url, _cap, mock_task) =
        start_mock_engine_server(status, json!({}), Duration::ZERO).await;

    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(
        &tmp.path().join("data"),
        &tmp.path().join("ws"),
        Some(AxonEngineConfig {
            base_url: mock_url,
            mcp_token: None,
            timeout_ms: 2_000,
        }),
    )
    .into_shared();
    let srv = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start server");

    let (st, bytes) = send_http(srv.addr(), Method::GET, "/v1/engine/healthy-slots", None).await;
    assert_eq!(st, StatusCode::OK);
    let resp: HealthySlotsResponse = serde_json::from_slice(&bytes).expect("parse");
    let w = resp.writer.expect("writer");
    assert!(w.all_degraded_fallback);
    assert!(w.exclude_slots.is_empty());
    assert_eq!(w.fallback_slots[0].slot_id, "w-half");

    srv.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn t11_http_healthy_slots_offline_and_unconfigured_return_standalone_200() {
    // Case A: unconfigured engine
    let tmp = tempdir().expect("tempdir");
    let b_none = open_bridge(&tmp.path().join("d1"), &tmp.path().join("w1"), None).into_shared();
    let s1 = start_bridge_server(
        b_none,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("srv1");
    let (st1, bytes1) = send_http(s1.addr(), Method::GET, "/v1/engine/healthy-slots", None).await;
    assert_eq!(st1, StatusCode::OK);
    let r1: HealthySlotsResponse = serde_json::from_slice(&bytes1).expect("parse");
    assert!(!r1.online);
    assert!(r1.standalone_mode);
    assert_eq!(r1.mode, "standalone_mode");
    s1.shutdown();

    // Case B: configured to dead loopback port
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let dead_port = l.local_addr().expect("addr").port();
    drop(l);
    let b_off = open_bridge(
        &tmp.path().join("d2"),
        &tmp.path().join("w2"),
        Some(AxonEngineConfig {
            base_url: format!("http://127.0.0.1:{dead_port}"),
            mcp_token: None,
            timeout_ms: 400,
        }),
    )
    .into_shared();
    let s2 = start_bridge_server(
        b_off,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("srv2");
    let (st2, bytes2) = send_http(s2.addr(), Method::GET, "/v1/engine/healthy-slots", None).await;
    assert_eq!(st2, StatusCode::OK);
    let r2: HealthySlotsResponse = serde_json::from_slice(&bytes2).expect("parse");
    assert!(!r2.online);
    assert!(r2.standalone_mode);
    assert_eq!(r2.mode, "standalone_mode");
    assert!(r2.reason.is_some());
    s2.shutdown();
}

#[tokio::test]
async fn t12_http_validate_dag_valid_conflict_and_404() {
    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), None).into_shared();
    create_sess(&bridge, "dag-http");
    let srv = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("srv");

    // Valid
    let (st_ok, bytes_ok) = send_http(
        srv.addr(),
        Method::POST,
        "/v1/sessions/dag-http/plan/validate-dag",
        Some(json!({
            "slices": [
                { "slice_id": "s1", "title": "T1", "owned_files": ["a.rs"], "depends_on": [] },
                { "slice_id": "s2", "title": "T2", "owned_files": ["b.rs"], "depends_on": ["s1"] }
            ]
        })),
    )
    .await;
    assert_eq!(st_ok, StatusCode::OK);
    let r_ok: ValidatePlanDagResponse = serde_json::from_slice(&bytes_ok).expect("parse");
    assert!(r_ok.valid);
    assert_eq!(r_ok.dag.expect("dag").waves.len(), 2);

    // Invalid (missing dependency)
    let (st_bad, bytes_bad) = send_http(
        srv.addr(),
        Method::POST,
        "/v1/sessions/dag-http/plan/validate-dag",
        Some(json!({
            "slices": [
                { "slice_id": "s1", "title": "T1", "owned_files": ["a.rs"], "depends_on": ["ghost"] }
            ]
        })),
    )
    .await;
    assert_eq!(st_bad, StatusCode::OK);
    let r_bad: ValidatePlanDagResponse = serde_json::from_slice(&bytes_bad).expect("parse");
    assert!(!r_bad.valid);
    assert!(
        r_bad
            .message
            .as_deref()
            .is_some_and(|m| m.contains("ghost"))
    );

    // Missing session -> 404
    let (st_404, _) = send_http(
        srv.addr(),
        Method::POST,
        "/v1/sessions/no-such-session/plan/validate-dag",
        Some(json!({ "slices": [] })),
    )
    .await;
    assert_eq!(st_404, StatusCode::NOT_FOUND);

    srv.shutdown();
}

#[tokio::test]
async fn t13_http_race_3way_broadcasts_sse_and_supports_explicit_apply() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir");
    init_temp_git_repo(&repo);

    let wt_min =
        create_isolated_git_worktree(&repo, &tmp.path().join("wt_min"), "http/min").unwrap();
    let wt_big =
        create_isolated_git_worktree(&repo, &tmp.path().join("wt_big"), "http/big").unwrap();
    let wt_viol =
        create_isolated_git_worktree(&repo, &tmp.path().join("wt_viol"), "http/viol").unwrap();

    fs::write(
        wt_min.worktree_path.join("lib.rs"),
        "pub fn answer() -> i32 {\n    42\n}\n",
    )
    .unwrap();
    fs::write(
        wt_big.worktree_path.join("lib.rs"),
        "// line a\n// line b\npub fn answer() -> i32 {\n    42\n}\n",
    )
    .unwrap();
    // Violates owned_files boundary by editing README.md
    fs::write(wt_viol.worktree_path.join("README.md"), "# hijacked\n").unwrap();

    let bridge = open_bridge(&tmp.path().join("data"), &repo, None).into_shared();
    create_sess(&bridge, "race-http");
    let mut rx = bridge.subscribe();

    let srv = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("srv");

    let (st, bytes) = send_http(
        srv.addr(),
        Method::POST,
        "/v1/sessions/race-http/race",
        Some(json!({
            "candidates": [
                { "candidate_id": "viol", "worktree_path": wt_viol.worktree_path, "owned_files": ["lib.rs"] },
                { "candidate_id": "big", "worktree_path": wt_big.worktree_path, "owned_files": ["lib.rs"] },
                { "candidate_id": "min", "worktree_path": wt_min.worktree_path, "owned_files": ["lib.rs"] }
            ],
            "verify_command": verify_cmd_42(),
            "timeout_ms": 10000
        })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "body={}",
        String::from_utf8_lossy(&bytes)
    );
    let report: Value = serde_json::from_slice(&bytes).expect("parse report");
    assert_eq!(report["auto_merged"], false);
    assert_eq!(report["winner"]["candidate_id"], "min");
    assert!(
        report["eliminated"]
            .as_array()
            .expect("eliminated")
            .iter()
            .any(|e| {
                e["candidate_id"] == "viol"
                    && e["elimination_reason"]
                        .as_str()
                        .is_some_and(|r| r.contains("owned_files"))
            })
    );

    // GET returns persisted latest race report
    let (st_get, bytes_get) =
        send_http(srv.addr(), Method::GET, "/v1/sessions/race-http/race", None).await;
    assert_eq!(st_get, StatusCode::OK);
    let fetched: Value = serde_json::from_slice(&bytes_get).expect("parse get");
    assert_eq!(fetched["winner"]["candidate_id"], "min");

    // SSE broadcast check
    let mut saw_sse = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, BridgeEvent::BestOfNRaceCompleted { session_id, .. } if session_id == "race-http")
        {
            saw_sse = true;
        }
    }
    assert!(saw_sse, "expected BestOfNRaceCompleted broadcast");

    // Zero auto-merge before explicit confirmation
    assert!(
        fs::read_to_string(repo.join("lib.rs"))
            .unwrap()
            .contains("1")
    );
    let preview = bridge
        .workspace_apply(&ApplyWorktreeRequest {
            worktree_path: wt_min.worktree_path.display().to_string(),
            owned_files: vec!["lib.rs".to_string()],
            confirmed: false,
        })
        .expect("preview apply");
    assert_eq!(preview.status, "preview");
    assert!(
        fs::read_to_string(repo.join("lib.rs"))
            .unwrap()
            .contains("1")
    );

    // Explicit confirm applies winner cleanly
    let applied = bridge
        .workspace_apply(&ApplyWorktreeRequest {
            worktree_path: wt_min.worktree_path.display().to_string(),
            owned_files: vec!["lib.rs".to_string()],
            confirmed: true,
        })
        .expect("confirm apply");
    assert_eq!(applied.status, "applied");
    assert!(
        fs::read_to_string(repo.join("lib.rs"))
            .unwrap()
            .contains("42")
    );

    srv.shutdown();
}

#[tokio::test]
async fn t14_http_race_rejects_bad_candidate_count_with_400() {
    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), None).into_shared();
    create_sess(&bridge, "race-400");
    let srv = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("srv");

    let (st, _) = send_http(
        srv.addr(),
        Method::POST,
        "/v1/sessions/race-400/race",
        Some(json!({
            "candidates": [
                { "candidate_id": "a", "worktree_path": tmp.path(), "owned_files": ["a.rs"] },
                { "candidate_id": "b", "worktree_path": tmp.path(), "owned_files": ["b.rs"] },
                { "candidate_id": "c", "worktree_path": tmp.path(), "owned_files": ["c.rs"] },
                { "candidate_id": "d", "worktree_path": tmp.path(), "owned_files": ["d.rs"] }
            ],
            "verify_command": verify_cmd_42()
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    srv.shutdown();
}

// ============================================================================
// 5. Optional LAN Zero-Cost Coprocessor Hook (Tests 15-18)
// ============================================================================

#[test]
fn t15_soma_local_coprocessor_env_flag_parsing_default_off() {
    let tmp = tempdir().expect("tempdir");
    let user_cfg = tmp.path().join("no-user.json");
    let ws = tmp.path().join("ws");

    let def = load_effective_config_with_env(Some(&ws), Some(&user_cfg), |_| None).expect("def");
    assert!(!def.config.local_coprocessor_enabled);

    let on = load_effective_config_with_env(Some(&ws), Some(&user_cfg), |k| {
        (k == "SOMA_LOCAL_COPROCESSOR").then(|| "1".to_string())
    })
    .expect("on");
    assert!(on.config.local_coprocessor_enabled);
    assert!(
        on.source_report
            .env_overrides_applied
            .contains(&"SOMA_LOCAL_COPROCESSOR".to_string())
    );

    let off = load_effective_config_with_env(Some(&ws), Some(&user_cfg), |k| {
        (k == "SOMA_LOCAL_COPROCESSOR").then(|| "false".to_string())
    })
    .expect("off");
    assert!(!off.config.local_coprocessor_enabled);

    let invalid = load_effective_config_with_env(Some(&ws), Some(&user_cfg), |k| {
        (k == "SOMA_LOCAL_COPROCESSOR").then(|| "maybe".to_string())
    });
    assert!(invalid.is_err());
}

#[tokio::test]
async fn t16_coprocessor_routes_to_free_pool_lan_slot_and_emits_event() {
    let status = json!({
        "ok": true,
        "readySlots": {
            "readonly": ["cloud-slot", "lan-gemma4-e4b"]
        },
        "slotProfiles": [
            { "slotId": "lan-gemma4-e4b", "taskProfile": "default", "samples": 6, "successRate": 0.95, "timeoutRate": 0.0, "p50Ms": 60, "p95Ms": 120 }
        ]
    });
    let (mock_url, captured, mock_task) = start_mock_engine_server(
        status,
        json!({ "summary": "Key finding: 0 errors, 2 deprecation warnings." }),
        Duration::ZERO,
    )
    .await;

    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(
        &tmp.path().join("data"),
        &tmp.path().join("ws"),
        Some(AxonEngineConfig {
            base_url: mock_url,
            mcp_token: None,
            timeout_ms: 2_000,
        }),
    );
    bridge.set_local_coprocessor_enabled(true);
    create_sess(&bridge, "cp-ok");
    let mut rx = bridge.subscribe();

    let hint = bridge
        .maybe_summarize_archived_with_coprocessor(
            "cp-ok",
            "call_99",
            "run_command",
            "ingress:call_99",
            &"compiler warning line\n".repeat(400),
        )
        .await
        .expect("coprocessor hint");

    assert_eq!(hint.slot_id, "lan-gemma4-e4b");
    assert!(hint.summary.contains("2 deprecation warnings"));

    let stored = bridge.coprocessor_summary_hints("cp-ok").expect("hints");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].archive_ref, "ingress:call_99");

    // Verify wire request pinned free_pool + readonly + lan-gemma4-e4b
    let reqs = captured.lock().expect("lock").clone();
    let mcp = reqs.iter().find(|(_, p, _)| p == "/mcp").expect("mcp call");
    assert_eq!(mcp.2["params"]["arguments"]["role"], "readonly");
    assert_eq!(mcp.2["params"]["arguments"]["maxCostTier"], "free_pool");
    assert_eq!(mcp.2["params"]["arguments"]["slotId"], "lan-gemma4-e4b");

    let mut saw_ev = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(
            ev,
            BridgeEvent::CoprocessorSummaryReady { slot_id, .. } if slot_id == "lan-gemma4-e4b"
        ) {
            saw_ev = true;
        }
    }
    assert!(saw_ev);
    mock_task.abort();
}

#[tokio::test]
async fn t17_coprocessor_refuses_non_lan_and_paid_slots() {
    let status = json!({
        "ok": true,
        "readySlots": {
            "readonly": ["cloud-openai-mini"],
            "paid": ["paid-opus"]
        }
    });
    let (mock_url, captured, mock_task) = start_mock_engine_server(
        status,
        json!({ "summary": "should not run" }),
        Duration::ZERO,
    )
    .await;

    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(
        &tmp.path().join("data"),
        &tmp.path().join("ws"),
        Some(AxonEngineConfig {
            base_url: mock_url,
            mcp_token: None,
            timeout_ms: 2_000,
        }),
    );
    bridge.set_local_coprocessor_enabled(true);
    create_sess(&bridge, "cp-refuse");

    let res = bridge
        .maybe_summarize_archived_with_coprocessor(
            "cp-refuse",
            "call_no",
            "run_command",
            "ingress:call_no",
            "large archived output text",
        )
        .await;
    assert!(res.is_none());
    let reqs = captured.lock().expect("lock").clone();
    assert!(!reqs.iter().any(|(_, p, _)| p == "/mcp"));
    mock_task.abort();
}

#[tokio::test]
async fn t18_coprocessor_timeout_and_offline_fallback_silently_non_blocking() {
    // Part A: hanging mock engine times out silently
    let status = json!({
        "ok": true,
        "readySlots": { "readonly": ["lan-qwen35-9b"] }
    });
    let (slow_url, _cap, slow_task) = start_mock_engine_server(
        status,
        json!({ "summary": "too late" }),
        Duration::from_millis(800),
    )
    .await;

    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(
        &tmp.path().join("data"),
        &tmp.path().join("ws"),
        Some(AxonEngineConfig {
            base_url: slow_url,
            mcp_token: None,
            timeout_ms: 2_000,
        }),
    );
    bridge.set_local_coprocessor_enabled(true);
    bridge.set_local_coprocessor_timeout_ms(120);
    create_sess(&bridge, "cp-timeout");

    let started = Instant::now();
    let res = bridge
        .maybe_summarize_archived_with_coprocessor(
            "cp-timeout",
            "call_slow",
            "run_command",
            "ingress:call_slow",
            "slow output",
        )
        .await;
    assert!(res.is_none());
    assert!(started.elapsed() < Duration::from_millis(600));
    slow_task.abort();

    // Part B: offline engine returns None silently without blocking deterministic tool execution
    let ws = tmp.path().join("ws_off");
    fs::create_dir_all(&ws).expect("mkdir");
    fs::write(ws.join("big.log"), "ok line\n".repeat(2_000)).expect("write big.log");
    let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let dead_port = l.local_addr().expect("addr").port();
    drop(l);
    let b_off = open_bridge(
        &tmp.path().join("data_off"),
        &ws,
        Some(AxonEngineConfig {
            base_url: format!("http://127.0.0.1:{dead_port}"),
            mcp_token: None,
            timeout_ms: 150,
        }),
    );
    b_off.set_local_coprocessor_enabled(true);
    b_off.set_local_coprocessor_timeout_ms(150);
    create_sess(&b_off, "cp-off");

    let tool_started = Instant::now();
    let tool_res = timeout(
        Duration::from_secs(3),
        b_off.invoke_tool_async(
            "cp-off",
            InvokeToolRequest {
                tool_name: "read_file".to_string(),
                arguments: json!({ "path": "big.log", "start_line": 1, "end_line": 500 }),
                timestamp_ms: 1,
            },
        ),
    )
    .await
    .expect("tool must not block")
    .expect("tool ok");
    assert!(tool_res.result.expect("res").ok);
    assert!(tool_started.elapsed() < Duration::from_secs(2));
    assert!(
        b_off
            .coprocessor_summary_hints("cp-off")
            .expect("hints")
            .is_empty()
    );
}
