//! Stage-2 E2E verification suite for `AxonEngineClient` and `SubagentBudgetGuard`.
//!
//! All tests run strictly offline against a stateful local loopback mock HTTP/1.1 daemon
//! bound to `127.0.0.1:0` (never touching real `:4771`).

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{
    ApplyBatchOutcomeKind, AxonApplyBatchItem, AxonApplyBatchRequest, AxonDispatchParams,
    AxonEngineClient, AxonEngineConfig, AxonEngineDegradeMode, AxonMissionState, AxonPoolRaceHints,
    AxonSteerMode, AxonWaitMode, BrakeReason, GuardedDispatchOutcome, SomaError,
    SubagentBudgetConfig, SubagentBudgetGuard, SubagentDispatchProposal, SubagentRoutingPolicy,
};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    authorization: Option<String>,
    body: Value,
}

#[derive(Debug, Clone)]
struct MockDispatchPlan {
    job_id: String,
    finish_after_ms: u64,
    status: String,
}

#[derive(Debug, Clone)]
struct MockJob {
    job_id: String,
    created_at: Instant,
    finish_after_ms: u64,
    terminal_status: String,
    cancelled: bool,
    cancel_reason: Option<String>,
}

#[derive(Debug, Clone)]
enum MockApplyBatchMode {
    Success,
    PartialBisected,
    ReadonlyDisabled,
}

#[derive(Debug)]
struct MockState {
    writer_enabled: bool,
    status_ok: bool,
    next_job_seq: u64,
    next_mission_seq: u64,
    dispatch_queue: VecDeque<MockDispatchPlan>,
    fail_dispatch_error: Option<String>,
    apply_batch_mode: MockApplyBatchMode,
    jobs: HashMap<String, MockJob>,
    missions: HashMap<String, Value>,
    cancelled_jobs: Vec<(String, String)>,
    requests: Vec<CapturedRequest>,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            writer_enabled: true,
            status_ok: true,
            next_job_seq: 1,
            next_mission_seq: 1,
            dispatch_queue: VecDeque::new(),
            fail_dispatch_error: None,
            apply_batch_mode: MockApplyBatchMode::Success,
            jobs: HashMap::new(),
            missions: HashMap::new(),
            cancelled_jobs: Vec::new(),
            requests: Vec::new(),
        }
    }
}

struct MockEngineServer {
    addr: SocketAddr,
    state: Arc<Mutex<MockState>>,
    task: JoinHandle<()>,
}

impl MockEngineServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let state = Arc::new(Mutex::new(MockState::default()));
        let state_srv = Arc::clone(&state);

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = Arc::clone(&state_srv);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let st = Arc::clone(&st);
                        async move { handle_request(st, req).await }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        Self { addr, state, task }
    }

    fn client(&self, token: Option<&str>) -> AxonEngineClient {
        AxonEngineClient::new(AxonEngineConfig {
            base_url: format!("http://{}", self.addr),
            mcp_token: token.map(str::to_string),
            timeout_ms: 5_000,
        })
        .expect("loopback client")
    }

    fn requests(&self) -> Vec<CapturedRequest> {
        self.state.lock().expect("lock").requests.clone()
    }

    fn cancelled_jobs(&self) -> Vec<(String, String)> {
        self.state.lock().expect("lock").cancelled_jobs.clone()
    }
}

impl Drop for MockEngineServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_request(
    state: Arc<Mutex<MockState>>,
    req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let auth = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let raw_body = req.into_body().collect().await.expect("body").to_bytes();
    let body: Value = serde_json::from_slice(&raw_body).unwrap_or(Value::Null);

    {
        let mut guard = state.lock().expect("lock");
        guard.requests.push(CapturedRequest {
            method: method.to_string(),
            path: path.clone(),
            authorization: auth,
            body: body.clone(),
        });
    }

    let (status, resp) = match (method, path.as_str()) {
        (Method::GET, "/health") => {
            let guard = state.lock().expect("lock");
            (
                StatusCode::OK,
                json!({
                    "ok": guard.status_ok,
                    "mode": "mock_rust_daemon",
                    "port": 4771,
                    "pid": 1001,
                    "writerEnabled": guard.writer_enabled
                }),
            )
        }
        (Method::GET, "/api/status") => {
            let guard = state.lock().expect("lock");
            (
                StatusCode::OK,
                json!({
                    "ok": guard.status_ok,
                    "mode": "mock_rust_daemon",
                    "port": 4771,
                    "pid": 1001,
                    "writerEnabled": guard.writer_enabled,
                    "activeJobs": guard.jobs.len(),
                    "runningJobs": guard.jobs.values().filter(|j| !j.cancelled).count(),
                    "queuedJobs": 0,
                    "activeMissions": guard.missions.len(),
                    "freeReadonlyIdle": 4,
                    "freeWriterIdle": if guard.writer_enabled { 4 } else { 0 },
                    "healthyFreeWriterIdle": if guard.writer_enabled { 4 } else { 0 },
                    "pool": {
                        "summary": {
                            "effectiveWriterConcurrency": if guard.writer_enabled { 4 } else { 0 },
                            "effectiveGlobalConcurrency": 8,
                            "runningJobs": 0,
                            "queuedJobs": 0,
                            "freeWriterIdle": if guard.writer_enabled { 4 } else { 0 },
                            "freeReadonlyIdle": 4
                        },
                        "readySlots": {
                            "writer": if guard.writer_enabled { json!(["w1", "w2"]) } else { json!([]) },
                            "readonly": ["r1", "r2"],
                            "paid": []
                        },
                        "degradedSlots": [],
                        "activeJobs": []
                    }
                }),
            )
        }
        (Method::GET, "/api/jobs") => {
            let guard = state.lock().expect("lock");
            let jobs: Vec<Value> = guard
                .jobs
                .values()
                .map(|j| {
                    let s = if j.cancelled {
                        "cancelled"
                    } else if j.created_at.elapsed().as_millis() as u64 >= j.finish_after_ms {
                        j.terminal_status.as_str()
                    } else {
                        "running"
                    };
                    json!({ "jobId": j.job_id, "role": "readonly", "status": s })
                })
                .collect();
            (StatusCode::OK, json!({ "ok": true, "jobs": jobs }))
        }
        (Method::POST, p) if p.starts_with("/api/jobs/") && p.ends_with("/cancel") => {
            let id = p
                .trim_start_matches("/api/jobs/")
                .trim_end_matches("/cancel");
            let reason = body["reason"].as_str().unwrap_or("unspecified").to_string();
            let mut guard = state.lock().expect("lock");
            guard.cancelled_jobs.push((id.to_string(), reason.clone()));
            if let Some(job) = guard.jobs.get_mut(id) {
                job.cancelled = true;
                job.cancel_reason = Some(reason);
                (
                    StatusCode::OK,
                    json!({ "ok": true, "jobId": id, "status": "cancelled" }),
                )
            } else {
                (
                    StatusCode::NOT_FOUND,
                    json!({ "ok": false, "error": format!("job not found: {id}") }),
                )
            }
        }
        (Method::POST, "/api/mission") => handle_mission_post(state, body),
        (Method::GET, p) if p.starts_with("/api/mission/") => {
            let id = p.trim_start_matches("/api/mission/");
            let guard = state.lock().expect("lock");
            match guard.missions.get(id) {
                Some(m) => (StatusCode::OK, m.clone()),
                None => (
                    StatusCode::NOT_FOUND,
                    json!({ "ok": false, "error": format!("mission not found: {id}") }),
                ),
            }
        }
        (Method::POST, "/mcp") => handle_mcp(state, body).await,
        _ => (StatusCode::NOT_FOUND, json!({ "ok": false })),
    };

    let bytes = serde_json::to_vec(&resp).expect("serialize resp");
    Ok(Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(bytes)))
        .expect("response"))
}

fn handle_mission_post(state: Arc<Mutex<MockState>>, body: Value) -> (StatusCode, Value) {
    let action = body["action"].as_str().unwrap_or("");
    let mut guard = state.lock().expect("lock");
    match action {
        "run" => {
            let id = format!("m-{}", guard.next_mission_seq);
            guard.next_mission_seq += 1;
            let snapshot = json!({
                "ok": true,
                "missionId": id,
                "state": "running",
                "phase": "executing",
                "goal": body["goal"],
                "maxCostTier": body["maxCostTier"],
                "jobIds": []
            });
            guard.missions.insert(id, snapshot.clone());
            (StatusCode::OK, snapshot)
        }
        "steer" => {
            let id = body["missionId"].as_str().unwrap_or("").to_string();
            let Some(existing) = guard.missions.get_mut(&id) else {
                return (
                    StatusCode::NOT_FOUND,
                    json!({ "ok": false, "error": "mission not found" }),
                );
            };
            existing["state"] = json!("running");
            existing["phase"] = json!(format!(
                "steered:{}",
                body["steerMode"].as_str().unwrap_or("amend")
            ));
            existing["activeInstruction"] = body["instruction"].clone();
            (StatusCode::OK, existing.clone())
        }
        "cancel" => {
            let id = body["missionId"].as_str().unwrap_or("").to_string();
            let Some(existing) = guard.missions.get_mut(&id) else {
                return (
                    StatusCode::NOT_FOUND,
                    json!({ "ok": false, "error": "mission not found" }),
                );
            };
            existing["state"] = json!("cancelled");
            existing["phase"] = json!("cancelled");
            if let Some(reason) = body["instruction"].as_str() {
                existing["activeInstruction"] = json!(reason);
            }
            (StatusCode::OK, existing.clone())
        }
        _ => (
            StatusCode::BAD_REQUEST,
            json!({ "ok": false, "error": format!("unsupported action: {action}") }),
        ),
    }
}

async fn handle_mcp(state: Arc<Mutex<MockState>>, rpc: Value) -> (StatusCode, Value) {
    let tool = rpc["params"]["name"].as_str().unwrap_or("");
    let args = &rpc["params"]["arguments"];
    match tool {
        "axon_dispatch" => {
            let mut guard = state.lock().expect("lock");
            if let Some(err) = guard.fail_dispatch_error.clone() {
                return (
                    StatusCode::OK,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": {
                            "isError": true,
                            "content": [{ "type": "text", "text": err }]
                        }
                    }),
                );
            }
            let plan = guard.dispatch_queue.pop_front().unwrap_or_else(|| {
                let id = format!("job_{}", guard.next_job_seq);
                guard.next_job_seq += 1;
                MockDispatchPlan {
                    job_id: id,
                    finish_after_ms: 0,
                    status: "completed".to_string(),
                }
            });
            guard.jobs.insert(
                plan.job_id.clone(),
                MockJob {
                    job_id: plan.job_id.clone(),
                    created_at: Instant::now(),
                    finish_after_ms: plan.finish_after_ms,
                    terminal_status: plan.status,
                    cancelled: false,
                    cancel_reason: None,
                },
            );
            let tier = args["maxCostTier"].as_str().unwrap_or("free_pool");
            (
                StatusCode::OK,
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "isError": false,
                        "structuredContent": {
                            "ok": true,
                            "jobId": plan.job_id,
                            "status": "running",
                            "slotId": "free_slot_1",
                            "maxCostTier": tier,
                            "hedged": args["hedgeAfterMs"].as_u64().is_some_and(|ms| ms > 0)
                        }
                    }
                }),
            )
        }
        "axon_wait" => {
            let job_ids: Vec<String> = args["jobIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            let mode = args["mode"].as_str().unwrap_or("any").to_string();
            let timeout_ms = args["timeoutMs"].as_u64().unwrap_or(5_000);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);

            loop {
                let (completed, pending, failed) = {
                    let guard = state.lock().expect("lock");
                    let mut completed = Vec::new();
                    let mut pending = Vec::new();
                    let mut failed = Vec::new();
                    for id in &job_ids {
                        if let Some(job) = guard.jobs.get(id) {
                            if job.cancelled {
                                completed.push(json!({
                                    "jobId": job.job_id,
                                    "role": "readonly",
                                    "status": "cancelled",
                                    "reason": job.cancel_reason
                                }));
                            } else if job.created_at.elapsed().as_millis() as u64
                                >= job.finish_after_ms
                            {
                                if job.terminal_status == "failed" {
                                    failed.push(id.clone());
                                }
                                completed.push(json!({
                                    "jobId": job.job_id,
                                    "role": "readonly",
                                    "status": job.terminal_status,
                                    "elapsedMs": job.created_at.elapsed().as_millis() as u64
                                }));
                            } else {
                                pending.push(id.clone());
                            }
                        } else {
                            pending.push(id.clone());
                        }
                    }
                    (completed, pending, failed)
                };

                let done = if mode == "all" {
                    pending.is_empty()
                } else {
                    !completed.is_empty()
                };
                if done || Instant::now() >= deadline {
                    return (
                        StatusCode::OK,
                        json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": {
                                "isError": false,
                                "structuredContent": {
                                    "ok": true,
                                    "mode": mode,
                                    "timedOut": !done,
                                    "completed": completed,
                                    "pendingJobIds": pending,
                                    "failedJobIds": failed
                                }
                            }
                        }),
                    );
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        "axon_apply_batch" => {
            let mode = state.lock().expect("lock").apply_batch_mode.clone();
            let resp = match mode {
                MockApplyBatchMode::Success => json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "isError": false,
                        "structuredContent": {
                            "ok": true,
                            "verifyPassed": true,
                            "postMergeVerifyPassed": true,
                            "appliedSlices": [
                                {
                                    "jobId": "j1",
                                    "worktreePath": "wt/a",
                                    "ownedFiles": ["src/a.rs"],
                                    "applied": true
                                },
                                {
                                    "jobId": "j2",
                                    "worktreePath": "wt/b",
                                    "ownedFiles": ["src/b.rs"],
                                    "applied": true
                                }
                            ],
                            "failedSlices": []
                        }
                    }
                }),
                MockApplyBatchMode::PartialBisected => json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "isError": false,
                        "structuredContent": {
                            "ok": false,
                            "verifyPassed": false,
                            "appliedSlices": [
                                {
                                    "jobId": "j1",
                                    "worktreePath": "wt/a",
                                    "ownedFiles": ["src/a.rs"],
                                    "applied": true
                                }
                            ],
                            "failedSlices": [
                                {
                                    "jobId": "j2",
                                    "worktreePath": "wt/b",
                                    "ownedFiles": ["src/b.rs"],
                                    "applied": false,
                                    "bisectedOut": true,
                                    "error": "unit test failed"
                                }
                            ]
                        }
                    }
                }),
                MockApplyBatchMode::ReadonlyDisabled => json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": "writer_disabled: daemon is running in read-only mode" }]
                    }
                }),
            };
            (StatusCode::OK, resp)
        }
        _ => (
            StatusCode::OK,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": { "code": -32601, "message": format!("unknown tool: {tool}") }
            }),
        ),
    }
}

async fn offline_client() -> AxonEngineClient {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    AxonEngineClient::new(AxonEngineConfig {
        base_url: format!("http://{addr}"),
        mcp_token: None,
        timeout_ms: 400,
    })
    .expect("offline client")
}

fn valid_parallel_proposal() -> SubagentDispatchProposal {
    SubagentDispatchProposal {
        parallel_task_count: 2,
        explicit_parallel: true,
        estimated_tokens_per_task: 8_000,
        estimated_cost_micros_per_task: 10_000,
        requested_cost_tier: "free_pool".to_string(),
        explicit_paid_approval: false,
        available_pool_slots: 4,
        required_slots: 2,
    }
}

#[test]
fn e2e_01_loopback_validation_strict() {
    for good in [
        "http://127.0.0.1:4771",
        "http://localhost:4771",
        "http://[::1]:4771",
    ] {
        let cfg = AxonEngineConfig {
            base_url: good.to_string(),
            mcp_token: None,
            timeout_ms: 1_000,
        };
        assert!(cfg.validate().is_ok(), "expected loopback ok: {good}");
    }

    for non_loopback in [
        "http://0.0.0.0:4771",
        "http://[::]:4771",
        "http://198.51.100.20:4771",
        "http://203.0.113.9:4771",
        "http://example.com:4771",
        "http://127.0.0.1.evil.com:4771",
        "http://localhost.evil.com:4771",
    ] {
        let cfg = AxonEngineConfig {
            base_url: non_loopback.to_string(),
            mcp_token: None,
            timeout_ms: 1_000,
        };
        assert!(
            matches!(cfg.validate(), Err(SomaError::NonLoopbackBindForbidden(_))),
            "expected NonLoopbackBindForbidden for {non_loopback}"
        );
    }

    for invalid in [
        "https://127.0.0.1:4771",
        "http://user:pass@127.0.0.1:4771",
        "http://127.0.0.1:4771?token=abc",
        "http://127.0.0.1:4771#frag",
    ] {
        let cfg = AxonEngineConfig {
            base_url: invalid.to_string(),
            mcp_token: None,
            timeout_ms: 1_000,
        };
        assert!(
            matches!(cfg.validate(), Err(SomaError::InvalidRequest(_))),
            "expected InvalidRequest for {invalid}"
        );
    }

    let zero_timeout = AxonEngineConfig {
        timeout_ms: 0,
        ..AxonEngineConfig::default()
    };
    assert!(matches!(
        zero_timeout.validate(),
        Err(SomaError::InvalidRequest(_))
    ));
}

#[tokio::test]
async fn e2e_02_token_zero_leak_and_bearer_delivery() {
    let srv = MockEngineServer::start().await;
    let secret = "dummy-stage2-token-value-9988";
    let client = srv.client(Some(secret));

    let cfg_dbg = format!("{:?}", client.config());
    let cli_dbg = format!("{client:?}");
    assert!(!cfg_dbg.contains(secret));
    assert!(!cli_dbg.contains(secret));
    assert!(cfg_dbg.contains("[REDACTED]"));
    assert!(cli_dbg.contains("[REDACTED]"));

    let health = client.health().await.expect("health");
    assert!(health.ok);
    let reqs = srv.requests();
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, "/health");
    assert_eq!(
        reqs[0].authorization.as_deref(),
        Some("Bearer dummy-stage2-token-value-9988")
    );

    // Invalid header characters must redact token from error string.
    let bad_tok = "tok\r\nInjected-Header: leak-me";
    let bad_client = srv.client(Some(bad_tok));
    let err = bad_client.health().await.unwrap_err().to_string();
    assert!(!err.contains("leak-me"));
    assert!(err.contains("redacted"));
}

#[tokio::test]
async fn e2e_03_mission_full_lifecycle_submit_status_steer_cancel() {
    let srv = MockEngineServer::start().await;
    let client = srv.client(None);

    let created = client
        .submit_mission(
            "ship stage2 client",
            Some("d:/axon-soma"),
            None,
            Some(AxonPoolRaceHints {
                race: Some(2),
                hedge_after_ms: Some(1_000),
                context_symbols: vec!["AxonEngineClient".to_string()],
                verify_command: Some("cargo test".to_string()),
            }),
        )
        .await
        .expect("submit");
    assert_eq!(created.mission_id, "m-1");
    assert_eq!(created.state, AxonMissionState::Running);
    assert_eq!(created.max_cost_tier.as_deref(), Some("free_pool"));

    let st1 = client.mission_status("m-1").await.expect("status 1");
    assert_eq!(st1.goal.as_deref(), Some("ship stage2 client"));

    let steered = client
        .steer_mission("m-1", "focus on budget guard", AxonSteerMode::Amend)
        .await
        .expect("steer");
    assert_eq!(steered.state, AxonMissionState::Running);
    assert_eq!(steered.phase.as_deref(), Some("steered:amend"));
    assert_eq!(
        steered.active_instruction.as_deref(),
        Some("focus on budget guard")
    );

    let st2 = client.mission_status("m-1").await.expect("status 2");
    assert_eq!(
        st2.active_instruction.as_deref(),
        Some("focus on budget guard")
    );

    let cancelled = client
        .cancel_mission("m-1", Some("budget ceiling reached"))
        .await
        .expect("cancel");
    assert_eq!(cancelled.state, AxonMissionState::Cancelled);

    let st3 = client.mission_status("m-1").await.expect("status 3");
    assert_eq!(st3.state, AxonMissionState::Cancelled);
}

#[tokio::test]
async fn e2e_04_mission_steer_restart_and_path_traversal_rejected() {
    let srv = MockEngineServer::start().await;
    let client = srv.client(None);

    let created = client
        .submit_mission("initial", None, None, None)
        .await
        .expect("submit");
    let steered = client
        .steer_mission(
            &created.mission_id,
            "restart cleanly",
            AxonSteerMode::Restart,
        )
        .await
        .expect("steer restart");
    assert_eq!(steered.phase.as_deref(), Some("steered:restart"));

    for bad_id in ["../evil", "m/1", "m?x=1", "m#frag", "  "] {
        assert!(
            matches!(
                client.mission_status(bad_id).await,
                Err(SomaError::InvalidRequest(_))
            ),
            "expected InvalidRequest for mission_id={bad_id:?}"
        );
    }
}

#[tokio::test]
async fn e2e_05_submit_mission_defaults_free_pool_and_blocks_paid_race() {
    let srv = MockEngineServer::start().await;
    let client = srv.client(None);

    let err = client
        .submit_mission(
            "paid race attempt",
            None,
            Some("paid_low"),
            Some(AxonPoolRaceHints {
                race: Some(2),
                ..AxonPoolRaceHints::default()
            }),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, SomaError::Budget(_)));
    assert!(srv.requests().is_empty());

    let ok = client
        .submit_mission("default tier", None, Some("  "), None)
        .await
        .expect("defaults to free_pool");
    assert_eq!(ok.max_cost_tier.as_deref(), Some("free_pool"));
}

#[tokio::test]
async fn e2e_06_dispatch_with_race_hints_forwards_all_fields() {
    let srv = MockEngineServer::start().await;
    let client = srv.client(None);

    let receipt = client
        .dispatch_with_race_hints(
            AxonDispatchParams {
                prompt: "analyze engine".to_string(),
                max_cost_tier: String::new(),
                ..AxonDispatchParams::default()
            },
            AxonPoolRaceHints {
                race: Some(2),
                hedge_after_ms: Some(1_500),
                context_symbols: vec!["SubagentBudgetGuard".to_string()],
                verify_command: Some("cargo test -p soma-core".to_string()),
            },
        )
        .await
        .expect("dispatch");
    assert!(receipt.ok);
    assert_eq!(receipt.job_id, "job_1");
    assert_eq!(receipt.max_cost_tier.as_deref(), Some("free_pool"));
    assert!(receipt.hedged);

    let req = &srv.requests()[0];
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/mcp");
    let args = &req.body["params"]["arguments"];
    assert_eq!(args["maxCostTier"], "free_pool");
    assert_eq!(args["race"], 2);
    assert_eq!(args["hedgeAfterMs"], 1_500);
    assert_eq!(args["contextSymbols"], json!(["SubagentBudgetGuard"]));
    assert_eq!(args["verifyCommand"], "cargo test -p soma-core");
}

#[tokio::test]
async fn e2e_07_dispatch_with_race_hints_free_pool_and_bounds_enforced() {
    let srv = MockEngineServer::start().await;
    let client = srv.client(None);

    let paid_err = client
        .dispatch_with_race_hints(
            AxonDispatchParams {
                prompt: "x".to_string(),
                max_cost_tier: "paid_mid".to_string(),
                ..AxonDispatchParams::default()
            },
            AxonPoolRaceHints::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(paid_err, SomaError::Budget(_)));

    let bad_race = client
        .dispatch_with_race_hints(
            AxonDispatchParams {
                prompt: "x".to_string(),
                ..AxonDispatchParams::default()
            },
            AxonPoolRaceHints {
                race: Some(4),
                ..AxonPoolRaceHints::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(bad_race, SomaError::InvalidRequest(_)));

    let bad_hedge = client
        .dispatch_with_race_hints(
            AxonDispatchParams {
                prompt: "x".to_string(),
                ..AxonDispatchParams::default()
            },
            AxonPoolRaceHints {
                hedge_after_ms: Some(10),
                ..AxonPoolRaceHints::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(bad_hedge, SomaError::InvalidRequest(_)));

    // 0 explicitly disables hedging and is permitted.
    let zero_hedge = client
        .dispatch_with_race_hints(
            AxonDispatchParams {
                prompt: "x".to_string(),
                ..AxonDispatchParams::default()
            },
            AxonPoolRaceHints {
                hedge_after_ms: Some(0),
                ..AxonPoolRaceHints::default()
            },
        )
        .await
        .expect("hedge 0 allowed");
    assert!(!zero_hedge.hedged);
}

#[tokio::test]
async fn e2e_08_hedged_race_spawns_hedge_and_cancels_slow_primary() {
    let srv = MockEngineServer::start().await;
    {
        let mut st = srv.state.lock().expect("lock");
        st.dispatch_queue.push_back(MockDispatchPlan {
            job_id: "job_slow_primary".to_string(),
            finish_after_ms: 5_000,
            status: "completed".to_string(),
        });
        st.dispatch_queue.push_back(MockDispatchPlan {
            job_id: "job_fast_hedge".to_string(),
            finish_after_ms: 15,
            status: "completed".to_string(),
        });
    }
    let client = srv.client(None);

    let outcome = client
        .dispatch_hedged_race(
            AxonDispatchParams {
                prompt: "hedge test".to_string(),
                ..AxonDispatchParams::default()
            },
            AxonPoolRaceHints {
                race: Some(1),
                hedge_after_ms: Some(60),
                ..AxonPoolRaceHints::default()
            },
            2_000,
        )
        .await
        .expect("hedged race");

    assert!(outcome.hedged);
    assert_eq!(outcome.winner_job_id, "job_fast_hedge");
    assert_eq!(
        outcome.dispatched_job_ids,
        vec!["job_slow_primary", "job_fast_hedge"]
    );
    assert_eq!(outcome.cancelled_job_ids, vec!["job_slow_primary"]);
    assert!(outcome.failed_cancel_job_ids.is_empty());

    let cancelled = srv.cancelled_jobs();
    assert_eq!(
        cancelled,
        vec![(
            "job_slow_primary".to_string(),
            "race_loser_cancelled".to_string()
        )]
    );
}

#[tokio::test]
async fn e2e_09_concurrent_race_picks_fastest_and_cancels_loser() {
    let srv = MockEngineServer::start().await;
    {
        let mut st = srv.state.lock().expect("lock");
        st.dispatch_queue.push_back(MockDispatchPlan {
            job_id: "job_branch_slow".to_string(),
            finish_after_ms: 5_000,
            status: "completed".to_string(),
        });
        st.dispatch_queue.push_back(MockDispatchPlan {
            job_id: "job_branch_fast".to_string(),
            finish_after_ms: 10,
            status: "completed".to_string(),
        });
    }
    let client = srv.client(None);

    let outcome = client
        .dispatch_hedged_race(
            AxonDispatchParams {
                prompt: "race test".to_string(),
                ..AxonDispatchParams::default()
            },
            AxonPoolRaceHints {
                race: Some(2),
                hedge_after_ms: None,
                ..AxonPoolRaceHints::default()
            },
            2_000,
        )
        .await
        .expect("concurrent race");

    assert!(!outcome.hedged);
    assert_eq!(outcome.winner_job_id, "job_branch_fast");
    assert_eq!(outcome.cancelled_job_ids, vec!["job_branch_slow"]);
    assert!(outcome.failed_cancel_job_ids.is_empty());
}

#[tokio::test]
async fn e2e_10_wait_jobs_any_all_and_validation() {
    let srv = MockEngineServer::start().await;
    {
        let mut st = srv.state.lock().expect("lock");
        st.dispatch_queue.push_back(MockDispatchPlan {
            job_id: "j_fast".to_string(),
            finish_after_ms: 5,
            status: "completed".to_string(),
        });
        st.dispatch_queue.push_back(MockDispatchPlan {
            job_id: "j_mid".to_string(),
            finish_after_ms: 50,
            status: "completed".to_string(),
        });
    }
    let client = srv.client(None);
    let _ = client
        .dispatch(AxonDispatchParams {
            prompt: "a".to_string(),
            ..AxonDispatchParams::default()
        })
        .await
        .expect("d1");
    let _ = client
        .dispatch(AxonDispatchParams {
            prompt: "b".to_string(),
            ..AxonDispatchParams::default()
        })
        .await
        .expect("d2");

    let ids = vec!["j_fast".to_string(), "j_mid".to_string()];
    let any_res = client
        .wait_jobs_typed(&ids, AxonWaitMode::Any, 1_000)
        .await
        .expect("wait any");
    assert_eq!(any_res.mode, AxonWaitMode::Any);
    assert!(!any_res.timed_out);
    assert!(any_res.completed.iter().any(|w| w.job_id == "j_fast"));

    let all_res = client
        .wait_jobs_typed(&ids, AxonWaitMode::All, 1_000)
        .await
        .expect("wait all");
    assert_eq!(all_res.mode, AxonWaitMode::All);
    assert!(!all_res.timed_out);
    assert_eq!(all_res.completed.len(), 2);
    assert!(all_res.pending_job_ids.is_empty());

    assert!(matches!(
        client.wait_jobs(&[], "any", 100).await,
        Err(SomaError::InvalidRequest(_))
    ));
    assert!(matches!(
        client.wait_jobs(&ids, "some", 100).await,
        Err(SomaError::InvalidRequest(_))
    ));
    assert!(matches!(
        client.wait_jobs(&ids, "any", 600_001).await,
        Err(SomaError::InvalidRequest(_))
    ));
    let too_many: Vec<String> = (0..33).map(|i| format!("j_{i}")).collect();
    assert!(matches!(
        client.wait_jobs(&too_many, "any", 100).await,
        Err(SomaError::InvalidRequest(_))
    ));
}

fn sample_batch_request() -> AxonApplyBatchRequest {
    AxonApplyBatchRequest {
        workspace_key: "d:/axon-soma".to_string(),
        items: vec![
            AxonApplyBatchItem {
                job_id: Some("j1".to_string()),
                worktree_path: "wt/a".to_string(),
                owned_files: vec!["src/a.rs".to_string()],
            },
            AxonApplyBatchItem {
                job_id: Some("j2".to_string()),
                worktree_path: "wt/b".to_string(),
                owned_files: vec!["src/b.rs".to_string()],
            },
        ],
        verify_command: Some("cargo test -p soma-core".to_string()),
        post_merge_verify_command: None,
        expected_repo_head: Some("978c684".to_string()),
        cleanup_worktrees: true,
        verify_timeout_ms: Some(120_000),
    }
}

#[tokio::test]
async fn e2e_11_apply_batch_full_success() {
    let srv = MockEngineServer::start().await;
    let client = srv.client(None);

    let res = client
        .apply_batch(&sample_batch_request())
        .await
        .expect("apply_batch");
    assert!(res.ok);
    assert_eq!(res.outcome, ApplyBatchOutcomeKind::Applied);
    assert_eq!(res.applied_slices.len(), 2);
    assert!(res.failed_slices.is_empty());
    assert_eq!(res.verify_passed, Some(true));
    assert_eq!(res.post_merge_verify_passed, Some(true));
    assert!(!res.degraded_readonly);
}

#[tokio::test]
async fn e2e_12_apply_batch_partial_bisected() {
    let srv = MockEngineServer::start().await;
    srv.state.lock().expect("lock").apply_batch_mode = MockApplyBatchMode::PartialBisected;
    let client = srv.client(None);

    let res = client
        .apply_batch(&sample_batch_request())
        .await
        .expect("apply_batch");
    assert!(!res.ok);
    assert_eq!(res.outcome, ApplyBatchOutcomeKind::PartiallyAppliedBisected);
    assert_eq!(res.applied_slices.len(), 1);
    assert_eq!(res.failed_slices.len(), 1);
    assert!(res.failed_slices[0].bisected_out);
    assert_eq!(res.verify_passed, Some(false));
    assert!(!res.degraded_readonly);
}

#[tokio::test]
async fn e2e_13_apply_batch_rejects_overlapping_owned_files() {
    let srv = MockEngineServer::start().await;
    let client = srv.client(None);
    let mut req = sample_batch_request();
    req.items[1].owned_files = vec!["./src\\a.rs".to_string()];

    let err = client.apply_batch(&req).await.unwrap_err();
    assert!(matches!(err, SomaError::InvalidRequest(_)));
    assert!(srv.requests().is_empty());
}

#[tokio::test]
async fn e2e_14_apply_batch_degrades_readonly_when_writer_disabled() {
    let srv = MockEngineServer::start().await;
    {
        let mut st = srv.state.lock().expect("lock");
        st.writer_enabled = false;
        st.apply_batch_mode = MockApplyBatchMode::ReadonlyDisabled;
    }
    let client = srv.client(None);

    let avail = client.probe_or_degrade().await;
    assert!(avail.online);
    assert_eq!(avail.mode, AxonEngineDegradeMode::ReadonlyOnly);
    assert!(!avail.writer_enabled);
    assert!(avail.degraded_reason.is_some());

    let res = client
        .apply_batch(&sample_batch_request())
        .await
        .expect("degraded apply_batch");
    assert!(!res.ok);
    assert_eq!(res.outcome, ApplyBatchOutcomeKind::ReadonlyDegraded);
    assert!(res.degraded_readonly);
    assert!(res.degraded_reason.is_some());
}

#[tokio::test]
async fn e2e_15_offline_4771_degrades_gracefully() {
    let client = offline_client().await;

    let avail = client.probe_or_degrade().await;
    assert!(!avail.online);
    assert_eq!(avail.mode, AxonEngineDegradeMode::OfflineSingleAgent);
    assert!(avail.degraded_reason.is_some());

    let proj = client.swarm_projection_or_offline().await;
    assert!(!proj.online);
    assert!(proj.slots.is_empty());
    assert!(proj.workers.is_empty());

    let res = client
        .apply_batch(&sample_batch_request())
        .await
        .expect("offline apply_batch degrades");
    assert!(!res.ok);
    assert_eq!(res.outcome, ApplyBatchOutcomeKind::ReadonlyDegraded);
    assert!(res.degraded_readonly);
}

#[test]
fn e2e_16_budget_guard_default_single_agent_first() {
    let mut guard = SubagentBudgetGuard::default();
    assert_eq!(
        guard.config().policy,
        SubagentRoutingPolicy::SingleAgentFirst
    );

    let single = SubagentDispatchProposal {
        parallel_task_count: 1,
        explicit_parallel: false,
        available_pool_slots: 4,
        ..SubagentDispatchProposal::default()
    };
    let d1 = guard.try_acquire(&single);
    assert!(!d1.is_allowed());
    assert!(matches!(
        d1.brake_reason(),
        Some(BrakeReason::SingleAgentFirstRequired {
            parallel_task_count: 1,
            min_required: 2,
            explicit_parallel: false
        })
    ));

    // Even with >=2 tasks, implicit fan-out without explicit_parallel is blocked.
    let implicit = SubagentDispatchProposal {
        parallel_task_count: 2,
        explicit_parallel: false,
        available_pool_slots: 4,
        ..SubagentDispatchProposal::default()
    };
    let d2 = guard.try_acquire(&implicit);
    assert!(matches!(
        d2.brake_reason(),
        Some(BrakeReason::SingleAgentFirstRequired {
            parallel_task_count: 2,
            min_required: 2,
            explicit_parallel: false
        })
    ));
    assert_eq!(guard.snapshot().total_blocked, 2);
}

#[test]
fn e2e_17_budget_guard_allows_explicit_parallel_and_releases_slots() {
    let mut guard = SubagentBudgetGuard::default();
    let proposal = valid_parallel_proposal();
    let decision = guard.try_acquire(&proposal);
    assert!(decision.is_allowed());
    assert_eq!(guard.snapshot().active_slots, 2);
    assert_eq!(guard.snapshot().total_allowed, 1);

    guard.record_success(2, 12_000, 15_000);
    let snap = guard.snapshot();
    assert_eq!(snap.active_slots, 0);
    assert_eq!(snap.spent_tokens, 12_000);
    assert_eq!(snap.spent_cost_micros, 15_000);
    assert_eq!(snap.consecutive_failures, 0);
    assert!(!snap.circuit_open);
}

#[test]
fn e2e_18_budget_guard_blocks_task_and_cumulative_budgets() {
    let mut guard = SubagentBudgetGuard::default();

    let mut high_tok = valid_parallel_proposal();
    high_tok.estimated_tokens_per_task = 40_000;
    assert!(matches!(
        guard.evaluate(&high_tok).brake_reason(),
        Some(BrakeReason::TaskTokenBudgetExceeded { .. })
    ));

    let mut high_cost = valid_parallel_proposal();
    high_cost.estimated_cost_micros_per_task = 60_000;
    assert!(matches!(
        guard.evaluate(&high_cost).brake_reason(),
        Some(BrakeReason::TaskCostBudgetExceeded { .. })
    ));

    // Spend close to cumulative limit, then verify projected breach is rejected.
    guard.record_success(0, 115_000, 0);
    let mut over_cum = valid_parallel_proposal();
    over_cum.estimated_tokens_per_task = 10_000; // 115k + 20k = 135k > 128k
    assert!(matches!(
        guard.evaluate(&over_cum).brake_reason(),
        Some(BrakeReason::CumulativeTokenLimitExceeded { .. })
    ));
}

#[test]
fn e2e_19_budget_guard_blocks_insufficient_slots_and_concurrency() {
    let mut guard = SubagentBudgetGuard::default();

    let mut low_pool = valid_parallel_proposal();
    low_pool.available_pool_slots = 1;
    assert!(matches!(
        guard.evaluate(&low_pool).brake_reason(),
        Some(BrakeReason::InsufficientConcurrencySlots { .. })
    ));

    let mut first = valid_parallel_proposal();
    first.parallel_task_count = 3;
    first.required_slots = 3;
    assert!(guard.try_acquire(&first).is_allowed());

    let second = valid_parallel_proposal(); // needs 2 more -> 5 > 4
    assert!(matches!(
        guard.evaluate(&second).brake_reason(),
        Some(BrakeReason::InsufficientConcurrencySlots {
            requested_slots: 2,
            active_slots: 3,
            max_concurrent_slots: 4,
            ..
        })
    ));
}

#[test]
fn e2e_20_budget_guard_forbids_silent_paid_escalation() {
    let guard = SubagentBudgetGuard::default();
    let mut paid = valid_parallel_proposal();
    paid.requested_cost_tier = "paid_low".to_string();
    paid.explicit_paid_approval = true; // config still forbids paid escalation

    let decision = guard.evaluate(&paid);
    assert!(!decision.is_allowed());
    assert!(matches!(
        decision.brake_reason(),
        Some(BrakeReason::PaidTierEscalationForbidden { .. })
    ));
}

#[test]
fn e2e_21_budget_guard_circuits_on_failures_and_cost_until_reset() {
    let mut guard = SubagentBudgetGuard::new(SubagentBudgetConfig {
        max_consecutive_failures: 2,
        max_cumulative_tokens: 50_000,
        ..SubagentBudgetConfig::default()
    });
    let proposal = valid_parallel_proposal();

    guard.record_failure(0, 1_000, 1_000, Some("timeout-1".to_string()));
    assert!(!guard.snapshot().circuit_open);

    guard.record_failure(0, 1_000, 1_000, Some("timeout-2".to_string()));
    assert!(guard.snapshot().circuit_open);

    let blocked = guard.try_acquire(&proposal);
    assert!(!blocked.is_allowed());
    assert!(matches!(
        blocked.brake_reason(),
        Some(BrakeReason::ConsecutiveFailuresTripped { .. })
    ));

    guard.reset_circuit();
    assert!(!guard.snapshot().circuit_open);
    assert!(guard.try_acquire(&proposal).is_allowed());

    // Now trip via cumulative token overrun.
    guard.record_success(2, 60_000, 0);
    assert!(guard.snapshot().circuit_open);
    let cost_blocked = guard.try_acquire(&proposal);
    assert!(matches!(
        cost_blocked.brake_reason(),
        Some(BrakeReason::CostCircuitTripped { .. })
    ));
}

#[tokio::test]
async fn e2e_22_dispatch_guarded_end_to_end_zero_http_on_brake() {
    let srv = MockEngineServer::start().await;
    let client = srv.client(None);
    let mut guard = SubagentBudgetGuard::new(SubagentBudgetConfig {
        max_consecutive_failures: 2,
        ..SubagentBudgetConfig::default()
    });

    // 1. Single task blocked with zero HTTP requests.
    let single_outcome = client
        .dispatch_guarded(
            &mut guard,
            &SubagentDispatchProposal {
                parallel_task_count: 1,
                explicit_parallel: false,
                available_pool_slots: 4,
                ..SubagentDispatchProposal::default()
            },
            AxonDispatchParams {
                prompt: "should not send".to_string(),
                ..AxonDispatchParams::default()
            },
            None,
        )
        .await
        .expect("guarded single");
    assert!(matches!(
        single_outcome,
        GuardedDispatchOutcome::FallbackSingleAgent {
            circuit_open: false,
            ..
        }
    ));
    assert!(srv.requests().is_empty());

    // 2. Valid explicit parallel task dispatches to mock :4771.
    let allowed_outcome = client
        .dispatch_guarded(
            &mut guard,
            &valid_parallel_proposal(),
            AxonDispatchParams {
                prompt: "parallel slice".to_string(),
                ..AxonDispatchParams::default()
            },
            Some(AxonPoolRaceHints {
                race: Some(2),
                ..AxonPoolRaceHints::default()
            }),
        )
        .await
        .expect("guarded allowed");
    assert!(matches!(
        allowed_outcome,
        GuardedDispatchOutcome::Dispatched {
            granted_slots: 2,
            ..
        }
    ));
    assert_eq!(srv.requests().len(), 1);
    guard.record_success(2, 5_000, 0);

    // 3. Repeated mock failures trip the circuit breaker and halt further HTTP traffic.
    srv.state.lock().expect("lock").fail_dispatch_error = Some("slot crash".to_string());
    assert!(
        client
            .dispatch_guarded(
                &mut guard,
                &valid_parallel_proposal(),
                AxonDispatchParams {
                    prompt: "fail 1".to_string(),
                    ..AxonDispatchParams::default()
                },
                None,
            )
            .await
            .is_err()
    );
    assert!(
        client
            .dispatch_guarded(
                &mut guard,
                &valid_parallel_proposal(),
                AxonDispatchParams {
                    prompt: "fail 2".to_string(),
                    ..AxonDispatchParams::default()
                },
                None,
            )
            .await
            .is_err()
    );
    assert!(guard.snapshot().circuit_open);
    let requests_before_breaker = srv.requests().len();

    let tripped = client
        .dispatch_guarded(
            &mut guard,
            &valid_parallel_proposal(),
            AxonDispatchParams {
                prompt: "blocked by breaker".to_string(),
                ..AxonDispatchParams::default()
            },
            None,
        )
        .await
        .expect("breaker falls back cleanly");
    assert!(matches!(
        tripped,
        GuardedDispatchOutcome::FallbackSingleAgent {
            circuit_open: true,
            ..
        }
    ));
    assert_eq!(srv.requests().len(), requests_before_breaker);
}
