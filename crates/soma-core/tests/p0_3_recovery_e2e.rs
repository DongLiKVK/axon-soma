#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use axon_gateway::CancelToken;
use axon_protocol::sha256_hex;
use http::header::CONTENT_TYPE;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{
    BridgeConfig, BridgeServerConfig, ConfigureGatewayRequest, CreateGoalRequest,
    CreateScheduleRequest, CreateSessionRequest, CreateTaskRequest, GatewayApiFormat, GoalStatus,
    ModelRequestDispatch, ModelRequestRecord, ModelRequestStatus, RecoverTaskRequest,
    SessionBridge, SomaError, StepDispatchDecision, StepExecutionState, SubmitTurnRequest,
    TaskKind, TaskRecoveryReport, TaskState, TransitionTaskRequest, UpsertStepCheckpointRequest,
    WriteVerificationOutcome, start_bridge_server,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const SSE_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock-model\",\"content\":[],\"usage\":{\"input_tokens\":12,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}\n\n";
const SSE_REST: &str = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"mock-ok\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":4}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

async fn read_http_request(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let (mut buf, mut tmp) = (Vec::with_capacity(4096), [0u8; 4096]);
    let hdr_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
    };
    let clen = String::from_utf8_lossy(&buf[..hdr_end])
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < hdr_end + clen {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Some(buf[hdr_end..hdr_end.saturating_add(clen)].to_vec())
}

async fn spawn_mock_server() -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock local_addr");
    let req_count = Arc::new(AtomicUsize::new(0));
    let count_srv = Arc::clone(&req_count);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let count = Arc::clone(&count_srv);
            tokio::spawn(async move {
                if read_http_request(&mut stream).await.is_none() {
                    return;
                }
                count.fetch_add(1, Ordering::SeqCst);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{SSE_START}\r\n",
                    SSE_START.len()
                );
                if stream.write_all(head.as_bytes()).await.is_err() || stream.flush().await.is_err()
                {
                    return;
                }
                let tail = format!("{:x}\r\n{SSE_REST}\r\n0\r\n\r\n", SSE_REST.len());
                let _ = stream.write_all(tail.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });
    (format!("http://{addr}"), req_count, task)
}

fn open_bridge(data_dir: &Path, ws_dir: &Path, mock_url: Option<&str>) -> Arc<SessionBridge> {
    fs::create_dir_all(ws_dir).expect("create workspace");
    let bridge = Arc::new(
        SessionBridge::open_without_env_discovery(BridgeConfig {
            data_dir: data_dir.to_path_buf(),
            workspace_root: Some(ws_dir.to_path_buf()),
            gateway: None,
            engine: None,
            budget_limits: BudgetLimits::default(),
        })
        .expect("open bridge"),
    );
    if let Some(url) = mock_url {
        let token = ["local", "mock", "hdr"].join("-");
        let gw_req: ConfigureGatewayRequest = serde_json::from_value(json!({
            "provider_id": "mock-anthropic",
            "endpoint_url": url,
            "default_model": "mock-model",
            "api_format": GatewayApiFormat::AnthropicMessages,
            "api_key": token,
            "expected_provenance": "simulated_mock_server",
        }))
        .expect("build gateway request");
        bridge.configure_gateway(gw_req).expect("configure gateway");
    }
    bridge
}

async fn http_json(
    base_url: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let url: url::Url = format!("{base_url}{path}").parse().expect("url");
    let host = url.host_str().unwrap_or("127.0.0.1");
    let port = url.port().unwrap_or(80);
    let stream = TcpStream::connect((host, port)).await.expect("connect");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let payload = body.map(|b| Bytes::from(b.to_string())).unwrap_or_default();
    let req = Request::builder()
        .method(method)
        .uri(path)
        .header("Host", format!("{host}:{port}"))
        .header(CONTENT_TYPE, "application/json")
        .body(Full::new(payload))
        .expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn one_shot_schedule(name: &str) -> CreateScheduleRequest {
    CreateScheduleRequest {
        name: name.to_string(),
        prompt: "ping".to_string(),
        session_id: None,
        cron_expr: None,
        run_at_ms: Some(now_ms().saturating_sub(1_000)),
        enabled: Some(true),
        max_runs: Some(1),
        permission_mode: None,
        owner_id: None,
        project_id: None,
    }
}

fn sample_goal(title: &str) -> CreateGoalRequest {
    CreateGoalRequest {
        title: title.to_string(),
        objective: "bounded mock loop".to_string(),
        verify_command: None,
        session_id: None,
        max_iterations: Some(5),
        max_consecutive_failures: Some(3),
        budget_cap_tokens: None,
        permission_mode: None,
        owner_id: None,
        project_id: None,
    }
}

fn turn_request(content: &str) -> SubmitTurnRequest {
    SubmitTurnRequest {
        content: content.to_string(),
        requested_tool_names: Vec::new(),
        memory_query: None,
        dry_run: false,
        stream: false,
        max_tool_rounds: None,
        attachment_ids: Vec::new(),
        timestamp_ms: now_ms(),
    }
}

fn step_upsert(
    step_id: &str,
    state: StepExecutionState,
    path: &str,
    max_attempts: Option<u32>,
) -> UpsertStepCheckpointRequest {
    UpsertStepCheckpointRequest {
        step_id: step_id.to_string(),
        state,
        attempt_id: Some("att-1".to_string()),
        write_target_path: Some(path.to_string()),
        expected_content_sha256: None,
        output_summary: None,
        max_recovery_attempts: max_attempts,
    }
}

fn seed_running_crash(data_dir: &Path, ws_dir: &Path) -> (String, String) {
    let bridge1 = open_bridge(data_dir, ws_dir, None);
    let goal = bridge1
        .goals()
        .create(sample_goal("crash-runaway-goal"), now_ms())
        .expect("create goal");
    bridge1
        .goals()
        .resume(&goal.id, now_ms())
        .expect("resume goal");

    let task = bridge1
        .tasks()
        .create_task(
            CreateTaskRequest {
                title: "crash-active-task".to_string(),
                kind: Some(TaskKind::Manual),
                source_id: None,
                owner_id: None,
                project_id: None,
                session_id: Some("sess-crash".to_string()),
                event_id: Some("ev-crash-create".to_string()),
            },
            now_ms(),
        )
        .expect("create task")
        .record;
    bridge1
        .tasks()
        .transition(
            &task.id,
            TransitionTaskRequest {
                to_state: TaskState::Running,
                event_id: "ev-crash-run".to_string(),
                reason: Some("active before crash".to_string()),
                actor: None,
                attempt_id: None,
                verification_id: None,
            },
            now_ms(),
        )
        .expect("transition running");
    bridge1
        .recovery()
        .upsert_step(
            &task.id,
            step_upsert(
                "step-write",
                StepExecutionState::InProgress,
                "work.txt",
                None,
            ),
            now_ms(),
        )
        .expect("upsert in_progress step");

    bridge1.automation_runner().set_client_open(true);
    bridge1
        .automation_runner()
        .start(Arc::downgrade(&bridge1), Duration::from_secs(60))
        .expect("start runner");
    (goal.id, task.id)
}

#[tokio::test]
async fn checkpoint_persists_and_completed_steps_never_reexecute_after_restart() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("ws");
    let (url, req_count, srv) = spawn_mock_server().await;

    let (task_id, step_id) = {
        let bridge1 = open_bridge(&data_dir, &ws_dir, Some(&url));
        let sched = bridge1
            .schedules()
            .create(one_shot_schedule("cp-oneshot"), now_ms())
            .expect("create schedule");
        bridge1
            .automation_runner()
            .tick_once(&bridge1, now_ms())
            .await
            .expect("tick_once bridge1");
        assert_eq!(req_count.load(Ordering::SeqCst), 1);

        let task = bridge1
            .tasks()
            .find_by_source(TaskKind::Schedule, &sched.id)
            .expect("schedule task");
        let step_id = format!("sched-oneshot-{}", sched.id);
        assert!(data_dir.join("task_checkpoints.json").is_file());
        let cp = bridge1.recovery().get_checkpoint(&task.id).expect("cp");
        let st = cp
            .steps
            .iter()
            .find(|s| s.step_id == step_id)
            .expect("step");
        assert_eq!(st.state, StepExecutionState::Completed);
        (task.id, step_id)
    };

    let bridge2 = open_bridge(&data_dir, &ws_dir, Some(&url));
    let dec = bridge2
        .recovery()
        .prepare_step_execution(&task_id, &step_id, None, now_ms())
        .expect("prepare completed step");
    assert_eq!(dec, StepDispatchDecision::SkipAlreadyCompleted);

    let goal = bridge2
        .goals()
        .create(sample_goal("preconfirmed-goal"), now_ms())
        .expect("create goal");
    bridge2
        .goals()
        .resume(&goal.id, now_ms())
        .expect("resume goal");
    let goal_task = bridge2
        .tasks()
        .create_task(
            CreateTaskRequest {
                title: goal.title.clone(),
                kind: Some(TaskKind::GoalLoop),
                source_id: Some(goal.id.clone()),
                owner_id: None,
                project_id: None,
                session_id: None,
                event_id: Some(format!("pre-goal-task-{}", goal.id)),
            },
            now_ms(),
        )
        .expect("create goal task")
        .record;
    let goal_step = format!("goal-{}-iter-1", goal.id);
    bridge2
        .recovery()
        .confirm_step_completed(&goal_task.id, &goal_step, Some("pre"), None, now_ms())
        .expect("confirm goal iter-1");

    bridge2
        .automation_runner()
        .tick_once(&bridge2, now_ms())
        .await
        .expect("tick_once bridge2");
    assert_eq!(req_count.load(Ordering::SeqCst), 1);
    srv.abort();
}

#[tokio::test]
async fn unknown_write_outcome_forbids_blind_retry_and_verifies_disk_before_resume() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("ws");
    let bridge = open_bridge(&data_dir, &ws_dir, None);
    let server = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start server");
    let base = server.base_url();

    let (st_c, v_c) = http_json(
        &base,
        Method::POST,
        "/v1/tasks",
        Some(json!({ "title": "write-verify-task", "event_id": "ev-create-wv" })),
    )
    .await;
    assert_eq!(st_c, StatusCode::CREATED, "create: {v_c}");
    let tid = v_c["task"]["id"].as_str().expect("task id").to_string();

    let tr_path = format!("/v1/tasks/{tid}/transition");
    let (st_r, _) = http_json(
        &base,
        Method::POST,
        &tr_path,
        Some(json!({ "to_state": "running", "event_id": "ev-run-wv" })),
    )
    .await;
    assert_eq!(st_r, StatusCode::OK);

    let rec = bridge.recovery();
    let sha = sha256_hex(b"exact");
    rec.begin_step_write(
        &tid,
        "s_applied",
        Some("a1"),
        "applied.txt",
        Some(&sha),
        now_ms(),
    )
    .expect("begin s_applied");
    fs::write(ws_dir.join("applied.txt"), b"exact").expect("write applied.txt");
    rec.begin_step_write(&tid, "s_missing", Some("a1"), "missing.txt", None, now_ms())
        .expect("begin s_missing");
    rec.begin_step_write(
        &tid,
        "s_escape",
        Some("a1"),
        "../outside.txt",
        None,
        now_ms(),
    )
    .expect("begin s_escape");
    rec.mark_interrupted_on_crash(&tid, "crash", now_ms())
        .expect("mark crash");
    let blocked = rec.prepare_step_execution(&tid, "s_missing", None, now_ms());
    assert!(matches!(blocked, Err(SomaError::InvalidRequest(_))));

    let rec_path = format!("/v1/tasks/{tid}/recover");
    let (st1, v1) = http_json(
        &base,
        Method::POST,
        &rec_path,
        Some(json!({ "reason": "disk verify", "resume_task": false })),
    )
    .await;
    assert_eq!(st1, StatusCode::OK, "recover 1: {v1}");
    let rep1: TaskRecoveryReport = serde_json::from_value(v1["report"].clone()).expect("rep1");
    assert!(!rep1.ready_to_resume);
    let out = |sid: &str| {
        rep1.verified_steps
            .iter()
            .find(|v| v.step_id == sid)
            .map(|v| v.outcome)
    };
    assert_eq!(
        out("s_applied"),
        Some(WriteVerificationOutcome::AlreadyApplied)
    );
    assert_eq!(
        out("s_missing"),
        Some(WriteVerificationOutcome::NotAppliedSafeToRetry)
    );
    assert_eq!(
        out("s_escape"),
        Some(WriteVerificationOutcome::UnverifiableRequiresManual)
    );

    let cp1 = rec.get_checkpoint(&tid).expect("cp1");
    let st_of = |sid: &str| cp1.steps.iter().find(|s| s.step_id == sid).map(|s| s.state);
    assert_eq!(st_of("s_applied"), Some(StepExecutionState::Completed));
    assert_eq!(st_of("s_missing"), Some(StepExecutionState::Pending));
    assert_eq!(st_of("s_escape"), Some(StepExecutionState::WriteUnknown));

    let step_path = format!("/v1/tasks/{tid}/checkpoint/step");
    let (st_up, _) = http_json(
        &base,
        Method::POST,
        &step_path,
        Some(json!({
            "step_id": "s_escape",
            "state": "write_unknown",
            "write_target_path": "safe.txt",
        })),
    )
    .await;
    assert_eq!(st_up, StatusCode::OK);
    let (st_p, _) = http_json(
        &base,
        Method::POST,
        &tr_path,
        Some(json!({ "to_state": "paused", "event_id": "ev-pause-wv" })),
    )
    .await;
    assert_eq!(st_p, StatusCode::OK);
    let (st2, v2) = http_json(
        &base,
        Method::POST,
        &rec_path,
        Some(json!({ "reason": "safe resume", "resume_task": true })),
    )
    .await;
    assert_eq!(st2, StatusCode::OK, "recover 2: {v2}");
    let rep2: TaskRecoveryReport = serde_json::from_value(v2["report"].clone()).expect("rep2");
    assert!(rep2.ready_to_resume);
    assert_eq!(
        bridge.tasks().get_task(&tid).expect("task").state,
        TaskState::Pending
    );
    server.shutdown();
}

#[tokio::test]
async fn outbound_model_requests_independently_accounted_and_crash_orphans_reconciled() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("ws");
    let (url, req_count, srv) = spawn_mock_server().await;

    {
        let bridge1 = open_bridge(&data_dir, &ws_dir, Some(&url));
        let server = start_bridge_server(
            Arc::clone(&bridge1),
            BridgeServerConfig {
                host: "127.0.0.1".to_string(),
                port: 0,
            },
        )
        .await
        .expect("start server");
        let base = server.base_url();

        bridge1
            .create_session(CreateSessionRequest {
                session_id: "sess-ledger".to_string(),
                model_id: "mock-model".to_string(),
                provider_id: "mock-anthropic".to_string(),
                timestamp_ms: now_ms(),
            })
            .expect("create session");
        bridge1
            .submit_turn("sess-ledger", turn_request("hello"))
            .await
            .expect("submit turn");

        let (st, body) = http_json(&base, Method::GET, "/v1/model-requests", None).await;
        assert_eq!(st, StatusCode::OK, "model-requests: {body}");
        let entries: Vec<ModelRequestRecord> =
            serde_json::from_value(body["requests"].clone()).expect("parse requests");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, ModelRequestStatus::Succeeded);
        assert_eq!(entries[0].input_tokens, 12);
        assert_eq!(entries[0].output_tokens, 4);
        assert_eq!(entries[0].total_tokens, 16);

        let cancel = CancelToken::new();
        cancel.cancel();
        let res = bridge1
            .submit_turn_with_cancel("sess-ledger", turn_request("cancelled"), cancel, None)
            .await;
        assert!(res.is_err());
        assert_eq!(bridge1.model_requests().list_requests(None, None).len(), 1);
        assert_eq!(req_count.load(Ordering::SeqCst), 1);

        bridge1
            .model_requests()
            .record_dispatched(ModelRequestDispatch {
                request_id: "req-orphan-crash".to_string(),
                task_id: None,
                session_id: "sess-ledger".to_string(),
                model: "mock-model".to_string(),
                provider_id: "mock-anthropic".to_string(),
                dispatched_at_ms: now_ms(),
            })
            .expect("record dispatched");
        server.shutdown();
    }

    let bridge2 = open_bridge(&data_dir, &ws_dir, Some(&url));
    let entries = bridge2.model_requests().list_requests(None, None);
    let orphan = entries
        .iter()
        .find(|r| r.request_id == "req-orphan-crash")
        .expect("orphan entry");
    assert_eq!(orphan.status, ModelRequestStatus::OrphanedUnknown);
    let summary = bridge2.model_requests().audit_summary(None, None);
    assert_eq!(summary.succeeded, 1);
    assert_eq!(summary.orphaned_unknown, 1);
    assert_eq!(summary.in_flight, 0);
    srv.abort();
}

#[tokio::test]
async fn abnormal_crash_prevents_runaway_consumption_and_enforces_recovery_cap() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("ws");
    let (url, req_count, srv) = spawn_mock_server().await;

    let (goal_id, task_id) = seed_running_crash(&data_dir, &ws_dir);

    let bridge2 = open_bridge(&data_dir, &ws_dir, Some(&url));
    let r2 = bridge2.automation_runner();
    assert!(r2.status().recovered_from_crash);
    let g2 = bridge2
        .goals()
        .list()
        .into_iter()
        .find(|g| g.id == goal_id)
        .expect("goal present");
    assert_eq!(g2.status, GoalStatus::Paused);
    assert_eq!(
        bridge2.tasks().get_task(&task_id).expect("task").state,
        TaskState::Paused
    );

    let rec = bridge2.recovery();
    let cp = rec.get_checkpoint(&task_id).expect("checkpoint");
    assert!(cp.requires_explicit_recovery);
    let step = cp
        .steps
        .iter()
        .find(|s| s.step_id == "step-write")
        .expect("step");
    assert_eq!(step.state, StepExecutionState::WriteUnknown);

    assert!(
        r2.start(Arc::downgrade(&bridge2), Duration::from_secs(60))
            .is_err()
    );
    assert!(
        rec.prepare_step_execution(&task_id, "step-write", None, now_ms())
            .is_err()
    );
    let _ = r2.tick_once(&bridge2, now_ms()).await;
    assert_eq!(req_count.load(Ordering::SeqCst), 0);

    rec.upsert_step(
        &task_id,
        step_upsert(
            "step-blocked",
            StepExecutionState::WriteUnknown,
            "../blocked.txt",
            Some(1),
        ),
        now_ms(),
    )
    .expect("set recovery cap");
    let first = rec
        .recover_task(&task_id, &ws_dir, RecoverTaskRequest::default(), now_ms())
        .expect("first recover_task");
    assert!(!first.ready_to_resume);
    let second = rec.recover_task(&task_id, &ws_dir, RecoverTaskRequest::default(), now_ms());
    assert!(matches!(second, Err(SomaError::InvalidRequest(_))));
    srv.abort();
}
