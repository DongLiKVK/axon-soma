#![forbid(unsafe_code)]

use std::sync::Arc;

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

#[tokio::test]
async fn schedules_http_lifecycle_and_validation() {
    let (_tmp, _bridge, server) = spawn_test_server().await;
    let base = server.base_url();

    let (st, val) = http_json(&base, Method::GET, "/v1/schedules", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(val["ok"], true);
    assert_eq!(val["schedules"].as_array().map(Vec::len), Some(0));

    let (bad_st, _) = http_json(
        &base,
        Method::POST,
        "/v1/schedules",
        Some(json!({
            "name": "forbidden",
            "prompt": "do work",
            "cron_expr": "*/5 * * * *",
            "permission_mode": "bypass_all"
        })),
    )
    .await;
    assert_eq!(bad_st, StatusCode::BAD_REQUEST);

    let (bad_cron, _) = http_json(
        &base,
        Method::POST,
        "/v1/schedules",
        Some(json!({
            "name": "bad cron",
            "prompt": "do work",
            "cron_expr": "99 * * * *"
        })),
    )
    .await;
    assert_eq!(bad_cron, StatusCode::BAD_REQUEST);

    let (cr_st, cr_val) = http_json(
        &base,
        Method::POST,
        "/v1/schedules",
        Some(json!({
            "name": "Nightly Audit",
            "prompt": "Check repo health",
            "cron_expr": "*/15 * * * *",
            "max_runs": 2
        })),
    )
    .await;
    assert_eq!(cr_st, StatusCode::CREATED, "create failed: {cr_val}");
    let id = cr_val["schedule"]["id"].as_str().expect("id").to_string();
    assert_eq!(cr_val["schedule"]["permission_mode"], "safe_auto");
    assert_eq!(cr_val["schedule"]["enabled"], true);

    let (tg_st, tg_val) = http_json(
        &base,
        Method::POST,
        &format!("/v1/schedules/{id}/toggle"),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(tg_st, StatusCode::OK);
    assert_eq!(tg_val["schedule"]["enabled"], false);
    assert!(tg_val["schedule"]["next_run_ms"].is_null());

    let (tg2_st, tg2_val) = http_json(
        &base,
        Method::POST,
        &format!("/v1/schedules/{id}/toggle"),
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(tg2_st, StatusCode::OK);
    assert_eq!(tg2_val["schedule"]["enabled"], true);

    let (r1_st, r1_val) = http_json(
        &base,
        Method::POST,
        &format!("/v1/schedules/{id}/run"),
        None,
    )
    .await;
    assert_eq!(r1_st, StatusCode::OK);
    assert_eq!(r1_val["schedule"]["run_count"], 1);
    assert_eq!(r1_val["schedule"]["enabled"], true);

    let (r2_st, r2_val) = http_json(
        &base,
        Method::POST,
        &format!("/v1/schedules/{id}/run"),
        None,
    )
    .await;
    assert_eq!(r2_st, StatusCode::OK);
    assert_eq!(r2_val["schedule"]["run_count"], 2);
    assert_eq!(r2_val["schedule"]["enabled"], false);

    let (del_st, del_val) =
        http_json(&base, Method::DELETE, &format!("/v1/schedules/{id}"), None).await;
    assert_eq!(del_st, StatusCode::OK);
    assert_eq!(del_val["deleted_id"], id);

    let (nf_st, _) = http_json(&base, Method::DELETE, &format!("/v1/schedules/{id}"), None).await;
    assert_eq!(nf_st, StatusCode::NOT_FOUND);

    server.shutdown();
}

#[tokio::test]
async fn goals_http_lifecycle_and_validation() {
    let (_tmp, _bridge, server) = spawn_test_server().await;
    let base = server.base_url();

    let (st, val) = http_json(&base, Method::GET, "/v1/goals", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(val["ok"], true);
    assert_eq!(val["goals"].as_array().map(Vec::len), Some(0));

    let (bad_st, _) = http_json(
        &base,
        Method::POST,
        "/v1/goals",
        Some(json!({
            "title": "Unsafe",
            "objective": "Bypass",
            "permission_mode": "bypass"
        })),
    )
    .await;
    assert_eq!(bad_st, StatusCode::BAD_REQUEST);

    let (cr_st, cr_val) = http_json(
        &base,
        Method::POST,
        "/v1/goals",
        Some(json!({
            "title": "Stabilize W3",
            "objective": "All tests pass",
            "verify_command": "cargo test",
            "max_iterations": 5,
            "max_consecutive_failures": 2,
            "budget_cap_tokens": 50000
        })),
    )
    .await;
    assert_eq!(cr_st, StatusCode::CREATED, "create failed: {cr_val}");
    let id = cr_val["goal"]["id"].as_str().expect("id").to_string();
    assert_eq!(cr_val["goal"]["cost_tier"], "free_pool");
    assert_eq!(cr_val["goal"]["status"], "pending");

    let (res_st, res_val) =
        http_json(&base, Method::POST, &format!("/v1/goals/{id}/resume"), None).await;
    assert_eq!(res_st, StatusCode::OK);
    assert_eq!(res_val["goal"]["status"], "running");

    let (p_st, p_val) =
        http_json(&base, Method::POST, &format!("/v1/goals/{id}/pause"), None).await;
    assert_eq!(p_st, StatusCode::OK);
    assert_eq!(p_val["goal"]["status"], "paused");

    let (stop_st, stop_val) = http_json(
        &base,
        Method::POST,
        &format!("/v1/goals/{id}/stop"),
        Some(json!({ "reason": "manual halt" })),
    )
    .await;
    assert_eq!(stop_st, StatusCode::OK);
    assert_eq!(stop_val["goal"]["status"], "halted");
    assert_eq!(stop_val["goal"]["halt_reason"], "manual halt");

    let (nf_st, _) = http_json(&base, Method::POST, "/v1/goals/missing-id/pause", None).await;
    assert_eq!(nf_st, StatusCode::NOT_FOUND);

    server.shutdown();
}

#[test]
fn cron_parsing_and_next_run() {
    use soma_core::CronSchedule;
    assert_eq!(
        CronSchedule::parse("* * * * *")
            .unwrap()
            .next_after(0)
            .unwrap(),
        60_000
    );
    assert_eq!(
        CronSchedule::parse("*/5 * * * *")
            .unwrap()
            .next_after(60_000)
            .unwrap(),
        300_000
    );
    let work = CronSchedule::parse("0 9-17 * * 1-5").unwrap();
    assert_eq!(work.next_after(0).unwrap(), 9 * 3_600_000);
    assert_eq!(
        work.next_after((86_400 + 17 * 3_600) * 1_000).unwrap(),
        (4 * 86_400 + 9 * 3_600) * 1_000
    );
    assert_eq!(
        CronSchedule::parse("15,45 8 * * 7")
            .unwrap()
            .next_after(0)
            .unwrap(),
        (3 * 86_400 + 8 * 3_600 + 900) * 1_000
    );
    for bad in ["* * *", "60 * * * *", "*/0 * * * *", "5-2 * * * *"] {
        assert!(CronSchedule::parse(bad).is_err(), "expected err for {bad}");
    }
}

#[test]
fn one_shot_max_runs_bypass_and_persistence() {
    use soma_core::{CreateScheduleRequest, ScheduleStore};
    let tmp = tempdir().unwrap();
    let store = ScheduleStore::open(tmp.path().to_path_buf()).unwrap();
    let mk =
        |name: &str, cron: Option<&str>, at: Option<u64>, max: Option<u32>, mode: Option<&str>| {
            CreateScheduleRequest {
                name: name.into(),
                prompt: "p".into(),
                session_id: None,
                cron_expr: cron.map(Into::into),
                run_at_ms: at,
                enabled: None,
                max_runs: max,
                permission_mode: mode.map(Into::into),
                owner_id: None,
                project_id: None,
            }
        };
    assert!(
        store
            .create(
                mk("b", Some("* * * * *"), None, None, Some("bypass_all")),
                0
            )
            .is_err()
    );
    assert!(
        store
            .create(mk("b", None, Some(1_000), None, Some("bypass")), 0)
            .is_err()
    );
    let once = store
        .create(mk("o", None, Some(1_000), None, None), 0)
        .unwrap();
    assert_eq!(once.permission_mode, "safe_auto");
    assert_eq!(store.due_jobs(10_000).len(), 1);
    let ran = store.trigger_run(&once.id, 10_000).unwrap();
    assert!(!ran.enabled && ran.next_run_ms.is_none() && ran.run_count == 1);
    let cap = store
        .create(mk("c", Some("*/5 * * * *"), None, Some(2), None), 0)
        .unwrap();
    assert!(store.trigger_run(&cap.id, 50_000_000).unwrap().enabled);
    let r2 = store.trigger_run(&cap.id, 51_000_000).unwrap();
    assert!(!r2.enabled && r2.next_run_ms.is_none() && r2.run_count == 2);
    assert!(store.toggle(&cap.id, true, 52_000_000).is_err());
    assert_eq!(
        ScheduleStore::open(tmp.path().to_path_buf())
            .unwrap()
            .list()
            .len(),
        2
    );
}

#[test]
fn goal_lifecycle_circuit_breakers_and_persistence() {
    use soma_core::{CreateGoalRequest, GoalLoopStore, GoalStatus};
    let sample_req = |max_iter: u32, max_fail: u32, budget: Option<u64>| CreateGoalRequest {
        title: "Ship W3".into(),
        objective: "Keep tests green".into(),
        verify_command: Some("cargo test".into()),
        session_id: None,
        max_iterations: Some(max_iter),
        max_consecutive_failures: Some(max_fail),
        budget_cap_tokens: budget,
        permission_mode: None,
        owner_id: None,
        project_id: None,
    };
    let tmp = tempdir().expect("tempdir");
    let store = GoalLoopStore::open(tmp.path().to_path_buf()).expect("open");
    let mut bypass_req = sample_req(5, 2, None);
    bypass_req.permission_mode = Some("bypass_all".into());
    assert!(store.create(bypass_req, 1).is_err());
    let g1 = store
        .create(sample_req(10, 2, None), 100)
        .expect("create g1");
    assert_eq!(g1.cost_tier, "free_pool");
    assert_eq!(g1.permission_mode, "safe_auto");
    assert_eq!(
        store.resume(&g1.id, 110).expect("resume").status,
        GoalStatus::Running
    );
    assert_eq!(
        store.pause(&g1.id, 120).expect("pause").status,
        GoalStatus::Paused
    );
    assert_eq!(
        store
            .record_iteration(&g1.id, false, 10, "err1", 130)
            .expect("f1")
            .consecutive_failures,
        1
    );
    let ok = store
        .record_iteration(&g1.id, true, 10, "ok", 140)
        .expect("ok");
    assert_eq!(ok.consecutive_failures, 0);
    assert_eq!(ok.status, GoalStatus::Verifying);
    let _ = store
        .record_iteration(&g1.id, false, 10, "err2", 150)
        .expect("f2");
    let halted = store
        .record_iteration(&g1.id, false, 10, "err3", 160)
        .expect("f3");
    assert_eq!(halted.status, GoalStatus::Halted);
    assert!(
        halted
            .halt_reason
            .unwrap_or_default()
            .contains("max_consecutive_failures")
    );
    let g2 = store
        .create(sample_req(2, 5, Some(500)), 200)
        .expect("create g2");
    let _ = store
        .record_iteration(&g2.id, true, 500, "cap", 210)
        .expect("cap");
    assert_eq!(
        store
            .list()
            .iter()
            .find(|r| r.id == g2.id)
            .expect("g2")
            .status,
        GoalStatus::Halted
    );
    let g3 = store
        .create(sample_req(1, 5, None), 300)
        .expect("create g3");
    assert_eq!(
        store
            .record_iteration(&g3.id, true, 10, "limit", 310)
            .expect("iter")
            .status,
        GoalStatus::Halted
    );
    let g4 = store
        .create(sample_req(5, 5, None), 400)
        .expect("create g4");
    assert_eq!(
        store
            .complete(&g4.id, "verified", 410)
            .expect("complete")
            .status,
        GoalStatus::Completed
    );
    assert_eq!(
        GoalLoopStore::open(tmp.path().to_path_buf())
            .expect("reopen")
            .list()
            .len(),
        4
    );
}
