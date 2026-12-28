#![forbid(unsafe_code)]

use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use axon_protocol::sha256_hex;
use http::header::CONTENT_TYPE;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde_json::{Value, json};
use soma_core::{
    BridgeConfig, BridgeServerConfig, ConfigureGatewayRequest, CreateGoalRequest,
    CreateScheduleRequest, CreateSessionRequest, CreateTaskRequest, GatewayApiFormat,
    ModelRequestDispatch, ModelRequestRecord, ModelRequestStatus, SessionBridge, ShutdownKind,
    StepDispatchDecision, StepExecutionState, SubmitTurnRequest, TaskKind, TaskRecoveryReport,
    TaskState, TransitionTaskRequest, WriteVerificationOutcome, start_bridge_server,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const SSE_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"mock-model\",\"content\":[],\"usage\":{\"input_tokens\":12,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":1}}}\n\n";
const SSE_REST: &str = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"mock-ok\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":4}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

const SEVEN_STATE_FILES: [&str; 7] = [
    "automation_lifecycle.json",
    "tasks.json",
    "task_attempts.json",
    "task_verifications.json",
    "task_transitions.jsonl",
    "task_checkpoints.json",
    "model_request_ledger.json",
];

enum FaultMode {
    NormalSse,
    Slow(Duration, Arc<Notify>),
    Http500,
    MidStreamDrop,
}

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

async fn handle_mock_conn(mut stream: TcpStream, count: Arc<AtomicUsize>, mode: FaultMode) {
    if read_http_request(&mut stream).await.is_none() {
        return;
    }
    count.fetch_add(1, Ordering::SeqCst);
    match mode {
        FaultMode::Http500 => {
            let body = r#"{"error":{"type":"api_error","message":"injected 500"}}"#;
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.flush().await;
        }
        FaultMode::MidStreamDrop => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{SSE_START}\r\n",
                SSE_START.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.flush().await;
        }
        FaultMode::Slow(delay, release) => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{SSE_START}\r\n",
                SSE_START.len()
            );
            if stream.write_all(head.as_bytes()).await.is_err() || stream.flush().await.is_err() {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = release.notified() => {}
            }
            let tail = format!("{:x}\r\n{SSE_REST}\r\n0\r\n\r\n", SSE_REST.len());
            let _ = stream.write_all(tail.as_bytes()).await;
            let _ = stream.flush().await;
        }
        FaultMode::NormalSse => {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{SSE_START}\r\n",
                SSE_START.len()
            );
            if stream.write_all(head.as_bytes()).await.is_err() || stream.flush().await.is_err() {
                return;
            }
            let tail = format!("{:x}\r\n{SSE_REST}\r\n0\r\n\r\n", SSE_REST.len());
            let _ = stream.write_all(tail.as_bytes()).await;
            let _ = stream.flush().await;
        }
    }
}

async fn spawn_fault_server(faults: Vec<FaultMode>) -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let req_count = Arc::new(AtomicUsize::new(0));
    let queue = Arc::new(Mutex::new(VecDeque::from(faults)));
    let (count_srv, queue_srv) = (Arc::clone(&req_count), Arc::clone(&queue));
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mode = queue_srv.lock().pop_front().unwrap_or(FaultMode::NormalSse);
            tokio::spawn(handle_mock_conn(stream, Arc::clone(&count_srv), mode));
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
        let cred = ["local", "mock", "hdr"].join("-");
        let gw_req: ConfigureGatewayRequest = serde_json::from_value(json!({
            "provider_id": "mock-anthropic",
            "endpoint_url": url,
            "default_model": "mock-model",
            "api_format": GatewayApiFormat::AnthropicMessages,
            "api_key": cred,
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

fn sample_goal(title: &str, max_iter: u32) -> CreateGoalRequest {
    CreateGoalRequest {
        title: title.to_string(),
        objective: "bounded offline loop".to_string(),
        verify_command: None,
        session_id: None,
        max_iterations: Some(max_iter),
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
        stream: true,
        max_tool_rounds: Some(1),
        attachment_ids: Vec::new(),
        timestamp_ms: now_ms(),
    }
}

fn snapshot_seven_files(data_dir: &Path) -> Vec<Vec<u8>> {
    SEVEN_STATE_FILES
        .iter()
        .map(|name| {
            let path = data_dir.join(name);
            assert!(
                path.is_file(),
                "expected persisted file: {}",
                path.display()
            );
            fs::read(&path).expect("read persisted file")
        })
        .collect()
}

#[tokio::test]
async fn p0_4_zero_new_requests_after_stop_under_fault_and_race() {
    let tmp = tempdir().expect("tempdir");
    let release_slow = Arc::new(Notify::new());
    let (url, req_count, srv) = spawn_fault_server(vec![
        FaultMode::Http500,
        FaultMode::MidStreamDrop,
        FaultMode::Slow(Duration::from_secs(5), Arc::clone(&release_slow)),
    ])
    .await;
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), Some(&url));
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

    // Exercise real HTTP 500 and mid-stream drop fault modes before the race test.
    bridge
        .create_session(CreateSessionRequest {
            session_id: "sess-fault".to_string(),
            model_id: "mock-model".to_string(),
            provider_id: "mock-anthropic".to_string(),
            timestamp_ms: now_ms(),
        })
        .expect("create session");
    let _ = bridge
        .submit_turn("sess-fault", turn_request("hit 500"))
        .await;
    let _ = bridge
        .submit_turn("sess-fault", turn_request("hit drop"))
        .await;

    let runner = bridge.automation_runner();
    runner.set_client_open(true);
    runner
        .start(Arc::downgrade(&bridge), Duration::from_millis(40))
        .expect("start runner");

    let sched = bridge
        .schedules()
        .create(one_shot_schedule("race-under-fault"), now_ms())
        .expect("create schedule");
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    runner.set_pre_submit_barrier(Some((Arc::clone(&entered), Arc::clone(&release))));
    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    entered_wait.as_mut().enable();

    let r_bg = Arc::clone(&runner);
    let b_bg = Arc::clone(&bridge);
    let tick_task = tokio::spawn(async move { r_bg.tick_once(&b_bg, now_ms()).await });
    tokio::time::timeout(Duration::from_secs(5), entered_wait)
        .await
        .expect("entered barrier");

    runner
        .stop_and_drain(ShutdownKind::ExplicitStop, Some("fault stop"), None, None)
        .await;
    release.notify_waiters();
    let _ = tick_task.await.expect("join tick");
    runner.set_pre_submit_barrier(None);
    release_slow.notify_waiters();

    let reqs_after_stop = req_count.load(Ordering::SeqCst);
    let (st, ledger_before) = http_json(&base, Method::GET, "/v1/model-requests", None).await;
    assert_eq!(st, StatusCode::OK);
    let ledger_count_before = ledger_before["requests"]
        .as_array()
        .expect("requests array")
        .len();

    tokio::time::sleep(Duration::from_millis(260)).await;
    assert_eq!(req_count.load(Ordering::SeqCst), reqs_after_stop);
    let (_, ledger_after) = http_json(&base, Method::GET, "/v1/model-requests", None).await;
    assert_eq!(
        ledger_after["requests"].as_array().expect("arr").len(),
        ledger_count_before
    );
    assert!(
        bridge
            .schedules()
            .list()
            .into_iter()
            .any(|s| s.id == sched.id && s.run_count == 0)
    );
    server.shutdown();
    srv.abort();
}

#[tokio::test]
async fn p0_4_triple_consecutive_stop_is_strictly_idempotent() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let (url, req_count, srv) = spawn_fault_server(Vec::new()).await;
    let bridge = open_bridge(&data_dir, &tmp.path().join("ws"), Some(&url));
    let runner = bridge.automation_runner();
    runner.set_client_open(true);
    bridge
        .schedules()
        .create(one_shot_schedule("idem-sched"), now_ms())
        .expect("create sched");
    runner.tick_once(&bridge, now_ms()).await.expect("tick");
    assert_eq!(req_count.load(Ordering::SeqCst), 1);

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

    let (st_start, _) = http_json(
        &base,
        Method::POST,
        "/v1/automation/start",
        Some(json!({ "tick_interval_ms": 60 })),
    )
    .await;
    assert_eq!(st_start, StatusCode::OK);

    let (s1, v1) = http_json(&base, Method::POST, "/v1/automation/stop", None).await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(v1["stopped"], true);
    assert_eq!(v1["idempotent_noop"], false);
    assert_eq!(v1["runner"]["stop_count"], 1);
    let snap = snapshot_seven_files(&data_dir);

    for attempt in 2..=3 {
        let (st, val) = http_json(&base, Method::POST, "/v1/automation/stop", None).await;
        assert_eq!(st, StatusCode::OK, "stop {attempt}: {val}");
        assert_eq!(val["stopped"], false);
        assert_eq!(val["idempotent_noop"], true);
        assert_eq!(val["runner"]["stop_count"], 1);
        assert_eq!(snapshot_seven_files(&data_dir), snap);
    }
    server.shutdown();
    srv.abort();
}

#[tokio::test]
async fn p0_4_restart_maintains_single_effective_scheduler_loop() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("ws");
    {
        let bridge1 = open_bridge(&data_dir, &ws_dir, None);
        bridge1.automation_runner().set_client_open(true);
        bridge1
            .automation_runner()
            .start(Arc::downgrade(&bridge1), Duration::from_millis(60))
            .expect("start bridge1");
        bridge1
            .shutdown_runtime_and_drain(ShutdownKind::UserExit, Some("clean exit"))
            .await;
    }

    let bridge2 = open_bridge(&data_dir, &ws_dir, None);
    let st = bridge2.automation_runner().status();
    assert!(!st.running);
    assert_eq!(st.active_loop_count, 0);
    assert!(st.requires_user_resume);

    let server = start_bridge_server(
        Arc::clone(&bridge2),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start server");
    let base = server.base_url();

    let (st_auto, _) = http_json(&base, Method::POST, "/v1/automation/start", None).await;
    assert_eq!(st_auto, StatusCode::BAD_REQUEST);

    for _ in 0..3 {
        let (st_res, _) = http_json(
            &base,
            Method::POST,
            "/v1/automation/resume",
            Some(json!({ "tick_interval_ms": 60 })),
        )
        .await;
        assert_eq!(st_res, StatusCode::OK);
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(bridge2.automation_runner().status().active_loop_count, 1);

    bridge2
        .shutdown_runtime_and_drain(ShutdownKind::ExplicitStop, Some("done"))
        .await;
    server.shutdown();
}

#[tokio::test]
async fn p0_4_crash_recovery_never_reexecutes_completed_work_and_verifies_unknown_writes() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("ws");
    let (url, req_count, srv) = spawn_fault_server(Vec::new()).await;

    let (sched_id, sched_task_id, disk_task_id) = {
        let bridge1 = open_bridge(&data_dir, &ws_dir, Some(&url));
        let runner = bridge1.automation_runner();
        runner.set_client_open(true);
        let sched = bridge1
            .schedules()
            .create(one_shot_schedule("done-before-crash"), now_ms())
            .expect("create sched");
        runner.tick_once(&bridge1, now_ms()).await.expect("tick");
        assert_eq!(req_count.load(Ordering::SeqCst), 1);
        let sched_task = bridge1
            .tasks()
            .find_by_source(TaskKind::Schedule, &sched.id)
            .expect("sched task");

        let disk_task = bridge1
            .tasks()
            .create_task(
                CreateTaskRequest {
                    title: "disk-verify".to_string(),
                    kind: Some(TaskKind::Manual),
                    source_id: None,
                    owner_id: None,
                    project_id: None,
                    session_id: None,
                    event_id: Some("ev-disk-task".to_string()),
                },
                now_ms(),
            )
            .expect("create disk task")
            .record;
        bridge1
            .tasks()
            .transition(
                &disk_task.id,
                TransitionTaskRequest {
                    to_state: TaskState::Running,
                    event_id: "ev-disk-run".to_string(),
                    reason: None,
                    actor: None,
                    attempt_id: None,
                    verification_id: None,
                },
                now_ms(),
            )
            .expect("run disk task");
        let sha = sha256_hex(b"ok");
        bridge1
            .recovery()
            .begin_step_write(
                &disk_task.id,
                "s_disk",
                None,
                "done.txt",
                Some(&sha),
                now_ms(),
            )
            .expect("begin write");
        fs::write(ws_dir.join("done.txt"), b"ok").expect("write done.txt");

        bridge1
            .model_requests()
            .record_dispatched(ModelRequestDispatch {
                request_id: "req-crash-orphan".to_string(),
                task_id: Some(disk_task.id.clone()),
                session_id: "sess-orphan".to_string(),
                model: "mock-model".to_string(),
                provider_id: "mock-anthropic".to_string(),
                dispatched_at_ms: now_ms(),
            })
            .expect("record orphan");

        runner
            .start(Arc::downgrade(&bridge1), Duration::from_secs(60))
            .expect("start runner");
        (sched.id, sched_task.id, disk_task.id)
    };

    let bridge2 = open_bridge(&data_dir, &ws_dir, Some(&url));
    assert!(bridge2.automation_runner().status().recovered_from_crash);
    assert_eq!(req_count.load(Ordering::SeqCst), 1);
    let orphan = bridge2
        .model_requests()
        .list_requests(Some(&disk_task_id), None);
    assert_eq!(orphan[0].status, ModelRequestStatus::OrphanedUnknown);
    assert!(
        bridge2
            .recovery()
            .prepare_step_execution(&disk_task_id, "s_disk", None, now_ms())
            .is_err()
    );

    let server = start_bridge_server(
        Arc::clone(&bridge2),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start server");
    let base = server.base_url();
    let (st_rec, v_rec) = http_json(
        &base,
        Method::POST,
        &format!("/v1/tasks/{disk_task_id}/recover"),
        Some(json!({ "reason": "verify disk", "resume_task": false })),
    )
    .await;
    assert_eq!(st_rec, StatusCode::OK, "recover: {v_rec}");
    let rep: TaskRecoveryReport = serde_json::from_value(v_rec["report"].clone()).expect("report");
    assert_eq!(
        rep.verified_steps[0].outcome,
        WriteVerificationOutcome::AlreadyApplied
    );
    let cp = bridge2
        .recovery()
        .get_checkpoint(&disk_task_id)
        .expect("checkpoint");
    assert_eq!(cp.steps[0].state, StepExecutionState::Completed);

    let sched_step = format!("sched-oneshot-{sched_id}");
    assert_eq!(
        bridge2
            .recovery()
            .prepare_step_execution(&sched_task_id, &sched_step, None, now_ms())
            .expect("sched step"),
        StepDispatchDecision::SkipAlreadyCompleted
    );

    bridge2
        .automation_runner()
        .resume(Arc::downgrade(&bridge2), Duration::from_secs(60), None)
        .expect("resume");
    bridge2
        .automation_runner()
        .tick_once(&bridge2, now_ms())
        .await
        .expect("tick after resume");
    assert_eq!(req_count.load(Ordering::SeqCst), 1);

    bridge2
        .shutdown_runtime_and_drain(ShutdownKind::ExplicitStop, Some("done"))
        .await;
    server.shutdown();
    srv.abort();
}

#[tokio::test]
async fn p0_4_exit_leaves_no_owned_background_dispatch_and_preserves_foreign_isolation() {
    let tmp = tempdir().expect("tempdir");
    let (url, req_count, srv) = spawn_fault_server(Vec::new()).await;
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), Some(&url));
    let runner = bridge.automation_runner();
    runner.set_client_open(true);
    bridge
        .schedules()
        .create(one_shot_schedule("owned-exit-sched"), now_ms())
        .expect("create sched");
    let goal = bridge
        .goals()
        .create(sample_goal("owned-exit-goal", 5), now_ms())
        .expect("create goal");
    bridge
        .goals()
        .resume(&goal.id, now_ms())
        .expect("resume goal");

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

    runner
        .start(Arc::downgrade(&bridge), Duration::from_millis(40))
        .expect("start runner");

    let (st_f, v_f) = http_json(
        &base,
        Method::POST,
        "/v1/automation/client-state",
        Some(json!({ "open": false, "owner_id": "other-client" })),
    )
    .await;
    assert_eq!(st_f, StatusCode::OK);
    assert_eq!(v_f["owner_mismatch"], true);
    assert!(runner.is_running());

    let (st_o, v_o) = http_json(
        &base,
        Method::POST,
        "/v1/automation/client-state",
        Some(json!({ "open": false })),
    )
    .await;
    assert_eq!(st_o, StatusCode::OK);
    assert_eq!(v_o["owner_mismatch"], false);
    let st = runner.status();
    assert!(!st.running);
    assert_eq!(st.active_loop_count, 0);
    assert!(!st.synoe_open);

    let after_exit = req_count.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(350)).await;
    runner
        .tick_once(&bridge, now_ms())
        .await
        .expect("tick while closed");
    assert_eq!(req_count.load(Ordering::SeqCst), after_exit);
    server.shutdown();
    srv.abort();
}

#[tokio::test]
async fn p0_4_offline_acceptance_zero_paid_models_verified() {
    let tmp = tempdir().expect("tempdir");
    let (url, req_count, srv) = spawn_fault_server(Vec::new()).await;
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), Some(&url));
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

    bridge
        .create_session(CreateSessionRequest {
            session_id: "sess-offline".to_string(),
            model_id: "mock-model".to_string(),
            provider_id: "mock-anthropic".to_string(),
            timestamp_ms: now_ms(),
        })
        .expect("create session");
    bridge
        .submit_turn("sess-offline", turn_request("offline ping"))
        .await
        .expect("submit turn");
    assert_eq!(req_count.load(Ordering::SeqCst), 1);

    let (st, body) = http_json(&base, Method::GET, "/v1/model-requests", None).await;
    assert_eq!(st, StatusCode::OK);
    let entries: Vec<ModelRequestRecord> =
        serde_json::from_value(body["requests"].clone()).expect("requests");
    assert!(!entries.is_empty());
    assert!(entries.iter().all(|e| e.provider_id == "mock-anthropic"));
    let detail = bridge
        .resume_session("sess-offline")
        .expect("session detail");
    assert_eq!(detail.real_billed_receipts, 0);

    server.shutdown();
    srv.abort();
}
