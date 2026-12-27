#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use http::header::CONTENT_TYPE;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{
    BridgeConfig, BridgeServerConfig, BridgeServerHandle, SessionBridge, start_bridge_server,
};
use tempfile::{TempDir, tempdir};

async fn spawn_test_server() -> (TempDir, Arc<SessionBridge>, BridgeServerHandle) {
    let tmp = tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let ws_dir = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws_dir).expect("create workspace");
    let bridge = Arc::new(
        SessionBridge::open_without_env_discovery(BridgeConfig {
            data_dir,
            workspace_root: Some(ws_dir),
            gateway: None,
            engine: None,
            budget_limits: BudgetLimits::default(),
        })
        .expect("open bridge"),
    );
    let handle = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start bridge server");
    (tmp, bridge, handle)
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
    let stream = tokio::net::TcpStream::connect((host, port))
        .await
        .expect("connect");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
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
        .expect("build req");
    let resp = sender.send_request(req).await.expect("send");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[tokio::test]
async fn automation_runner_executes_due_schedule_and_halts_goal_at_max_iterations() {
    let (_tmp, _bridge, server) = spawn_test_server().await;
    let base = server.base_url();

    let (init_st, init_val) = http_json(&base, Method::GET, "/v1/automation/status", None).await;
    assert_eq!(init_st, StatusCode::OK);
    assert_eq!(init_val["ok"], true);
    assert_eq!(init_val["runner"]["running"], false);

    // Create a due one-shot schedule.
    let (sch_st, sch_val) = http_json(
        &base,
        Method::POST,
        "/v1/schedules",
        Some(json!({
            "name": "Due One-Shot",
            "prompt": "Run quick status summary",
            "run_at_ms": now_ms().saturating_sub(1_000)
        })),
    )
    .await;
    assert_eq!(sch_st, StatusCode::CREATED, "create schedule: {sch_val}");
    let sched_id = sch_val["schedule"]["id"].as_str().expect("sched id");

    // Create and resume a goal loop capped at 2 iterations.
    let (goal_st, goal_val) = http_json(
        &base,
        Method::POST,
        "/v1/goals",
        Some(json!({
            "title": "Bounded Loop",
            "objective": "Iterate until max_iterations halts",
            "max_iterations": 2,
            "max_consecutive_failures": 3
        })),
    )
    .await;
    assert_eq!(goal_st, StatusCode::CREATED, "create goal: {goal_val}");
    let goal_id = goal_val["goal"]["id"].as_str().expect("goal id");

    let (res_st, res_val) = http_json(
        &base,
        Method::POST,
        &format!("/v1/goals/{goal_id}/resume"),
        None,
    )
    .await;
    assert_eq!(res_st, StatusCode::OK, "resume goal: {res_val}");
    assert_eq!(res_val["goal"]["status"], "running");

    // Start background runner with 40ms tick interval.
    let (start_st, start_val) = http_json(
        &base,
        Method::POST,
        "/v1/automation/start",
        Some(json!({ "tick_interval_ms": 40 })),
    )
    .await;
    assert_eq!(start_st, StatusCode::OK, "start runner: {start_val}");
    assert_eq!(start_val["runner"]["running"], true);
    assert_eq!(start_val["runner"]["tick_interval_ms"], 40);

    // Poll until both the schedule and both goal iterations have executed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let final_runner = loop {
        let (st, val) = http_json(&base, Method::GET, "/v1/automation/status", None).await;
        assert_eq!(st, StatusCode::OK);
        let sched_exec = val["runner"]["schedules_executed"].as_u64().unwrap_or(0);
        let goal_exec = val["runner"]["goal_iterations_executed"]
            .as_u64()
            .unwrap_or(0);
        let runner = val["runner"].clone();
        if sched_exec >= 1 && goal_exec >= 2 {
            break runner;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for automation runner: {runner}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    assert!(final_runner["total_ticks"].as_u64().unwrap_or(0) >= 2);
    assert!(final_runner["last_tick_ms"].as_u64().is_some());
    assert!(
        final_runner["last_error"].is_null(),
        "unexpected runner error: {final_runner}"
    );

    // Verify one-shot schedule ran once and auto-disabled.
    let (ls_st, ls_val) = http_json(&base, Method::GET, "/v1/schedules", None).await;
    assert_eq!(ls_st, StatusCode::OK);
    let sched = ls_val["schedules"]
        .as_array()
        .expect("schedules array")
        .iter()
        .find(|s| s["id"].as_str() == Some(sched_id))
        .expect("schedule present");
    assert_eq!(sched["run_count"], 1);
    assert_eq!(sched["enabled"], false);

    // Verify goal loop auto-halted at max_iterations.
    let (lg_st, lg_val) = http_json(&base, Method::GET, "/v1/goals", None).await;
    assert_eq!(lg_st, StatusCode::OK);
    let goal = lg_val["goals"]
        .as_array()
        .expect("goals array")
        .iter()
        .find(|g| g["id"].as_str() == Some(goal_id))
        .expect("goal present");
    assert_eq!(goal["status"], "halted");
    assert_eq!(goal["iteration"], 2);
    assert!(
        goal["halt_reason"]
            .as_str()
            .is_some_and(|r| r.contains("max_iterations")),
        "unexpected halt_reason: {goal}"
    );

    // Stop runner cleanly.
    let (stop_st, stop_val) = http_json(&base, Method::POST, "/v1/automation/stop", None).await;
    assert_eq!(stop_st, StatusCode::OK);
    assert_eq!(stop_val["ok"], true);
    assert_eq!(stop_val["runner"]["running"], false);

    server.shutdown();
}

#[tokio::test]
async fn automation_runner_clamps_tick_interval_and_defaults_safe() {
    let (_tmp, _bridge, server) = spawn_test_server().await;
    let base = server.base_url();

    let (st, val) = http_json(
        &base,
        Method::POST,
        "/v1/automation/start",
        Some(json!({ "tick_interval_ms": 1 })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(val["runner"]["running"], true);
    assert_eq!(val["runner"]["tick_interval_ms"], 25);

    let (stop_st, stop_val) = http_json(&base, Method::POST, "/v1/automation/stop", None).await;
    assert_eq!(stop_st, StatusCode::OK);
    assert_eq!(stop_val["runner"]["running"], false);

    // Default start with empty body uses 5000ms.
    let (def_st, def_val) = http_json(&base, Method::POST, "/v1/automation/start", None).await;
    assert_eq!(def_st, StatusCode::OK);
    assert_eq!(def_val["runner"]["running"], true);
    assert_eq!(def_val["runner"]["tick_interval_ms"], 5_000);

    let _ = http_json(&base, Method::POST, "/v1/automation/stop", None).await;
    server.shutdown();
}
