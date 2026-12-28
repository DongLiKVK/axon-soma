#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use http::header::CONTENT_TYPE;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{
    BridgeConfig, BridgeServerConfig, ConfigureGatewayRequest, CreateGoalRequest,
    CreateScheduleRequest, GatewayApiFormat, GoalStatus, PersistedLifecycleRecord,
    RuntimeLifecycleState, SessionBridge, ShutdownKind, start_bridge_server,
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

async fn spawn_mock_server(
    hold: Option<Arc<Notify>>,
) -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock local_addr");
    let req_count = Arc::new(AtomicUsize::new(0));
    let count_srv = Arc::clone(&req_count);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let count = Arc::clone(&count_srv);
            let gate = hold.clone();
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
                if let Some(notify) = gate {
                    notify.notified().await;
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
        let token = ["local", "mock", "tok"].join("-");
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

fn one_shot_schedule(
    name: &str,
    owner_id: Option<String>,
    project_id: Option<String>,
) -> CreateScheduleRequest {
    CreateScheduleRequest {
        name: name.to_string(),
        prompt: "ping".to_string(),
        session_id: None,
        cron_expr: None,
        run_at_ms: Some(now_ms().saturating_sub(1_000)),
        enabled: Some(true),
        max_runs: Some(1),
        permission_mode: None,
        owner_id,
        project_id,
    }
}

fn sample_goal(
    title: &str,
    owner_id: Option<String>,
    project_id: Option<String>,
) -> CreateGoalRequest {
    CreateGoalRequest {
        title: title.to_string(),
        objective: "bounded mock loop".to_string(),
        verify_command: None,
        session_id: None,
        max_iterations: Some(5),
        max_consecutive_failures: Some(3),
        budget_cap_tokens: None,
        permission_mode: None,
        owner_id,
        project_id,
    }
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

async fn wait_for_count(counter: &AtomicUsize, target: usize, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while counter.load(Ordering::SeqCst) < target {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for req_count >= {target} (got {})",
            counter.load(Ordering::SeqCst)
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

async fn wait_for_ticks(bridge: &SessionBridge, min_ticks: u64, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while bridge.automation_runner().status().total_ticks < min_ticks {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for total_ticks >= {min_ticks}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn extract_stop_count(val: &Value) -> u64 {
    val["stop_count"]
        .as_u64()
        .or_else(|| val["runner"]["stop_count"].as_u64())
        .expect("stop_count present")
}

#[tokio::test]
async fn synoe_must_be_open_to_run_and_minimize_lock_does_not_stop() {
    let tmp = tempdir().expect("tempdir");
    let (url, req_count, srv) = spawn_mock_server(None).await;
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), Some(&url));
    let runner = bridge.automation_runner();

    runner.set_client_open(false);
    assert!(
        runner
            .start(Arc::downgrade(&bridge), Duration::from_millis(40))
            .is_err()
    );

    let sched = bridge
        .schedules()
        .create(one_shot_schedule("gated-job", None, None), now_ms())
        .expect("create schedule");
    let _ = runner.tick_once(&bridge, now_ms()).await;
    assert_eq!(req_count.load(Ordering::SeqCst), 0);
    let after_closed = bridge
        .schedules()
        .list()
        .into_iter()
        .find(|s| s.id == sched.id)
        .expect("schedule present");
    assert_eq!(after_closed.run_count, 0);

    runner.set_client_open(true);
    runner
        .start(Arc::downgrade(&bridge), Duration::from_millis(40))
        .expect("start when open");
    wait_for_count(&req_count, 1, Duration::from_secs(5)).await;
    assert_eq!(req_count.load(Ordering::SeqCst), 1);

    let st = runner.status();
    assert!(st.synoe_open && st.running);

    runner
        .stop_and_drain(ShutdownKind::ExplicitStop, Some("test cleanup"), None, None)
        .await;
    srv.abort();
}

#[tokio::test]
async fn stop_submit_turn_race_deterministic_zero_model_requests() {
    let tmp = tempdir().expect("tempdir");
    let (url, req_count, srv) = spawn_mock_server(None).await;
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), Some(&url));
    let runner = bridge.automation_runner();

    runner.set_client_open(true);
    runner
        .start(Arc::downgrade(&bridge), Duration::from_secs(60))
        .expect("start runner");
    wait_for_ticks(&bridge, 1, Duration::from_secs(3)).await;

    let sched = bridge
        .schedules()
        .create(one_shot_schedule("race-job", None, None), now_ms())
        .expect("create schedule");

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    runner.set_pre_submit_barrier(Some((Arc::clone(&entered), Arc::clone(&release))));
    let entered_wait = entered.notified();
    tokio::pin!(entered_wait);
    entered_wait.as_mut().enable();

    let runner_bg = Arc::clone(&runner);
    let bridge_bg = Arc::clone(&bridge);
    let tick_task = tokio::spawn(async move { runner_bg.tick_once(&bridge_bg, now_ms()).await });

    tokio::time::timeout(Duration::from_secs(5), entered_wait)
        .await
        .expect("entered pre_submit_barrier");

    runner
        .stop_and_drain(ShutdownKind::ExplicitStop, Some("race stop"), None, None)
        .await;
    release.notify_waiters();
    let _ = tick_task.await.expect("join tick_once");
    runner.set_pre_submit_barrier(None);

    assert_eq!(req_count.load(Ordering::SeqCst), 0);
    let rec = bridge
        .schedules()
        .list()
        .into_iter()
        .find(|s| s.id == sched.id)
        .expect("schedule present");
    assert_eq!(rec.run_count, 0);
    assert!(rec.enabled);
    srv.abort();
}

#[tokio::test]
async fn active_exit_stops_in_flight_and_zero_post_stop_requests() {
    let tmp = tempdir().expect("tempdir");
    let hold = Arc::new(Notify::new());
    let (url, req_count, srv) = spawn_mock_server(Some(Arc::clone(&hold))).await;
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), Some(&url));
    let runner = bridge.automation_runner();

    let goal = bridge
        .goals()
        .create(sample_goal("in-flight-goal", None, None), now_ms())
        .expect("create goal");
    bridge
        .goals()
        .resume(&goal.id, now_ms())
        .expect("resume goal");

    runner.set_client_open(true);
    runner
        .start(Arc::downgrade(&bridge), Duration::from_millis(40))
        .expect("start runner");
    wait_for_count(&req_count, 1, Duration::from_secs(5)).await;

    bridge
        .shutdown_runtime_and_drain(ShutdownKind::UserExit, Some("exit"))
        .await;

    let st = runner.status();
    assert!(!st.running);
    assert_eq!(st.last_shutdown_kind, ShutdownKind::UserExit);
    assert_eq!(st.lifecycle_state, RuntimeLifecycleState::StoppedClean);

    let count_after_stop = req_count.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(req_count.load(Ordering::SeqCst), count_after_stop);

    hold.notify_waiters();
    srv.abort();
}

#[tokio::test]
async fn triple_stop_is_idempotent_with_no_side_effects() {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let bridge = open_bridge(&data_dir, &tmp.path().join("ws"), None);
    bridge.automation_runner().set_client_open(true);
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

    let (st_start, v_start) = http_json(
        &base,
        Method::POST,
        "/v1/automation/start",
        Some(json!({ "tick_interval_ms": 50 })),
    )
    .await;
    assert_eq!(st_start, StatusCode::OK, "start: {v_start}");

    let (s1, v1) = http_json(&base, Method::POST, "/v1/automation/stop", None).await;
    assert_eq!(s1, StatusCode::OK, "stop 1: {v1}");
    assert_eq!(v1["stopped"], true);
    assert_eq!(v1["idempotent_noop"], false);
    assert_eq!(v1["owner_mismatch"], false);
    assert_eq!(extract_stop_count(&v1), 1);

    let lifecycle_path = data_dir.join("automation_lifecycle.json");
    let bytes_1 = fs::read(&lifecycle_path).expect("read automation_lifecycle.json");

    for attempt in 2..=3 {
        let (st, val) = http_json(&base, Method::POST, "/v1/automation/stop", None).await;
        assert_eq!(st, StatusCode::OK, "stop {attempt}: {val}");
        assert_eq!(val["stopped"], false);
        assert_eq!(val["idempotent_noop"], true);
        assert_eq!(val["owner_mismatch"], false);
        assert_eq!(extract_stop_count(&val), 1);
        let bytes_n = fs::read(&lifecycle_path).expect("re-read automation_lifecycle.json");
        assert_eq!(bytes_n, bytes_1, "file bytes changed on stop {attempt}");
    }

    server.shutdown();
}

#[tokio::test]
async fn owner_and_project_isolation_never_kills_foreign_tasks() {
    let tmp = tempdir().expect("tempdir");
    let (url, _req_count, srv) = spawn_mock_server(None).await;
    let bridge = open_bridge(&tmp.path().join("data"), &tmp.path().join("ws"), Some(&url));
    let runner = bridge.automation_runner();
    runner.set_client_open(true);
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
        .start(Arc::downgrade(&bridge), Duration::from_secs(60))
        .expect("start runner");
    wait_for_ticks(&bridge, 1, Duration::from_secs(3)).await;

    let owner = runner.owner();
    let own_client = owner.client_id;
    let own_project = owner.project_id;

    let foreign_sched = bridge
        .schedules()
        .create(
            one_shot_schedule(
                "foreign-sched",
                Some("other-client".to_string()),
                Some(own_project.clone()),
            ),
            now_ms(),
        )
        .expect("create foreign schedule");
    let foreign_goal = bridge
        .goals()
        .create(
            sample_goal(
                "foreign-goal",
                Some(own_client.clone()),
                Some("proj_other".to_string()),
            ),
            now_ms(),
        )
        .expect("create foreign goal");
    bridge
        .goals()
        .resume(&foreign_goal.id, now_ms())
        .expect("resume foreign goal");
    let owned_sched = bridge
        .schedules()
        .create(
            one_shot_schedule("owned-sched", Some(own_client), Some(own_project)),
            now_ms(),
        )
        .expect("create owned schedule");

    let (stop_st, stop_val) = http_json(
        &base,
        Method::POST,
        "/v1/automation/stop",
        Some(json!({ "owner_id": "other-client" })),
    )
    .await;
    assert_eq!(stop_st, StatusCode::OK, "foreign stop: {stop_val}");
    assert_eq!(stop_val["owner_mismatch"], true);
    assert_eq!(stop_val["stopped"], false);
    assert!(runner.is_running());

    runner
        .tick_once(&bridge, now_ms())
        .await
        .expect("tick_once");

    let scheds = bridge.schedules().list();
    let f_rec = scheds
        .iter()
        .find(|s| s.id == foreign_sched.id)
        .expect("foreign sched");
    let o_rec = scheds
        .iter()
        .find(|s| s.id == owned_sched.id)
        .expect("owned sched");
    let g_rec = bridge
        .goals()
        .list()
        .into_iter()
        .find(|g| g.id == foreign_goal.id)
        .expect("foreign goal");
    assert_eq!(f_rec.run_count, 0);
    assert_eq!(g_rec.iteration, 0);
    assert_eq!(o_rec.run_count, 1);

    bridge
        .shutdown_runtime_and_drain(ShutdownKind::UserExit, Some("done"))
        .await;
    server.shutdown();
    srv.abort();
}

#[tokio::test]
async fn restart_waits_for_user_resume_and_distinguishes_clean_stop_vs_crash() {
    // Clean shutdown path: bridge1 -> shutdown_runtime_and_drain(UserExit) -> drop -> reopen bridge2.
    let clean_tmp = tempdir().expect("clean_tmp");
    let clean_data = clean_tmp.path().join("data");
    let clean_ws = clean_tmp.path().join("ws");
    {
        let bridge1 = open_bridge(&clean_data, &clean_ws, None);
        bridge1.automation_runner().set_client_open(true);
        bridge1
            .automation_runner()
            .start(Arc::downgrade(&bridge1), Duration::from_secs(60))
            .expect("start bridge1");
        bridge1
            .shutdown_runtime_and_drain(ShutdownKind::UserExit, Some("clean exit"))
            .await;
    }

    let bridge2 = open_bridge(&clean_data, &clean_ws, None);
    let r2 = bridge2.automation_runner();
    let st2 = r2.status();
    assert_eq!(st2.lifecycle_state, RuntimeLifecycleState::AwaitingRecovery);
    assert_eq!(st2.last_shutdown_kind, ShutdownKind::UserExit);
    assert!(!st2.recovered_from_crash);
    assert!(st2.requires_user_resume);

    r2.set_client_open(true);
    assert!(
        r2.start(Arc::downgrade(&bridge2), Duration::from_secs(60))
            .is_err()
    );
    r2.resume(Arc::downgrade(&bridge2), Duration::from_secs(60), None)
        .expect("resume bridge2");
    assert_eq!(r2.status().active_loop_count, 1);
    bridge2
        .shutdown_runtime_and_drain(ShutdownKind::ExplicitStop, Some("clean done"))
        .await;

    // Crash path: bridge3 create+resume goal -> start -> drop WITHOUT shutdown -> reopen bridge4.
    let crash_tmp = tempdir().expect("crash_tmp");
    let crash_data = crash_tmp.path().join("data");
    let crash_ws = crash_tmp.path().join("ws");
    let goal_id = {
        let bridge3 = open_bridge(&crash_data, &crash_ws, None);
        let goal = bridge3
            .goals()
            .create(sample_goal("crash-goal", None, None), now_ms())
            .expect("create crash goal");
        bridge3
            .goals()
            .resume(&goal.id, now_ms())
            .expect("resume crash goal");
        bridge3.automation_runner().set_client_open(true);
        bridge3
            .automation_runner()
            .start(Arc::downgrade(&bridge3), Duration::from_secs(60))
            .expect("start bridge3");
        goal.id
    };

    let bridge4 = open_bridge(&crash_data, &crash_ws, None);
    let r4 = bridge4.automation_runner();
    let st4 = r4.status();
    assert_eq!(st4.lifecycle_state, RuntimeLifecycleState::AwaitingRecovery);
    assert_eq!(st4.last_shutdown_kind, ShutdownKind::Crash);
    assert!(st4.recovered_from_crash);
    assert!(st4.requires_user_resume);
    let persisted: PersistedLifecycleRecord = serde_json::from_slice(
        &fs::read(crash_data.join("automation_lifecycle.json")).expect("read lifecycle json"),
    )
    .expect("parse lifecycle json");
    assert!(persisted.previous_instance_id.is_some());

    let recovered_goal = bridge4
        .goals()
        .list()
        .into_iter()
        .find(|g| g.id == goal_id)
        .expect("recovered goal present");
    assert_eq!(recovered_goal.status, GoalStatus::Paused);

    r4.set_client_open(true);
    assert!(
        r4.start(Arc::downgrade(&bridge4), Duration::from_secs(60))
            .is_err()
    );
    r4.resume(Arc::downgrade(&bridge4), Duration::from_secs(60), None)
        .expect("resume bridge4");
    assert_eq!(r4.status().active_loop_count, 1);
    bridge4
        .shutdown_runtime_and_drain(ShutdownKind::ExplicitStop, Some("crash done"))
        .await;
}
