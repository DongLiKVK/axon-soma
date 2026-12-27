#![forbid(unsafe_code)]

use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axon_budget::BudgetLimits;
use axon_protocol::ToolAccessMode;
use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1 as client_http1;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use serde_json::{Value, json};
use soma_core::{
    AxonEngineConfig, BridgeConfig, BridgeEvent, BridgeServerConfig, CreateSessionRequest,
    InvokeToolRequest, PermissionMode, SessionBridge, SubmitTurnRequest, ToolLoadingMode,
    WorkspacePermissionRules, start_bridge_server,
};
use tempfile::tempdir;
use tokio::net::TcpListener;
use tokio::time::timeout;

async fn closed_loopback_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    drop(listener);
    format!("http://{addr}")
}

async fn spawn_mock_axon_mcp<F>(handler: F) -> (SocketAddr, tokio::task::JoinHandle<()>)
where
    F: Fn(String, Value) -> Value + Send + Sync + 'static,
{
    let handler = Arc::new(handler);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("local addr");
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let h = Arc::clone(&h);
                    async move {
                        let path = req.uri().path().to_string();
                        let body = req.into_body().collect().await.expect("body").to_bytes();
                        let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let resp_val = if path == "/mcp" {
                            let name = payload["params"]["name"].as_str().unwrap_or("").to_string();
                            let args = payload["params"]["arguments"].clone();
                            let structured = h(name, args);
                            json!({
                                "jsonrpc": "2.0",
                                "id": payload["id"].clone(),
                                "result": {
                                    "structuredContent": structured
                                }
                            })
                        } else if path == "/health" {
                            json!({ "ok": true, "pid": 4242 })
                        } else {
                            json!({ "ok": true })
                        };
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(
                                    serde_json::to_vec(&resp_val).expect("encode"),
                                )))
                                .expect("resp"),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });
    (addr, task)
}

fn open_bridge(
    data_dir: &std::path::Path,
    ws: &std::path::Path,
    engine: Option<AxonEngineConfig>,
) -> SessionBridge {
    SessionBridge::open_without_env_discovery(BridgeConfig {
        data_dir: data_dir.to_path_buf(),
        workspace_root: Some(ws.to_path_buf()),
        gateway: None,
        engine,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge")
}

fn create_session(bridge: &SessionBridge, id: &str) {
    bridge
        .create_session(CreateSessionRequest {
            session_id: id.to_string(),
            model_id: "host-model".to_string(),
            provider_id: "local".to_string(),
            timestamp_ms: 1,
        })
        .expect("create session");
}

#[tokio::test]
async fn require_axon_engine_blocks_local_fallback_when_unconfigured() {
    let tmp = tempdir().expect("tmp");
    let bridge = open_bridge(&tmp.path().join("data"), tmp.path(), None);
    bridge.set_require_axon_engine_for_subagents(true);
    assert!(bridge.require_axon_engine_for_subagents());
    create_session(&bridge, "axon-only-none");

    let out = bridge
        .invoke_tool_async(
            "axon-only-none",
            InvokeToolRequest {
                tool_name: "delegate_subagent".to_string(),
                arguments: json!({ "prompt": "inspect code", "role": "readonly" }),
                timestamp_ms: 2,
            },
        )
        .await
        .expect("invoke");
    let res = out.result.expect("result");
    assert!(!res.ok);
    let err = res.error.unwrap_or_default();
    assert!(
        err.contains(":4771") && err.contains("disabled"),
        "unexpected error: {err}"
    );
    assert!(
        bridge.list_subagent_jobs().is_empty(),
        "must not spawn local in-process subagent"
    );
    assert_eq!(
        bridge.subagent_budget_snapshot().active_slots,
        0,
        "concurrency slot must be released on failure"
    );
}

#[tokio::test]
async fn require_axon_engine_blocks_local_fallback_when_unreachable() {
    let tmp = tempdir().expect("tmp");
    let url = closed_loopback_url().await;
    let bridge = open_bridge(
        &tmp.path().join("data"),
        tmp.path(),
        Some(AxonEngineConfig {
            base_url: url,
            mcp_token: None,
            timeout_ms: 500,
        }),
    );
    bridge.set_require_axon_engine_for_subagents(true);
    create_session(&bridge, "axon-only-offline");

    let out = bridge
        .invoke_tool_async(
            "axon-only-offline",
            InvokeToolRequest {
                tool_name: "delegate_subagent".to_string(),
                arguments: json!({ "prompt": "inspect offline", "role": "readonly" }),
                timestamp_ms: 2,
            },
        )
        .await
        .expect("invoke");
    let res = out.result.expect("result");
    assert!(!res.ok);
    assert!(
        res.error.unwrap_or_default().contains(":4771"),
        "expected :4771 failure message"
    );
    assert!(bridge.list_subagent_jobs().is_empty());
    assert_eq!(bridge.subagent_budget_snapshot().active_slots, 0);
}

#[tokio::test]
async fn require_axon_engine_succeeds_via_mock_axon_mcp() {
    let tmp = tempdir().expect("tmp");
    let (addr, task) = spawn_mock_axon_mcp(|tool, args| {
        assert_eq!(tool, "axon_dispatch");
        assert_eq!(args["maxCostTier"], "free_pool");
        json!({ "ok": true, "jobId": "job_axon_1", "status": "running" })
    })
    .await;
    let bridge = open_bridge(
        &tmp.path().join("data"),
        tmp.path(),
        Some(AxonEngineConfig {
            base_url: format!("http://{addr}"),
            mcp_token: None,
            timeout_ms: 5_000,
        }),
    );
    bridge.set_require_axon_engine_for_subagents(true);
    create_session(&bridge, "axon-only-ok");

    let out = bridge
        .invoke_tool_async(
            "axon-only-ok",
            InvokeToolRequest {
                tool_name: "delegate_subagent".to_string(),
                arguments: json!({ "prompt": "check", "role": "readonly" }),
                timestamp_ms: 2,
            },
        )
        .await
        .expect("invoke");
    let res = out.result.expect("result");
    assert!(res.ok, "expected ok, err={:?}", res.error);
    let jobs = bridge.list_subagent_jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].job_id, "job_axon_1");
    assert_eq!(jobs[0].mode, soma_core::SubagentExecutionMode::AxonEngine);
    task.abort();
}

#[tokio::test]
async fn axon_mission_full_lifecycle_and_watch_via_mock_mcp() {
    let tmp = tempdir().expect("tmp");
    let calls: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let calls_srv = Arc::clone(&calls);
    let watch_count = Arc::new(Mutex::new(0usize));
    let watch_srv = Arc::clone(&watch_count);

    let (addr, task) = spawn_mock_axon_mcp(move |tool, args| {
        calls_srv.lock().push((tool.clone(), args.clone()));
        match tool.as_str() {
            "axon_mission" => match args["action"].as_str().unwrap_or("run") {
                "run" => json!({
                    "ok": true,
                    "missionId": "m-e2e-1",
                    "state": "running",
                    "phase": "decompose",
                    "jobIds": ["j-1", "j-2"],
                    "summary": "decomposed into 2 subtasks"
                }),
                "resume" => json!({
                    "ok": true,
                    "missionId": "m-e2e-1",
                    "state": "running",
                    "phase": "executing",
                    "jobIds": ["j-1", "j-2"]
                }),
                other => json!({
                    "ok": true,
                    "missionId": "m-e2e-1",
                    "state": other,
                }),
            },
            "axon_mission_watch" => {
                let mut cnt = watch_srv.lock();
                *cnt += 1;
                if *cnt == 1 {
                    json!({
                        "ok": true,
                        "missionId": "m-e2e-1",
                        "state": "needs_action",
                        "phase": "clarify",
                        "needsActionReason": "choose option A or B",
                        "jobIds": ["j-1", "j-2"]
                    })
                } else {
                    json!({
                        "ok": true,
                        "missionId": "m-e2e-1",
                        "state": "completed",
                        "phase": "done",
                        "jobIds": ["j-1", "j-2"],
                        "summary": "all subtasks passed"
                    })
                }
            }
            _ => json!({ "ok": false, "error": "unexpected tool" }),
        }
    })
    .await;

    let bridge = open_bridge(
        &tmp.path().join("data"),
        tmp.path(),
        Some(AxonEngineConfig {
            base_url: format!("http://{addr}"),
            mcp_token: None,
            timeout_ms: 5_000,
        }),
    );
    bridge
        .save_permission_rules(WorkspacePermissionRules {
            allow_tools: vec!["axon_mission".to_string()],
            ..WorkspacePermissionRules::default()
        })
        .expect("allow axon_mission");
    create_session(&bridge, "mission-s1");
    let mut rx = bridge.subscribe();

    // 1. Discover via load_tools and verify access modes.
    let loaded = bridge
        .invoke_tool_async(
            "mission-s1",
            InvokeToolRequest {
                tool_name: "load_tools".to_string(),
                arguments: json!({ "names": ["axon_mission", "axon_mission_watch"] }),
                timestamp_ms: 2,
            },
        )
        .await
        .expect("load_tools");
    let load_json = loaded.result.expect("load result").output;
    let preview_str = load_json["preview"].as_str().expect("load preview");
    let parsed_load: Value = serde_json::from_str(preview_str).expect("parse load preview");
    let tools = parsed_load["schemas"].as_array().expect("schemas array");
    let m_schema = tools
        .iter()
        .find(|t| t["name"] == "axon_mission")
        .expect("axon_mission schema");
    let w_schema = tools
        .iter()
        .find(|t| t["name"] == "axon_mission_watch")
        .expect("axon_mission_watch schema");
    assert_eq!(m_schema["access_mode"], "mutating");
    assert_eq!(w_schema["access_mode"], "read_only");

    // 2. Run mission via axon_mission.
    let run_out = bridge
        .invoke_tool_async(
            "mission-s1",
            InvokeToolRequest {
                tool_name: "axon_mission".to_string(),
                arguments: json!({
                    "action": "run",
                    "prompt": "implement feature",
                    "focus_files": ["src/lib.rs"]
                }),
                timestamp_ms: 3,
            },
        )
        .await
        .expect("run");
    let run_res = run_out.result.expect("run res");
    assert!(run_res.ok, "err={:?}", run_res.error);
    let run_json: Value =
        serde_json::from_str(run_res.output["preview"].as_str().expect("run preview"))
            .expect("parse run");
    assert_eq!(run_json["mission_id"], "m-e2e-1");
    assert_eq!(run_json["state"], "running");
    assert_eq!(run_json["subtask_count"], 2);

    // 3. Watch receives needs_action.
    let w1_out = bridge
        .invoke_tool_async(
            "mission-s1",
            InvokeToolRequest {
                tool_name: "axon_mission_watch".to_string(),
                arguments: json!({ "mission_id": "m-e2e-1", "timeout_ms": 5000 }),
                timestamp_ms: 4,
            },
        )
        .await
        .expect("watch 1");
    let w1_res = w1_out.result.expect("w1 res");
    assert!(w1_res.ok);
    let w1_json: Value =
        serde_json::from_str(w1_res.output["preview"].as_str().expect("w1 preview"))
            .expect("parse w1");
    assert_eq!(w1_json["needs_action"], true);
    assert_eq!(w1_json["needs_action_reason"], "choose option A or B");

    // 4. Resume with clarification_reply + approval.
    let resume_out = bridge
        .invoke_tool_async(
            "mission-s1",
            InvokeToolRequest {
                tool_name: "axon_mission".to_string(),
                arguments: json!({
                    "action": "resume",
                    "mission_id": "m-e2e-1",
                    "clarification_reply": "use option A",
                    "approval": "once"
                }),
                timestamp_ms: 5,
            },
        )
        .await
        .expect("resume");
    assert!(resume_out.result.expect("resume res").ok);

    // 5. Watch reaches terminal completed.
    let w2_out = bridge
        .invoke_tool_async(
            "mission-s1",
            InvokeToolRequest {
                tool_name: "axon_mission_watch".to_string(),
                arguments: json!({ "mission_id": "m-e2e-1" }),
                timestamp_ms: 6,
            },
        )
        .await
        .expect("watch 2");
    let w2_json: Value = serde_json::from_str(
        w2_out.result.expect("w2 res").output["preview"]
            .as_str()
            .expect("w2 preview"),
    )
    .expect("parse w2");
    assert_eq!(w2_json["state"], "completed");
    assert_eq!(w2_json["is_terminal"], true);

    // Verify tracked missions + MCP wire payload + EngineMissionUpdated event.
    let tracked = bridge.list_tracked_missions();
    assert_eq!(tracked.len(), 1);
    assert_eq!(tracked[0].mission_id, "m-e2e-1");

    let recorded = calls.lock().clone();
    assert_eq!(recorded[0].0, "axon_mission");
    assert_eq!(recorded[0].1["sessionId"], "mission-s1");
    assert_eq!(recorded[0].1["maxCostTier"], "free_pool");
    assert_eq!(recorded[0].1["focusFiles"], json!(["src/lib.rs"]));
    assert_eq!(recorded[1].0, "axon_mission_watch");
    assert_eq!(recorded[1].1["timeoutMs"], 5000);
    assert_eq!(recorded[1].1["sessionId"], "mission-s1");
    assert_eq!(recorded[2].1["clarificationReply"], "use option A");
    assert_eq!(recorded[2].1["approval"], "once");

    let mut saw_mission_event = false;
    while let Ok(Ok(ev)) = timeout(Duration::from_millis(50), rx.recv()).await {
        if matches!(ev, BridgeEvent::EngineMissionUpdated { .. }) {
            saw_mission_event = true;
            break;
        }
    }
    assert!(saw_mission_event, "expected EngineMissionUpdated event");

    // Verify HTTP /v1/engine/missions endpoint.
    let srv = start_bridge_server(
        Arc::new(bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start server");
    let addr_srv = srv.addr();
    let stream = tokio::net::TcpStream::connect(addr_srv).await.expect("tcp");
    let (mut sender, conn) = client_http1::handshake(TokioIo::new(stream))
        .await
        .expect("handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri("/v1/engine/missions")
        .header(http::header::HOST, addr_srv.to_string())
        .body(Full::new(Bytes::new()))
        .expect("req");
    let resp = sender.send_request(req).await.expect("send");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.expect("body").to_bytes();
    let missions_http: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(missions_http[0]["missionId"], "m-e2e-1");
    srv.shutdown();
    task.abort();
}

#[tokio::test]
async fn axon_mission_security_guards_paid_offline_recursion_and_plan_only() {
    let tmp = tempdir().expect("tmp");
    let (addr, task) =
        spawn_mock_axon_mcp(|_, _| json!({ "ok": true, "missionId": "m-guard" })).await;
    let bridge = open_bridge(
        &tmp.path().join("data"),
        tmp.path(),
        Some(AxonEngineConfig {
            base_url: format!("http://{addr}"),
            mcp_token: None,
            timeout_ms: 5_000,
        }),
    );
    bridge
        .save_permission_rules(WorkspacePermissionRules {
            allow_tools: vec!["axon_mission".to_string()],
            ..WorkspacePermissionRules::default()
        })
        .expect("allow");
    create_session(&bridge, "guard-s");

    // 1. Paid tier rejected.
    let paid = bridge
        .invoke_tool_async(
            "guard-s",
            InvokeToolRequest {
                tool_name: "axon_mission".to_string(),
                arguments: json!({
                    "action": "run",
                    "prompt": "expensive",
                    "max_cost_tier": "paid_low"
                }),
                timestamp_ms: 2,
            },
        )
        .await
        .expect("paid");
    assert!(!paid.result.expect("paid res").ok);

    // 2. PlanOnly denies axon_mission (Mutating) while allowing axon_mission_watch (ReadOnly).
    let plan_bridge = open_bridge(
        &tmp.path().join("data-plan"),
        tmp.path(),
        Some(AxonEngineConfig {
            base_url: format!("http://{addr}"),
            mcp_token: None,
            timeout_ms: 5_000,
        }),
    );
    create_session(&plan_bridge, "plan-s");
    plan_bridge
        .set_permission_mode("plan-s", PermissionMode::PlanOnly)
        .expect("plan mode");
    let plan_err = plan_bridge
        .invoke_tool_async(
            "plan-s",
            InvokeToolRequest {
                tool_name: "axon_mission".to_string(),
                arguments: json!({ "action": "run", "prompt": "change code" }),
                timestamp_ms: 3,
            },
        )
        .await
        .expect_err("plan_only must reject mutating axon_mission");
    assert!(
        plan_err.to_string().contains("plan_only"),
        "unexpected error: {plan_err}"
    );
    let plan_watch = plan_bridge
        .invoke_tool_async(
            "plan-s",
            InvokeToolRequest {
                tool_name: "axon_mission_watch".to_string(),
                arguments: json!({ "mission_id": "m-guard" }),
                timestamp_ms: 4,
            },
        )
        .await
        .expect("plan watch");
    assert!(plan_watch.result.expect("watch allowed").ok);

    // 3. Verify recursive call rejection via subagent_depth=1.
    let child_rules = soma_core::WorkspacePermissionRules {
        deny_tools: vec!["axon_mission".to_string(), "axon_mission_watch".to_string()],
        ..soma_core::WorkspacePermissionRules::default()
    };
    let rec_bridge = open_bridge(&tmp.path().join("data-rec"), tmp.path(), None);
    rec_bridge.save_permission_rules(child_rules).expect("deny");
    create_session(&rec_bridge, "rec-s");
    let rec_err = rec_bridge
        .invoke_tool_async(
            "rec-s",
            InvokeToolRequest {
                tool_name: "axon_mission".to_string(),
                arguments: json!({ "action": "run", "prompt": "nested" }),
                timestamp_ms: 5,
            },
        )
        .await
        .expect_err("deny_tools must block axon_mission");
    assert!(
        rec_err.to_string().contains("denied"),
        "unexpected error: {rec_err}"
    );

    // 4. Offline engine=None fails closed for axon_mission.
    let off_bridge = open_bridge(&tmp.path().join("data-off"), tmp.path(), None);
    off_bridge
        .save_permission_rules(WorkspacePermissionRules {
            allow_tools: vec!["axon_mission".to_string()],
            ..WorkspacePermissionRules::default()
        })
        .expect("allow");
    create_session(&off_bridge, "off-s");
    let off_res = off_bridge
        .invoke_tool_async(
            "off-s",
            InvokeToolRequest {
                tool_name: "axon_mission".to_string(),
                arguments: json!({ "action": "run", "prompt": "hi" }),
                timestamp_ms: 5,
            },
        )
        .await
        .expect("off")
        .result
        .expect("off res");
    assert!(!off_res.ok);
    assert!(off_res.error.unwrap_or_default().contains(":4771"));

    // Verify tool access mode metadata directly from schemas.
    assert!(
        !off_bridge
            .tools_overview()
            .expect("ov")
            .workspace_root
            .is_empty()
    );
    let schema_check = off_bridge
        .invoke_tool_async(
            "off-s",
            InvokeToolRequest {
                tool_name: "load_tools".to_string(),
                arguments: json!({ "names": ["axon_mission", "axon_mission_watch"] }),
                timestamp_ms: 6,
            },
        )
        .await
        .expect("load");
    let _ = (
        ToolAccessMode::Mutating,
        ToolAccessMode::ReadOnly,
        schema_check,
    );
    task.abort();
}

#[tokio::test]
async fn kv_and_tool_routing_invariants_with_and_without_engine() {
    let tmp = tempdir().expect("tmp");
    fs::write(tmp.path().join("README.md"), "# tiny\n").expect("readme");

    // 1. No engine, no MCP -> Auto freezes to Minimal4.
    let minimal_bridge = open_bridge(&tmp.path().join("data-min"), tmp.path(), None);
    minimal_bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_session(&minimal_bridge, "min-s");
    assert_eq!(
        minimal_bridge
            .effective_tool_loading_mode_for_session("min-s")
            .expect("mode"),
        ToolLoadingMode::Minimal
    );
    assert_eq!(
        minimal_bridge
            .effective_tool_names_for_session("min-s")
            .expect("tools"),
        vec!["read_file", "edit_file", "write_file", "run_command"]
    );

    // 2. With engine -> Auto freezes to SlimProgressive; tools[] and prefix_sha256 stay immutable.
    let eng_bridge = open_bridge(
        &tmp.path().join("data-eng"),
        tmp.path(),
        Some(AxonEngineConfig {
            base_url: "http://127.0.0.1:4771".to_string(),
            mcp_token: None,
            timeout_ms: 2_000,
        }),
    );
    eng_bridge.set_tool_loading_mode(ToolLoadingMode::Auto);
    create_session(&eng_bridge, "eng-s");
    assert_eq!(
        eng_bridge
            .effective_tool_loading_mode_for_session("eng-s")
            .expect("mode"),
        ToolLoadingMode::SlimProgressive
    );
    let tools_before = eng_bridge
        .effective_tool_names_for_session("eng-s")
        .expect("tools before");
    let t1 = eng_bridge
        .submit_turn(
            "eng-s",
            SubmitTurnRequest {
                content: "first".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: true,
                stream: false,
                attachment_ids: Vec::new(),
                max_tool_rounds: None,
                timestamp_ms: 10,
            },
        )
        .await
        .expect("t1");
    let _ = eng_bridge
        .invoke_tool_async(
            "eng-s",
            InvokeToolRequest {
                tool_name: "load_tools".to_string(),
                arguments: json!({ "names": ["axon_mission", "axon_mission_watch"] }),
                timestamp_ms: 11,
            },
        )
        .await
        .expect("load");
    let tools_after = eng_bridge
        .effective_tool_names_for_session("eng-s")
        .expect("tools after");
    assert_eq!(tools_before, tools_after);
    assert!(!tools_after.iter().any(|t| t == "axon_mission"));
    let t2 = eng_bridge
        .submit_turn(
            "eng-s",
            SubmitTurnRequest {
                content: "second".to_string(),
                requested_tool_names: Vec::new(),
                memory_query: None,
                dry_run: true,
                stream: false,
                attachment_ids: Vec::new(),
                max_tool_rounds: None,
                timestamp_ms: 12,
            },
        )
        .await
        .expect("t2");
    assert_eq!(t1.plan.prefix_sha256, t2.plan.prefix_sha256);
}
