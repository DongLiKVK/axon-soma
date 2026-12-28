#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use http::header::CONTENT_TYPE;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{
    AttemptStatus, BridgeConfig, BridgeServerConfig, ConfigureGatewayRequest, CreateGoalRequest,
    CreateScheduleRequest, CreateTaskRequest, ExecutionAttemptRecord, FinishAttemptRequest,
    GatewayApiFormat, RecordVerificationRequest, SessionBridge, ShutdownKind, SomaError,
    StartAttemptRequest, TaskKind, TaskRecord, TaskState, TaskStore, TaskTransitionEvent,
    TransitionTaskRequest, VerificationResultRecord, VerificationVerdict, start_bridge_server,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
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

fn create_req(title: &str, event_id: &str) -> CreateTaskRequest {
    CreateTaskRequest {
        title: title.to_string(),
        kind: Some(TaskKind::Manual),
        source_id: None,
        owner_id: None,
        project_id: None,
        session_id: None,
        event_id: Some(event_id.to_string()),
    }
}

fn transition_req(to_state: TaskState, event_id: &str) -> TransitionTaskRequest {
    TransitionTaskRequest {
        to_state,
        event_id: event_id.to_string(),
        reason: Some(format!("to {to_state}")),
        actor: Some("e2e".to_string()),
        attempt_id: None,
        verification_id: None,
    }
}

fn assert_invalid(store: &TaskStore, task_id: &str, to: TaskState, ev: &str) {
    let res = store.transition(task_id, transition_req(to, ev), 999);
    assert!(matches!(res, Err(SomaError::InvalidRequest(_))));
}

fn snapshot_store_files(data_dir: &Path) -> Vec<Vec<u8>> {
    [
        "tasks.json",
        "task_attempts.json",
        "task_verifications.json",
        "task_transitions.jsonl",
    ]
    .iter()
    .map(|name| fs::read(data_dir.join(name)).expect("read store file"))
    .collect()
}

fn run_five_ops(
    store: &TaskStore,
    expect_applied: bool,
    prev: Option<(&str, &str, &str)>,
) -> (String, String, String) {
    let c = store
        .create_task(create_req("idem-task", "ev_c"), 100)
        .expect("create");
    assert_eq!(
        (c.applied, c.deduplicated),
        (expect_applied, !expect_applied)
    );
    let tid = c.record.id;

    let t = store
        .transition(&tid, transition_req(TaskState::Running, "ev_t"), 101)
        .expect("transition");
    assert_eq!(
        (t.applied, t.deduplicated),
        (expect_applied, !expect_applied)
    );

    let a = store
        .start_attempt(
            &tid,
            StartAttemptRequest {
                event_id: "ev_a".to_string(),
            },
            102,
        )
        .expect("start attempt");
    assert_eq!(
        (a.applied, a.deduplicated),
        (expect_applied, !expect_applied)
    );
    let aid = a.record.attempt_id;

    let f = store
        .finish_attempt(
            &tid,
            &aid,
            FinishAttemptRequest {
                status: AttemptStatus::Succeeded,
                event_id: "ev_f".to_string(),
                model_request_count: 1,
                tokens_used: 10,
                summary: Some("done".to_string()),
                error: None,
            },
            103,
        )
        .expect("finish attempt");
    assert_eq!(
        (f.applied, f.deduplicated),
        (expect_applied, !expect_applied)
    );

    let v = store
        .record_verification(
            &tid,
            RecordVerificationRequest {
                attempt_id: Some(aid.clone()),
                verdict: VerificationVerdict::Passed,
                checker: "checker".to_string(),
                summary: "passed".to_string(),
                details: None,
                event_id: "ev_v".to_string(),
            },
            104,
        )
        .expect("record verification");
    assert_eq!(
        (v.applied, v.deduplicated),
        (expect_applied, !expect_applied)
    );
    let vid = v.record.verification_id;

    if let Some((pt, pa, pv)) = prev {
        assert_eq!((tid.as_str(), aid.as_str(), vid.as_str()), (pt, pa, pv));
    }
    let d = store.get_task_detail(&tid).expect("task detail");
    assert_eq!(d.task.attempt_count, 1);
    assert_eq!(d.attempts.len(), 1);
    assert_eq!(d.verifications.len(), 1);
    assert_eq!(d.transitions.len(), 1);
    (tid, aid, vid)
}

fn assert_four_backing_files(data_dir: &Path, task_id: &str, attempt_id: &str, ver_id: &str) {
    let tasks: Vec<TaskRecord> =
        serde_json::from_slice(&fs::read(data_dir.join("tasks.json")).expect("tasks.json"))
            .expect("parse tasks.json");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, task_id);
    assert_eq!(tasks[0].create_event_id.as_deref(), Some("ev_sep_c"));

    let attempts: Vec<ExecutionAttemptRecord> = serde_json::from_slice(
        &fs::read(data_dir.join("task_attempts.json")).expect("task_attempts.json"),
    )
    .expect("parse task_attempts.json");
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].attempt_id, attempt_id);
    assert_eq!(attempts[0].task_id, task_id);
    assert_eq!(attempts[0].event_id, "ev_sep_a");
    assert_eq!(attempts[0].finish_event_id.as_deref(), Some("ev_sep_f"));

    let vers: Vec<VerificationResultRecord> = serde_json::from_slice(
        &fs::read(data_dir.join("task_verifications.json")).expect("task_verifications.json"),
    )
    .expect("parse task_verifications.json");
    assert_eq!(vers.len(), 1);
    assert_eq!(vers[0].verification_id, ver_id);
    assert_eq!(vers[0].task_id, task_id);
    assert_eq!(vers[0].attempt_id.as_deref(), Some(attempt_id));
    assert_eq!(vers[0].event_id, "ev_sep_v");

    let tr_text =
        fs::read_to_string(data_dir.join("task_transitions.jsonl")).expect("transitions.jsonl");
    let trs: Vec<TaskTransitionEvent> = tr_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("parse transition jsonl"))
        .collect();
    assert_eq!(trs.len(), 1);
    assert_eq!(trs[0].task_id, task_id);
    assert_eq!(trs[0].event_id, "ev_sep_t");
}

fn assert_automation_task(bridge: &SessionBridge, kind: TaskKind, source_id: &str) {
    let task = bridge
        .tasks()
        .find_by_source(kind, source_id)
        .expect("automation task present");
    let d = bridge
        .tasks()
        .get_task_detail(&task.id)
        .expect("automation task detail");
    assert!(
        d.attempts
            .iter()
            .any(|a| a.status == AttemptStatus::Succeeded && a.model_request_count == 1),
        "expected succeeded attempt with model_request_count == 1"
    );
    assert!(
        d.verifications
            .iter()
            .any(|v| v.verdict == VerificationVerdict::Passed),
        "expected passed verification"
    );
    assert!(
        d.transitions.len() >= 2,
        "expected >= 2 transitions, got {}",
        d.transitions.len()
    );
}

#[tokio::test]
async fn all_eight_task_states_and_invalid_transitions_rejected() {
    let tmp = tempdir().expect("tempdir");
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), None);
    let store = bridge.tasks();

    let task_a = store
        .create_task(create_req("path-a", "ev_a_create"), 100)
        .expect("create task_a")
        .record;
    assert_eq!(task_a.state, TaskState::Pending);
    assert_invalid(&store, &task_a.id, TaskState::Completed, "ev_inv_pc");

    let path_a = [
        TaskState::Running,
        TaskState::WaitingApproval,
        TaskState::Running,
        TaskState::WaitingResource,
        TaskState::Paused,
        TaskState::Running,
        TaskState::Completed,
    ];
    for (idx, state) in path_a.into_iter().enumerate() {
        let ev = format!("ev_a_{idx}");
        let res = store
            .transition(&task_a.id, transition_req(state, &ev), 110 + idx as u64)
            .expect("valid transition path_a");
        assert_eq!(res.record.state, state);
    }
    assert_invalid(&store, &task_a.id, TaskState::Running, "ev_inv_cr");

    let task_b = store
        .create_task(create_req("path-b", "ev_b_create"), 200)
        .expect("create task_b")
        .record;
    store
        .transition(
            &task_b.id,
            transition_req(TaskState::Running, "ev_b_0"),
            201,
        )
        .expect("b -> running");
    assert_invalid(&store, &task_b.id, TaskState::Pending, "ev_inv_rp");
    for (idx, state) in [TaskState::Failed, TaskState::Running, TaskState::Cancelled]
        .into_iter()
        .enumerate()
    {
        let ev = format!("ev_b_rest_{idx}");
        let res = store
            .transition(&task_b.id, transition_req(state, &ev), 210 + idx as u64)
            .expect("valid transition path_b");
        assert_eq!(res.record.state, state);
    }
    assert_invalid(&store, &task_b.id, TaskState::Pending, "ev_inv_xp");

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

    let (st_ok, v_ok) = http_json(&base, Method::GET, "/v1/tasks?state=completed", None).await;
    assert_eq!(st_ok, StatusCode::OK, "list completed: {v_ok}");
    let tasks = v_ok["tasks"].as_array().expect("tasks array");
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["id"], task_a.id);
    assert_eq!(tasks[0]["state"], "completed");

    let (st_bad, v_bad) = http_json(&base, Method::GET, "/v1/tasks?state=bogus", None).await;
    assert_eq!(st_bad, StatusCode::BAD_REQUEST, "bogus state: {v_bad}");
    assert_eq!(v_bad["ok"], false);
    server.shutdown();
}

#[tokio::test]
async fn task_attempt_verification_physically_separated_and_traceable() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let bridge = open_bridge(&data_dir, &tmp.path().join("ws"), None);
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

    let (s_c, v_c) = http_json(
        &base,
        Method::POST,
        "/v1/tasks",
        Some(json!({ "title": "sep-task", "kind": "manual", "event_id": "ev_sep_c" })),
    )
    .await;
    assert_eq!(s_c, StatusCode::CREATED, "create: {v_c}");
    let task_id = v_c["task"]["id"].as_str().expect("task id").to_string();

    let (s_t, v_t) = http_json(
        &base,
        Method::POST,
        &format!("/v1/tasks/{task_id}/transition"),
        Some(json!({ "to_state": "running", "event_id": "ev_sep_t", "actor": "e2e" })),
    )
    .await;
    assert_eq!(s_t, StatusCode::OK, "transition: {v_t}");

    let (s_a, v_a) = http_json(
        &base,
        Method::POST,
        &format!("/v1/tasks/{task_id}/attempts"),
        Some(json!({ "event_id": "ev_sep_a" })),
    )
    .await;
    assert_eq!(s_a, StatusCode::CREATED, "start attempt: {v_a}");
    let att_id = v_a["attempt"]["attempt_id"]
        .as_str()
        .expect("attempt id")
        .to_string();

    let (s_f, v_f) = http_json(
        &base,
        Method::POST,
        &format!("/v1/tasks/{task_id}/attempts/{att_id}/finish"),
        Some(json!({
            "status": "succeeded",
            "event_id": "ev_sep_f",
            "model_request_count": 2,
            "tokens_used": 90,
            "summary": "finished"
        })),
    )
    .await;
    assert_eq!(s_f, StatusCode::OK, "finish attempt: {v_f}");

    let (s_v, v_v) = http_json(
        &base,
        Method::POST,
        &format!("/v1/tasks/{task_id}/verifications"),
        Some(json!({
            "attempt_id": att_id,
            "verdict": "passed",
            "checker": "e2e-check",
            "summary": "all green",
            "event_id": "ev_sep_v"
        })),
    )
    .await;
    assert_eq!(s_v, StatusCode::CREATED, "record verification: {v_v}");
    let ver_id = v_v["verification"]["verification_id"]
        .as_str()
        .expect("verification id")
        .to_string();

    let (s_g, v_g) = http_json(&base, Method::GET, &format!("/v1/tasks/{task_id}"), None).await;
    assert_eq!(s_g, StatusCode::OK, "get task: {v_g}");
    assert_eq!(v_g["task"]["current_attempt_id"], att_id);
    assert_eq!(v_g["task"]["last_verification_id"], ver_id);

    let (s_tr, v_tr) = http_json(
        &base,
        Method::GET,
        &format!("/v1/tasks/{task_id}/transitions"),
        None,
    )
    .await;
    assert_eq!(s_tr, StatusCode::OK, "list transitions: {v_tr}");
    assert_eq!(v_tr["transitions"][0]["event_id"], "ev_sep_t");

    assert_four_backing_files(&data_dir, &task_id, &att_id, &ver_id);
    server.shutdown();
}

#[tokio::test]
async fn duplicate_events_are_strictly_idempotent_in_memory_and_after_restart() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");

    let (tid, aid, vid, snap) = {
        let store = TaskStore::open(data_dir.clone()).expect("open store");
        let (tid, aid, vid) = run_five_ops(&store, true, None);
        run_five_ops(&store, false, Some((&tid, &aid, &vid)));
        let snap = snapshot_store_files(&data_dir);
        (tid, aid, vid, snap)
    };

    let reopened = TaskStore::open(data_dir.clone()).expect("reopen store");
    run_five_ops(&reopened, false, Some((&tid, &aid, &vid)));
    assert_eq!(snapshot_store_files(&data_dir), snap);
}

async fn spawn_mock_server_with_hold(
    hold_first: bool,
) -> (String, Arc<AtomicUsize>, Arc<Notify>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock local_addr");
    let req_count = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let first = Arc::new(AtomicBool::new(hold_first));
    let (count_srv, rel_srv) = (Arc::clone(&req_count), Arc::clone(&release));
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let count = Arc::clone(&count_srv);
            let rel = Arc::clone(&rel_srv);
            let should_hold = first.swap(false, Ordering::SeqCst);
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
                if should_hold {
                    rel.notified().await;
                }
                let tail = format!("{:x}\r\n{SSE_REST}\r\n0\r\n\r\n", SSE_REST.len());
                let _ = stream.write_all(tail.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });
    (format!("http://{addr}"), req_count, release, task)
}

#[tokio::test]
async fn goal_retry_after_cancellation_starts_fresh_attempt() {
    let tmp = tempdir().expect("tempdir");
    let (url, req_count, release, srv) = spawn_mock_server_with_hold(true).await;
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), Some(&url));
    let runner = bridge.automation_runner();
    runner.set_client_open(true);

    let goal = bridge
        .goals()
        .create(
            CreateGoalRequest {
                title: "retry-goal".to_string(),
                objective: "retry after cancel".to_string(),
                verify_command: None,
                session_id: None,
                max_iterations: Some(2),
                max_consecutive_failures: Some(2),
                budget_cap_tokens: None,
                permission_mode: None,
                owner_id: None,
                project_id: None,
            },
            now_ms(),
        )
        .expect("create goal");
    bridge
        .goals()
        .resume(&goal.id, now_ms())
        .expect("resume goal");

    runner
        .start(Arc::downgrade(&bridge), Duration::from_millis(40))
        .expect("start runner");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while req_count.load(Ordering::SeqCst) < 1 {
        assert!(tokio::time::Instant::now() < deadline, "wait req 1");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    bridge
        .shutdown_runtime_and_drain(ShutdownKind::ExplicitStop, Some("cancel in flight"))
        .await;
    release.notify_waiters();

    let task = bridge
        .tasks()
        .find_by_source(TaskKind::GoalLoop, &goal.id)
        .expect("task present after cancel");
    let after_cancel = bridge.tasks().get_task_detail(&task.id).expect("detail 1");
    assert_eq!(after_cancel.task.state, TaskState::Paused);
    assert_eq!(after_cancel.attempts.len(), 1);
    assert_eq!(after_cancel.attempts[0].status, AttemptStatus::Cancelled);
    let g_after_cancel = bridge
        .goals()
        .list()
        .into_iter()
        .find(|g| g.id == goal.id)
        .expect("goal present");
    assert_eq!(g_after_cancel.iteration, 0);

    runner
        .resume(Arc::downgrade(&bridge), Duration::from_millis(40), None)
        .expect("resume runner");
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
    while bridge
        .tasks()
        .get_task_detail(&task.id)
        .is_none_or(|d| d.attempts.len() < 2 || d.attempts[1].status != AttemptStatus::Succeeded)
    {
        assert!(tokio::time::Instant::now() < deadline2, "wait attempt 2");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let final_detail = bridge.tasks().get_task_detail(&task.id).expect("detail 2");
    assert_eq!(final_detail.attempts.len(), 2);
    assert_eq!(final_detail.attempts[0].status, AttemptStatus::Cancelled);
    assert_eq!(final_detail.attempts[1].status, AttemptStatus::Succeeded);
    assert_eq!(final_detail.attempts[1].attempt_number, 2);
    assert!(final_detail.verifications.iter().any(|v| {
        v.attempt_id.as_deref() == Some(final_detail.attempts[1].attempt_id.as_str())
            && v.verdict == VerificationVerdict::Passed
    }));

    bridge
        .shutdown_runtime_and_drain(ShutdownKind::ExplicitStop, Some("done"))
        .await;
    srv.abort();
}

#[tokio::test]
async fn automation_runner_records_unified_task_attempt_and_verification() {
    let tmp = tempdir().expect("tempdir");
    let (url, req_count, srv) = spawn_mock_server().await;
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), Some(&url));
    let runner = bridge.automation_runner();
    runner.set_client_open(true);

    let sched = bridge
        .schedules()
        .create(
            CreateScheduleRequest {
                name: "due-oneshot".to_string(),
                prompt: "ping schedule".to_string(),
                session_id: None,
                cron_expr: None,
                run_at_ms: Some(now_ms().saturating_sub(1_000)),
                enabled: Some(true),
                max_runs: Some(1),
                permission_mode: None,
                owner_id: None,
                project_id: None,
            },
            now_ms(),
        )
        .expect("create schedule");

    let goal = bridge
        .goals()
        .create(
            CreateGoalRequest {
                title: "oneshot-goal".to_string(),
                objective: "single mock iteration".to_string(),
                verify_command: None,
                session_id: None,
                max_iterations: Some(1),
                max_consecutive_failures: Some(2),
                budget_cap_tokens: None,
                permission_mode: None,
                owner_id: None,
                project_id: None,
            },
            now_ms(),
        )
        .expect("create goal");
    bridge
        .goals()
        .resume(&goal.id, now_ms())
        .expect("resume goal");

    runner
        .tick_once(&bridge, now_ms())
        .await
        .expect("tick_once");
    assert!(
        req_count.load(Ordering::SeqCst) >= 2,
        "expected >= 2 model requests, got {}",
        req_count.load(Ordering::SeqCst)
    );

    assert_automation_task(&bridge, TaskKind::Schedule, &sched.id);
    assert_automation_task(&bridge, TaskKind::GoalLoop, &goal.id);

    bridge
        .shutdown_runtime_and_drain(ShutdownKind::ExplicitStop, Some("test done"))
        .await;
    srv.abort();
}
