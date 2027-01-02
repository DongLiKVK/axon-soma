#![forbid(unsafe_code)]
#![cfg(feature = "embedded-bridge")]

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use axon_budget::BudgetLimits;
use http::header::{CONTENT_TYPE, HOST};
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{BridgeConfig, BridgeServerConfig, SessionBridge, start_bridge_server};
use soma_desktop::assets::JS_ASSET_PATHS;
use soma_desktop::{
    DesktopBackend, DesktopServerConfig, DesktopServerHandle, DryRunTuiSpawner, TOKEN_HEADER_NAME,
    start_desktop_server,
};
use tempfile::TempDir;
use tokio::net::TcpStream;
use url::Url;

fn write_test_registry(tmp: &TempDir) {
    let dir = tmp.path().join("synoe_master");
    std::fs::create_dir_all(&dir).expect("create synoe_master dir");
    let registry = json!({
        "owner_id": "desktop-route-e2e-owner",
        "authorized_projects": {
            "Soma": {
                "repo_root": tmp.path(),
                "baseline_commit": "7a45cb47102e6dbf7bbaf7f2dfc35e0d7cec1287",
                "allowed_context_ids": ["soma_default"],
                "allowed_write_ids": [],
                "has_return_channel": false
            }
        }
    });
    std::fs::write(
        dir.join("trusted_registry.json"),
        serde_json::to_vec_pretty(&registry).expect("serialize test registry"),
    )
    .expect("write trusted_registry.json");
}

fn open_temp_bridge(tmp: &TempDir) -> Arc<SessionBridge> {
    write_test_registry(tmp);
    SessionBridge::open_without_env_discovery(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: None,
        budget_limits: BudgetLimits::default(),
    })
    .expect("open temp bridge")
    .into_shared()
}

async fn start_embedded_server(tmp: &TempDir) -> DesktopServerHandle {
    let bridge = open_temp_bridge(tmp);
    start_desktop_server(
        DesktopBackend::Embedded(bridge),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start desktop server")
}

async fn send_http(
    addr: SocketAddr,
    token: Option<&str>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Bytes) {
    let stream = TcpStream::connect(addr).await.expect("connect server");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io).await.expect("http1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, addr.to_string());
    if let Some(tok) = token {
        builder = builder.header(TOKEN_HEADER_NAME, tok);
    }

    let payload = match body {
        Some(v) => {
            builder = builder.header(CONTENT_TYPE, "application/json");
            Bytes::from(serde_json::to_vec(&v).expect("serialize request json"))
        }
        None => Bytes::new(),
    };

    let req = builder.body(Full::new(payload)).expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();
    (status, headers, bytes)
}

fn assert_no_banned_state_text(label: &str, text: &str) {
    let lower = text.to_ascii_lowercase();
    assert!(
        !lower.contains("merged"),
        "{label} must not emit or contain merged state"
    );
    assert!(
        !text.contains("已合入"),
        "{label} must not emit or contain 已合入 state"
    );
}

fn assert_no_forbidden_dom_or_cdn(label: &str, text: &str) {
    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
    ] {
        assert!(
            !text.contains(forbidden),
            "{label} must not contain {forbidden}"
        );
    }
    let lower = text.to_ascii_lowercase();
    for scheme in ["http://", "https://"] {
        assert!(
            !lower.contains(scheme),
            "{label} must not contain external URL scheme {scheme}"
        );
    }
}

fn line_count(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .expect("read file")
        .lines()
        .count()
}

#[test]
fn static_ui_master_checks_and_line_limits() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let master_js_path = manifest_dir.join("ui/panel_synoe_master.js");
    let api_js_path = manifest_dir.join("ui/api.js");
    let index_html_path = manifest_dir.join("ui/index.html");
    let assets_rs_path = manifest_dir.join("src/assets.rs");
    let css_path = manifest_dir.join("ui/styles/08-synoe-phase1.css");

    assert!(
        line_count(&master_js_path) <= 550,
        "panel_synoe_master.js > 550L"
    );
    assert!(line_count(&api_js_path) <= 600, "api.js > 600L");
    assert!(line_count(&assets_rs_path) <= 400, "assets.rs > 400L");

    let master_js = std::fs::read_to_string(&master_js_path).expect("read panel_synoe_master.js");
    assert_no_forbidden_dom_or_cdn("panel_synoe_master.js", &master_js);
    assert_no_banned_state_text("panel_synoe_master.js", &master_js);
    for required in [
        "下次打开补读",
        "拉取外部收件",
        "刷新主控",
        "预览计划",
        "受控提交",
        "补读事件",
        "预验收",
        "撤权",
        "禁止自动合入",
        "reopen_readonly",
        "open_questions",
        "decision_packet",
        "buildPlanPreviewPayload",
        "buildSubmitAndDispatchPayload",
        "buildPreacceptPayload",
        "realtime_notifications_supported",
        "不支持实时通知/离线推送",
        "inbox_cursors",
        "quarantined_inbox_count",
        "review_stage",
        "已收件",
        "待补证",
        "已核查",
        "待独验",
        "有独立凭据",
        "待核实",
        "evidence_gaps",
        "review_ref",
    ] {
        assert!(
            master_js.contains(required),
            "panel_synoe_master.js missing required marker: {required}"
        );
    }
    assert!(
        !master_js.contains("{ binding: b }"),
        "panel_synoe_master.js must not send obsolete {{ binding: b }} payload"
    );

    let api_js = std::fs::read_to_string(&api_js_path).expect("read api.js");
    assert_no_forbidden_dom_or_cdn("api.js", &api_js);
    for helper in [
        "getSynoeMasterStatus",
        "listSynoeMasterRuns",
        "intakeSynoeMasterGoal",
        "getSynoeMasterRun",
        "previewSynoeMasterPlan",
        "submitSynoeMasterRun",
        "pollSynoeMasterRun",
        "preacceptSynoeMasterRun",
        "recordSynoeMasterVerdict",
        "revokeSynoeMasterRun",
        "pollSynoeMasterInbox",
        "listSynoeMasterNotifications",
        "confirmSynoeMasterRecovery",
        "getSynoeMasterEvents",
    ] {
        assert!(api_js.contains(helper), "api.js missing {helper}");
    }

    let css = std::fs::read_to_string(&css_path).expect("read 08-synoe-phase1.css");
    assert_no_forbidden_dom_or_cdn("08-synoe-phase1.css", &css);

    let html = std::fs::read_to_string(&index_html_path).expect("read index.html");
    let phase1_tag = "<script src=\"/panel_synoe_phase1.js\"></script>";
    let master_tag = "<script src=\"/panel_synoe_master.js\"></script>";
    let phase1_pos = html.find(phase1_tag).expect("phase1 script tag");
    let master_pos = html.find(master_tag).expect("master script tag");
    assert!(
        master_pos > phase1_pos,
        "panel_synoe_master.js must load right after panel_synoe_phase1.js"
    );
    assert!(
        JS_ASSET_PATHS.contains(&"/panel_synoe_master.js"),
        "JS_ASSET_PATHS must register /panel_synoe_master.js"
    );
}

#[tokio::test]
async fn embedded_mode_serves_master_asset_and_routes() {
    let tmp = TempDir::new().expect("tempdir");
    let server = start_embedded_server(&tmp).await;
    let addr = server.addr();
    let token = server.auth_token();

    // Asset check
    let (st, headers, js_bytes) = send_http(
        addr,
        Some(token),
        Method::GET,
        "/panel_synoe_master.js",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("javascript"), "unexpected JS ct: {ct}");
    let js_text = String::from_utf8_lossy(&js_bytes);
    assert_no_forbidden_dom_or_cdn("/panel_synoe_master.js", &js_text);
    assert_no_banned_state_text("/panel_synoe_master.js", &js_text);

    // Auth required without token
    let (unauth_st, _, _) =
        send_http(addr, None, Method::GET, "/v1/synoe/master/status", None).await;
    assert_eq!(unauth_st, StatusCode::UNAUTHORIZED);

    // GET /v1/synoe/master/status
    let (st, _, status_bytes) = send_http(
        addr,
        Some(token),
        Method::GET,
        "/v1/synoe/master/status",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let status_text = String::from_utf8_lossy(&status_bytes);
    assert_no_banned_state_text("GET /v1/synoe/master/status", &status_text);
    let status_json: Value = serde_json::from_slice(&status_bytes).expect("status json");
    assert_eq!(status_json["delivery_mode"], "catch_up_on_open");
    assert_eq!(status_json["offline_push_supported"], false);

    // GET /v1/synoe/master/runs
    let (st, _, runs_bytes) = send_http(
        addr,
        Some(token),
        Method::GET,
        "/v1/synoe/master/runs",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_no_banned_state_text(
        "GET /v1/synoe/master/runs",
        &String::from_utf8_lossy(&runs_bytes),
    );

    // POST /v1/synoe/master/runs/intake
    let intake_body = json!({
        "project": "Soma",
        "goal_id": "goal-route-01",
        "run_id": "run_route_e2e_01",
        "baseline_commit": "7a45cb47102e6dbf7bbaf7f2dfc35e0d7cec1287",
        "source": "synoe_live",
        "goal_summary": "desktop route e2e intake",
        "acceptance_criteria": ["routes respond with strict four-column state"],
        "budget": {
            "max_total_tokens": 50000,
            "max_cost_micros": 100000,
            "max_remediations": 2,
            "expires_at_sec": 2_000_000_000u64,
            "free_pool_only": true,
            "unknown_cost_present": false,
            "spent_tokens": 0,
            "spent_cost_micros": 0,
            "reserved_tokens": 0,
            "unknown_items": []
        },
        "worktree_isolated": true
    });
    let (st, _, intake_bytes) = send_http(
        addr,
        Some(token),
        Method::POST,
        "/v1/synoe/master/runs/intake",
        Some(intake_body),
    )
    .await;
    assert!(
        st == StatusCode::OK || st == StatusCode::CREATED,
        "unexpected intake status {st}: {}",
        String::from_utf8_lossy(&intake_bytes)
    );
    let intake_text = String::from_utf8_lossy(&intake_bytes);
    assert_no_banned_state_text("POST /v1/synoe/master/runs/intake", &intake_text);
    let intake_json: Value = serde_json::from_slice(&intake_bytes).expect("intake json");
    let run_id = intake_json["run"]["binding"]["run_id"]
        .as_str()
        .or_else(|| intake_json["binding"]["run_id"].as_str())
        .or_else(|| intake_json["run_id"].as_str())
        .unwrap_or("run_missing");

    // Unauthorized project must fail closed with 403
    let unauth_proj = json!({
        "project": "UnauthProject",
        "goal_id": "goal-unauth-01",
        "run_id": "run_unauth_e2e_01",
        "baseline_commit": "7a45cb47102e6dbf7bbaf7f2dfc35e0d7cec1287",
        "source": "synoe_live",
        "goal_summary": "should be rejected",
        "acceptance_criteria": [],
        "budget": {
            "max_total_tokens": 1000,
            "max_cost_micros": 1000,
            "max_remediations": 2,
            "expires_at_sec": 2_000_000_000u64,
            "free_pool_only": true,
            "unknown_cost_present": false,
            "spent_tokens": 0,
            "spent_cost_micros": 0,
            "reserved_tokens": 0,
            "unknown_items": []
        },
        "worktree_isolated": true
    });
    let (st_unauth, _, _) = send_http(
        addr,
        Some(token),
        Method::POST,
        "/v1/synoe/master/runs/intake",
        Some(unauth_proj),
    )
    .await;
    assert_eq!(st_unauth, StatusCode::FORBIDDEN);

    // GET /v1/synoe/master/notifications
    let (st, _, notif_bytes) = send_http(
        addr,
        Some(token),
        Method::GET,
        "/v1/synoe/master/notifications",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_no_banned_state_text(
        "GET /v1/synoe/master/notifications",
        &String::from_utf8_lossy(&notif_bytes),
    );

    // POST /v1/synoe/master/recovery/confirm
    let (st, _, rec_bytes) = send_http(
        addr,
        Some(token),
        Method::POST,
        "/v1/synoe/master/recovery/confirm",
        Some(json!({ "confirmed_by": "desktop-route-e2e" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_no_banned_state_text(
        "POST /v1/synoe/master/recovery/confirm",
        &String::from_utf8_lossy(&rec_bytes),
    );

    // Action routes with exact UI payload schemas must reach engine logic (never 400 schema error)
    let preview_body = json!({
        "source_ref": "ui_source",
        "scope_ref": "soma_default",
        "budget_ref": "budget_default",
        "pool_ref": "free_pool",
        "cohort_ref": "cohort_default",
        "model_lock": null,
        "query": "desktop route e2e intake",
        "submit_preview": {
            "mode": "preview",
            "project": "Soma",
            "goal_id": "goal-route-01",
            "idempotency_key": "run_route_e2e_01-att_01-e1",
            "goal": "desktop route e2e intake",
            "acceptance_criteria": ["routes respond with strict four-column state"],
            "context_ids": ["soma_default"],
            "write_ids": [],
            "max_total_tokens": 50000,
            "expected_head": "7a45cb47102e6dbf7bbaf7f2dfc35e0d7cec1287"
        }
    });
    let submit_body = json!({
        "submit_commit": {
            "mode": "commit",
            "project": "Soma",
            "goal_id": "goal-route-01",
            "idempotency_key": "run_route_e2e_01-att_01-e1",
            "goal": "desktop route e2e intake",
            "acceptance_criteria": ["routes respond with strict four-column state"],
            "context_ids": ["soma_default"],
            "write_ids": [],
            "max_total_tokens": 50000,
            "expected_head": "7a45cb47102e6dbf7bbaf7f2dfc35e0d7cec1287"
        },
        "policy_ref": "policy_default",
        "axon_phase_intent": {
            "mode": "plan",
            "goal": "desktop route e2e intake",
            "acceptanceCriteria": ["routes respond with strict four-column state"],
            "contextFiles": [],
            "writableFiles": [],
            "maxCostTier": "free_pool",
            "isolation": "worktree",
            "hardBudget": { "maxTotalTokens": 50000 },
            "stopConditions": ["budget_exhausted", "revoked"],
            "forbidRecursion": true
        },
        "estimated_tokens": 0
    });
    let preaccept_body = json!({
        "manifest_ref": "manifest_ref_default",
        "criteria_ref": "criteria_ref_default",
        "evidence_refs": ["evidence_ref_default"],
        "previous_findings_ref": null,
        "plan_ref": "plan_ref_default",
        "findings_ref": "findings_ref_default",
        "history_ref": null,
        "scope_ref": "soma_default",
        "budget_ref": "budget_ref_default"
    });
    for (suffix, payload) in [
        ("plan-preview", preview_body),
        ("submit", submit_body),
        ("preaccept", preaccept_body),
    ] {
        let uri = format!("/v1/synoe/master/runs/{run_id}/{suffix}");
        let (st_act, _, body_act) =
            send_http(addr, Some(token), Method::POST, &uri, Some(payload)).await;
        assert_ne!(
            st_act,
            StatusCode::BAD_REQUEST,
            "{uri} rejected UI payload as 400 schema error: {}",
            String::from_utf8_lossy(&body_act)
        );
        assert_no_banned_state_text(&uri, &String::from_utf8_lossy(&body_act));
    }

    // GET /v1/synoe/master/events
    let events_uri = format!("/v1/synoe/master/events?run_id={run_id}&since_seq=0");
    let (st, ev_headers, ev_bytes) =
        send_http(addr, Some(token), Method::GET, &events_uri, None).await;
    assert_eq!(st, StatusCode::OK);
    let ev_ct = ev_headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        ev_ct.contains("application/json"),
        "events must be JSON: {ev_ct}"
    );
    assert_no_banned_state_text(
        "GET /v1/synoe/master/events",
        &String::from_utf8_lossy(&ev_bytes),
    );

    server.shutdown();
}

#[tokio::test]
async fn attached_proxy_mode_enforces_auth_and_forwards_master_routes() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let upstream = start_bridge_server(
        bridge,
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start upstream bridge");

    let upstream_url = Url::parse(&upstream.base_url()).expect("parse upstream url");
    let desktop = start_desktop_server(
        DesktopBackend::Attached {
            bridge_url: upstream_url,
        },
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start attached desktop");
    let addr = desktop.addr();
    let token = desktop.auth_token();

    // Missing token -> 401
    let (st, _, _) = send_http(addr, None, Method::GET, "/v1/synoe/master/status", None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Create a run via attached proxy first so /events?run_id=... returns 200
    let proxy_intake = json!({
        "project": "Soma",
        "goal_id": "goal-proxy-01",
        "run_id": "run_proxy_e2e_01",
        "baseline_commit": "7a45cb47102e6dbf7bbaf7f2dfc35e0d7cec1287",
        "source": "synoe_live",
        "goal_summary": "attached proxy intake",
        "acceptance_criteria": ["proxy preserves json and enforces auth"],
        "budget": {
            "max_total_tokens": 10000,
            "max_cost_micros": 20000,
            "max_remediations": 2,
            "expires_at_sec": 2_000_000_000u64,
            "free_pool_only": true,
            "unknown_cost_present": false,
            "spent_tokens": 0,
            "spent_cost_micros": 0,
            "reserved_tokens": 0,
            "unknown_items": []
        },
        "worktree_isolated": true
    });
    let (st, _, intake_body) = send_http(
        addr,
        Some(token),
        Method::POST,
        "/v1/synoe/master/runs/intake",
        Some(proxy_intake),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "attached proxy intake failed: {}",
        String::from_utf8_lossy(&intake_body)
    );
    assert_no_banned_state_text(
        "attached POST /v1/synoe/master/runs/intake",
        &String::from_utf8_lossy(&intake_body),
    );

    // With valid token -> forwarded to upstream bridge
    for path in [
        "/v1/synoe/master/status",
        "/v1/synoe/master/runs",
        "/v1/synoe/master/notifications",
        "/v1/synoe/master/events?run_id=run_proxy_e2e_01&since_seq=0",
    ] {
        let (st, _, body) = send_http(addr, Some(token), Method::GET, path, None).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "attached proxy failed for {path}: {}",
            String::from_utf8_lossy(&body)
        );
        assert_no_banned_state_text(path, &String::from_utf8_lossy(&body));
    }

    desktop.shutdown();
    upstream.shutdown();
}
