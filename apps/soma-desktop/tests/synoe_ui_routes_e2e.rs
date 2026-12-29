#![forbid(unsafe_code)]
#![cfg(feature = "embedded-bridge")]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axon_budget::BudgetLimits;
use http::header::{CONTENT_TYPE, HOST};
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::{BridgeConfig, SessionBridge};
use soma_desktop::{
    DesktopBackend, DesktopServerConfig, DesktopServerHandle, DryRunTuiSpawner, TOKEN_HEADER_NAME,
    start_desktop_server,
};
use tempfile::TempDir;
use tokio::net::TcpStream;

fn open_temp_bridge(tmp: &TempDir) -> Arc<SessionBridge> {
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
    token: &str,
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
        .header(HOST, addr.to_string())
        .header(TOKEN_HEADER_NAME, token);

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

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read ui dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn is_external_http_ref(url_rest: &str) -> bool {
    let host_part = url_rest
        .split(['/', '?', '#', '"', '\'', ')', ' ', '\t', '\r', '\n'])
        .next()
        .unwrap_or("");
    let host = host_part.split(':').next().unwrap_or("");
    !matches!(host, "" | "127.0.0.1" | "localhost" | "[::1]")
}

fn assert_no_external_asset_url(rel: &str, text: &str) {
    let lower = text.to_ascii_lowercase();
    for needle in ["src=\"http", "src='http", "href=\"http", "href='http"] {
        let mut cursor = 0;
        while let Some(pos) = lower[cursor..].find(needle) {
            let abs = cursor + pos;
            let after_attr = &lower[abs + needle.len() - 4..];
            if let Some(rest) = after_attr
                .strip_prefix("https://")
                .or_else(|| after_attr.strip_prefix("http://"))
            {
                assert!(
                    !is_external_http_ref(rest),
                    "external CDN/asset URL found in ui/{rel}: {rest}"
                );
            }
            cursor = abs + needle.len();
        }
    }
    let mut cursor = 0;
    while let Some(pos) = lower[cursor..].find("url(") {
        let abs = cursor + pos;
        let inner = lower[abs + 4..]
            .trim_start()
            .trim_start_matches(['"', '\'']);
        if let Some(rest) = inner
            .strip_prefix("https://")
            .or_else(|| inner.strip_prefix("http://"))
        {
            assert!(
                !is_external_http_ref(rest),
                "external CSS url() found in ui/{rel}: {rest}"
            );
        }
        cursor = abs + 4;
    }
}

fn assert_no_fabricated_merged(value: &Value, path: &str) {
    match value {
        Value::String(s) => {
            let lower = s.to_ascii_lowercase();
            assert!(
                lower != "merged" && !s.contains("已合入"),
                "fabricated merged status emitted at {path}: {s}"
            );
        }
        Value::Array(arr) => {
            for (idx, item) in arr.iter().enumerate() {
                assert_no_fabricated_merged(item, &format!("{path}[{idx}]"));
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                assert_no_fabricated_merged(v, &format!("{path}.{k}"));
            }
        }
        _ => {}
    }
}

#[test]
fn ui_directory_has_zero_inner_html_and_zero_external_cdn_urls() {
    let ui_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let mut files = Vec::new();
    collect_files(&ui_dir, &mut files);
    files.sort();
    assert!(
        !files.is_empty(),
        "expected files under apps/soma-desktop/ui"
    );

    for path in files {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !matches!(ext, "html" | "js" | "css" | "svg" | "json") {
            continue;
        }
        let rel = path
            .strip_prefix(&ui_dir)
            .expect("relative ui path")
            .to_string_lossy()
            .replace('\\', "/");
        let text = std::fs::read_to_string(&path).expect("read ui text file");
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(
                !text.contains(forbidden),
                "ui/{rel} must not contain {forbidden}"
            );
        }
        assert_no_external_asset_url(&rel, &text);
    }
}

#[tokio::test]
async fn synoe_phase1_assets_and_live_routes_end_to_end() {
    let tmp = TempDir::new().expect("tempdir");
    let server = start_embedded_server(&tmp).await;
    let addr = server.addr();
    let token = server.auth_token();

    // 1. Static assets served with 200 and proper markers.
    let (st, _, html_bytes) = send_http(addr, token, Method::GET, "/", None).await;
    assert_eq!(st, StatusCode::OK);
    let html = String::from_utf8_lossy(&html_bytes);
    assert!(html.contains("/styles/08-synoe-phase1.css"));
    assert!(html.contains("/panel_synoe_phase1.js"));
    assert!(html.contains("synoe-phase1-mount"));
    assert!(html.contains("btn-synoe-phase1-toggle"));

    let (st, headers, js_bytes) =
        send_http(addr, token, Method::GET, "/panel_synoe_phase1.js", None).await;
    assert_eq!(st, StatusCode::OK);
    let js_ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(js_ct.contains("javascript"), "unexpected JS ct: {js_ct}");
    let js = String::from_utf8_lossy(&js_bytes);
    assert!(js.contains("Synoe"));
    assert!(js.contains("补丁预览"));
    assert!(js.contains("待交付"));
    assert!(js.contains("待验证（外部分流）"));
    assert!(js.contains("synoeState.overview.generation"));
    assert!(js.contains("row.status === \"已验证\""));
    assert!(!js.contains(".includes(\"external\")"));
    assert!(js.contains("getSynoeOverview"));
    assert!(js.contains("getSynoeEvents"));
    assert!(js.contains("controlSynoeTask"));
    assert!(js.contains("confirmSynoeRecovery"));
    assert!(js.contains("getSynoeAcceptance"));

    let (st, headers, css_bytes) = send_http(
        addr,
        token,
        Method::GET,
        "/styles/08-synoe-phase1.css",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let css_ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(css_ct.contains("text/css"), "unexpected CSS ct: {css_ct}");
    let css = String::from_utf8_lossy(&css_bytes);
    assert!(css.contains(".synoe-dialog"));
    assert!(css.contains(".synoe-stage-rail"));

    let (st, _, api_bytes) = send_http(addr, token, Method::GET, "/api.js", None).await;
    assert_eq!(st, StatusCode::OK);
    let api_js = String::from_utf8_lossy(&api_bytes);
    for helper in [
        "getSynoeOverview",
        "getSynoeEvents",
        "controlSynoeTask",
        "confirmSynoeRecovery",
        "getSynoeAcceptance",
    ] {
        assert!(api_js.contains(helper), "api.js missing helper {helper}");
    }

    // 2. GET /v1/synoe/overview
    let (st, _, overview_bytes) =
        send_http(addr, token, Method::GET, "/v1/synoe/overview", None).await;
    assert_eq!(st, StatusCode::OK);
    let overview: Value = serde_json::from_slice(&overview_bytes).expect("overview json");
    assert_eq!(overview["ok"], true);
    assert_eq!(overview["product"], "Synoe");
    assert_no_fabricated_merged(&overview, "overview");
    let tasks = overview["tasks"].as_array().expect("overview.tasks array");
    assert!(!tasks.is_empty(), "expected seeded DAG tasks");
    let target_task = tasks
        .iter()
        .find(|t| t["status"] == "running" || t["status"] == "pending")
        .unwrap_or(&tasks[0]);
    let task_id = target_task["task_id"].as_str().expect("task_id str");
    let initial_gen = target_task["generation"].as_u64().expect("generation u64");
    let seq_before = overview["latest_seq"].as_u64().unwrap_or(0);

    let unverified = overview["unverified_items"]
        .as_array()
        .expect("unverified_items array");
    assert!(
        unverified
            .iter()
            .any(|u| u.to_string().contains("外部分流") || u.to_string().contains("S02")),
        "expected S02/S03 external handoff items in unverified_items"
    );

    // 3. POST /v1/synoe/tasks/{id}/control: pause -> idempotent dup -> stale gen 409 -> stop -> resume
    let pause_path = format!("/v1/synoe/tasks/{task_id}/control");
    let pause_req = json!({
        "action": "pause",
        "command_id": "ui-e2e-pause-1",
        "generation": initial_gen
    });
    let (st, _, pause_bytes) = send_http(
        addr,
        token,
        Method::POST,
        &pause_path,
        Some(pause_req.clone()),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let pause_resp: Value = serde_json::from_slice(&pause_bytes).expect("pause json");
    assert_eq!(pause_resp["ok"], true);
    assert_eq!(pause_resp["idempotency"], "accepted");
    let after_pause_gen = pause_resp["generation"].as_u64().expect("gen after pause");
    assert!(after_pause_gen >= initial_gen);

    // Duplicate command_id returns duplicate_noop
    let (st, _, dup_bytes) =
        send_http(addr, token, Method::POST, &pause_path, Some(pause_req)).await;
    assert_eq!(st, StatusCode::OK);
    let dup_resp: Value = serde_json::from_slice(&dup_bytes).expect("dup json");
    assert_eq!(dup_resp["idempotency"], "duplicate_noop");

    // Stop confirms timestamp
    let stop_req = json!({
        "action": "stop",
        "command_id": "ui-e2e-stop-1",
        "generation": after_pause_gen
    });
    let (st, _, stop_bytes) =
        send_http(addr, token, Method::POST, &pause_path, Some(stop_req)).await;
    assert_eq!(st, StatusCode::OK);
    let stop_resp: Value = serde_json::from_slice(&stop_bytes).expect("stop json");
    assert_eq!(stop_resp["ok"], true);
    assert!(
        stop_resp["stop_confirmed_at_ms"].as_u64().is_some(),
        "stop response must include stop_confirmed_at_ms"
    );
    let after_stop_gen = stop_resp["generation"].as_u64().expect("gen after stop");

    // Stale generation is deterministically rejected
    if after_stop_gen > 1 {
        let stale_req = json!({
            "action": "resume",
            "command_id": "ui-e2e-stale-1",
            "generation": after_stop_gen - 1
        });
        let (st, _, _) = send_http(addr, token, Method::POST, &pause_path, Some(stale_req)).await;
        assert_eq!(st, StatusCode::CONFLICT);
    }

    // Resume from current generation succeeds
    let resume_req = json!({
        "action": "resume",
        "command_id": "ui-e2e-resume-1",
        "generation": after_stop_gen
    });
    let (st, _, resume_bytes) =
        send_http(addr, token, Method::POST, &pause_path, Some(resume_req)).await;
    assert_eq!(st, StatusCode::OK);
    let resume_resp: Value = serde_json::from_slice(&resume_bytes).expect("resume json");
    assert_eq!(resume_resp["ok"], true);
    let latest_global_gen = resume_resp["generation"]
        .as_u64()
        .expect("latest global gen");

    // Cross-task control on a sibling task succeeds when sending overview.generation.
    if let Some(sibling) = tasks
        .iter()
        .find(|t| t["task_id"].as_str() != Some(task_id))
    {
        let sib_id = sibling["task_id"].as_str().expect("sibling task_id");
        let sib_path = format!("/v1/synoe/tasks/{sib_id}/control");
        let sib_req = json!({
            "action": "stop",
            "command_id": "ui-e2e-sibling-stop-1",
            "generation": latest_global_gen
        });
        let (st, _, sib_bytes) =
            send_http(addr, token, Method::POST, &sib_path, Some(sib_req)).await;
        assert_eq!(
            st,
            StatusCode::OK,
            "sibling control using global overview.generation should succeed: {}",
            String::from_utf8_lossy(&sib_bytes)
        );
    }

    // 4. GET /v1/synoe/events?since_seq=N disconnect catch-up
    let events_path = format!("/v1/synoe/events?since_seq={seq_before}");
    let (st, _, events_bytes) = send_http(addr, token, Method::GET, &events_path, None).await;
    assert_eq!(st, StatusCode::OK);
    let events_resp: Value = serde_json::from_slice(&events_bytes).expect("events json");
    assert_eq!(events_resp["ok"], true);
    let events = events_resp["events"].as_array().expect("events array");
    assert!(
        !events.is_empty(),
        "expected catch-up events after task control actions"
    );
    for ev in events {
        let seq = ev["seq"].as_u64().expect("event seq u64");
        assert!(seq > seq_before, "catch-up must return seq > since_seq");
    }

    // 5. POST /v1/synoe/recovery/confirm
    let confirm_req = json!({
        "confirmed_by": "desktop-ui-e2e",
        "note": "verified on-disk hashes"
    });
    let (st, _, rec_bytes) = send_http(
        addr,
        token,
        Method::POST,
        "/v1/synoe/recovery/confirm",
        Some(confirm_req),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rec_resp: Value = serde_json::from_slice(&rec_bytes).expect("recovery json");
    assert_eq!(rec_resp["ok"], true);
    assert_eq!(rec_resp["recovery"]["needs_confirmation"], false);
    assert_eq!(rec_resp["recovery"]["auto_resumed"], false);
    assert_eq!(rec_resp["recovery"]["confirmed_by"], "desktop-ui-e2e");

    // 6. GET /v1/synoe/acceptance
    let (st, _, acc_bytes) =
        send_http(addr, token, Method::GET, "/v1/synoe/acceptance", None).await;
    assert_eq!(st, StatusCode::OK);
    let acceptance: Value = serde_json::from_slice(&acc_bytes).expect("acceptance json");
    assert_eq!(acceptance["ok"], true);
    assert_eq!(acceptance["product"], "Synoe");
    assert_no_fabricated_merged(&acceptance, "acceptance");
    assert!(acceptance["verifier_stats"]["tamper_rejections"].is_object());
    assert!(acceptance["patch_stages"].is_array());
    assert!(acceptance["acceptance_matrix"].is_array());

    server.shutdown();
}
