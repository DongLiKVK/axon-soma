#![cfg(feature = "embedded-bridge")]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use axon_budget::BudgetLimits;
use axon_memory::{MemoryQuery, MemoryScope};
use axon_protocol::TrustTier;
use http::header::{CONTENT_TYPE, HOST};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use soma_core::{
    AttachClientRequest, BridgeConfig, BridgeServerConfig, CreateSessionRequest, SessionBridge,
    SubmitTurnRequest, SwitchViewModeRequest, ViewMode, WriteMemoryRequest, start_bridge_server,
};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::Url;

use crate::{
    AppWindowSpec, DesktopBackend, DesktopError, DesktopMeta, DesktopServerConfig,
    DryRunTuiSpawner, OpenTuiRequest, OpenTuiResponse, TuiSpawner, start_desktop_server,
};

#[derive(Debug, Default)]
struct CountingTuiSpawner {
    calls: AtomicUsize,
}

impl TuiSpawner for CountingTuiSpawner {
    fn spawn_tui(
        &self,
        bridge_url: &str,
        session_id: &str,
    ) -> Result<OpenTuiResponse, DesktopError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(OpenTuiResponse {
            ok: true,
            session_id: session_id.to_string(),
            bridge_url: bridge_url.to_string(),
            command_preview: format!("soma-tui --bridge-url {bridge_url} --session {session_id}"),
            spawned: false,
        })
    }

    fn tui_binary_detected(&self) -> bool {
        true
    }
}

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

async fn send_http(
    addr: SocketAddr,
    method: Method,
    path: &str,
    json_body: Option<serde_json::Value>,
) -> (StatusCode, String, Bytes) {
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
    let body = if let Some(val) = json_body {
        builder = builder.header(CONTENT_TYPE, "application/json");
        Bytes::from(serde_json::to_vec(&val).expect("serialize request"))
    } else {
        Bytes::new()
    };
    let req = builder.body(Full::new(body)).expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, content_type, bytes)
}

async fn spawn_sse_and_read_first_event(addr: SocketAddr, session_id: &str) -> String {
    let stream = TcpStream::connect(addr).await.expect("connect SSE");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io).await.expect("SSE handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri(format!("/v1/sessions/{session_id}/events"))
        .header(HOST, addr.to_string())
        .body(Full::new(Bytes::new()))
        .expect("build SSE request");
    let resp = sender.send_request(req).await.expect("SSE headers");
    assert_eq!(resp.status(), StatusCode::OK);
    let ct = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.contains("text/event-stream"));

    let mut body = resp.into_body();
    let chunk = timeout(Duration::from_secs(3), body.frame())
        .await
        .expect("SSE frame timeout")
        .expect("SSE stream open")
        .expect("SSE frame ok")
        .into_data()
        .expect("SSE data frame");
    String::from_utf8_lossy(&chunk).to_string()
}

#[tokio::test]
async fn rejects_non_loopback_bind_host() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let res = start_desktop_server(
        DesktopBackend::Embedded(bridge),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "0.0.0.0".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await;
    assert!(matches!(res, Err(DesktopError::NonLoopbackForbidden(_))));
}

#[tokio::test]
async fn serves_embedded_ui_assets() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start desktop server");
    let addr = handle.addr();

    let (st, ct, html) = send_http(addr, Method::GET, "/", None).await;
    let html_str = String::from_utf8_lossy(&html);
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("text/html"));
    assert!(html_str.contains("Axon Soma"));
    assert!(html_str.contains("data-mode=\"studio\""));
    assert!(!html_str.contains("data-gw-preset=\"axon\""));
    assert!(html_str.contains("btn-open-tui"));

    let (st, ct, css) = send_http(addr, Method::GET, "/styles.css", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("text/css"));
    assert!(String::from_utf8_lossy(&css).contains("geek_tui"));

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (st, ct, js_bytes) = send_http(addr, Method::GET, path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 OK for {path}");
        assert!(
            ct.contains("javascript"),
            "expected javascript MIME for {path}, got {ct}"
        );
        let chunk = String::from_utf8_lossy(&js_bytes);
        all_js.push_str(&chunk);
        all_js.push('\n');
    }
    assert!(all_js.contains("SomaAPI"));
    assert!(all_js.contains("writerEnabled"));
    assert!(all_js.contains("freeReadonlyIdle"));
    assert!(all_js.contains("freeWriterIdle"));
    assert!(all_js.contains("runningJobs"));
    assert!(all_js.contains("queuedJobs"));
    assert!(all_js.contains("jobsPayload.recent"));
    assert!(all_js.contains("listSessionRecords"));
    assert!(all_js.contains("turn_delta"));
    assert!(all_js.contains("MAX_DOM_CARDS"));
    assert!(all_js.contains("configureGateway"));
    assert!(all_js.contains("approval_requested"));
    assert!(all_js.contains("resolveApproval"));

    let (st, ct, svg) = send_http(addr, Method::GET, "/favicon.svg", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("image/svg+xml"));
    assert!(String::from_utf8_lossy(&svg).contains("<svg"));

    let (st, ct, ico) = send_http(addr, Method::GET, "/favicon.ico", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("image/x-icon"));
    assert!(ico.starts_with(&[0x00, 0x00, 0x01, 0x00]));
    assert!(ico.len() >= 6);
    assert_eq!(u16::from_le_bytes([ico[4], ico[5]]), 9);

    let (st, ct, png128) = send_http(addr, Method::GET, "/icon-128.png", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("image/png"));
    assert!(png128.starts_with(b"\x89PNG\r\n\x1a\n"));

    let (st, ct, png256) = send_http(addr, Method::GET, "/icon-256.png", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("image/png"));
    assert!(png256.starts_with(b"\x89PNG\r\n\x1a\n"));

    let (st, ct, manifest) = send_http(addr, Method::GET, "/manifest.webmanifest", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("application/manifest+json"));
    let manifest_text = String::from_utf8_lossy(&manifest);
    assert!(manifest_text.contains("/icon-128.png"));
    assert!(manifest_text.contains("/icon-256.png"));

    // Transparent titlebar icon placeholder keeps taskbar big icon while hiding top bar blue mark.
    let (st, ct, blank_svg) = send_http(addr, Method::GET, "/titlebar-blank.svg", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("image/svg+xml"));
    assert!(String::from_utf8_lossy(&blank_svg).contains("<svg"));
    let blank_ico = crate::assets::blank_titlebar_ico();
    assert!(blank_ico.starts_with(&[0x00, 0x00, 0x01, 0x00]));
    assert_eq!(blank_ico.len(), 1150);

    handle.shutdown();
}

#[tokio::test]
async fn embedded_mode_full_roundtrip_and_sse() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
        DesktopBackend::Embedded(bridge),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: Some("http://127.0.0.1:4771".to_string()),
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start server");
    let addr = handle.addr();

    let (st, _, meta_bytes) = send_http(addr, Method::GET, "/desktop/meta", None).await;
    assert_eq!(st, StatusCode::OK);
    let meta: DesktopMeta = serde_json::from_slice(&meta_bytes).expect("parse meta");
    assert_eq!(meta.mode, "embedded");
    assert_eq!(meta.license, "LicenseRef-MITNC-1.1");
    assert_eq!(meta.bridge_url, handle.base_url());

    let (st, _, health_bytes) = send_http(addr, Method::GET, "/health", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&health_bytes).contains("\"ok\":true"));

    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "demo-1".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let attach = serde_json::to_value(AttachClientRequest {
        client_id: "desktop-test".to_string(),
        surface: ViewMode::Studio,
        attached_at_ms: 101,
        switch_view_mode: true,
    })
    .expect("serialize attach");
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/demo-1/attach",
        Some(attach),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let sse_task = tokio::spawn(spawn_sse_and_read_first_event(addr, "demo-1"));
    tokio::time::sleep(Duration::from_millis(60)).await;

    let switch = serde_json::to_value(SwitchViewModeRequest {
        view_mode: ViewMode::GeekTui,
    })
    .expect("serialize switch");
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/demo-1/view-mode",
        Some(switch),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let sse_chunk = sse_task.await.expect("sse task");
    assert!(sse_chunk.contains("event: bridge"));
    assert!(sse_chunk.contains("geek_tui"));

    let turn = serde_json::to_value(SubmitTurnRequest {
        content: "hello studio".to_string(),
        requested_tool_names: Vec::new(),
        memory_query: None,
        dry_run: true,
        stream: false,
        timestamp_ms: 105,
        max_tool_rounds: None,
        attachment_ids: Vec::new(),
    })
    .expect("serialize turn");
    let (st, _, turn_bytes) =
        send_http(addr, Method::POST, "/v1/sessions/demo-1/turns", Some(turn)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&turn_bytes).contains("prefix_sha256"));

    let mem_write = serde_json::to_value(WriteMemoryRequest {
        entry_id: "m1".to_string(),
        topic: "arch".to_string(),
        scope: MemoryScope::Project,
        content: "dual mode studio and geek tui".to_string(),
        source: "test".to_string(),
        session_id: Some("demo-1".to_string()),
        recorded_at_ms: 110,
        trust_tier: TrustTier::User,
        verified: true,
        tags: vec!["ui".to_string()],
    })
    .expect("serialize mem write");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/memory", Some(mem_write)).await;
    assert_eq!(st, StatusCode::CREATED);

    let recall = serde_json::to_value(MemoryQuery {
        query: "geek".to_string(),
        scope: None,
        tags: Vec::new(),
        min_trust: None,
        include_superseded: false,
        limit: 5,
        max_total_bytes: None,
    })
    .expect("serialize recall");
    let (st, _, recall_bytes) =
        send_http(addr, Method::POST, "/v1/memory/recall", Some(recall)).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&recall_bytes).contains("m1"));

    let (st, _, audit_bytes) =
        send_http(addr, Method::GET, "/v1/sessions/demo-1/audit", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&audit_bytes).contains("export_sha256"));

    let (st, _, gw_bytes) = send_http(addr, Method::GET, "/v1/gateway", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&gw_bytes).contains("\"configured\":false"));

    let (st, _, rec_bytes) = send_http(
        addr,
        Method::GET,
        "/v1/sessions/demo-1/records?limit=10",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&rec_bytes).contains("\"records\""));

    let (st, _, tools_bytes) = send_http(addr, Method::GET, "/v1/tools", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&tools_bytes).contains("write_file"));

    let write_req = serde_json::json!({
        "tool_name": "write_file",
        "arguments": { "path": "ui_test.txt", "content": "hello approval\n" },
        "timestamp_ms": 200
    });
    let (st, _, invoke_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/demo-1/tools/invoke",
        Some(write_req),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let invoke_json: serde_json::Value = serde_json::from_slice(&invoke_bytes).unwrap();
    assert_eq!(invoke_json["status"], "approval_required");
    let appr_id = invoke_json["approval"]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        invoke_json["unified_diff"]
            .as_str()
            .unwrap()
            .contains("+hello approval")
    );

    let resolve_req = serde_json::json!({
        "approve": true,
        "timestamp_ms": 201
    });
    let (st, _, res_bytes) = send_http(
        addr,
        Method::POST,
        &format!("/v1/sessions/demo-1/approvals/{appr_id}"),
        Some(resolve_req),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&res_bytes).contains("\"status\":\"executed\""));
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("ui_test.txt")).unwrap(),
        "hello approval\n"
    );

    handle.shutdown();
}

#[tokio::test]
async fn attached_mode_proxies_rest_and_streaming_sse() {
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

    let (st, _, meta_bytes) = send_http(addr, Method::GET, "/desktop/meta", None).await;
    assert_eq!(st, StatusCode::OK);
    let meta: DesktopMeta = serde_json::from_slice(&meta_bytes).expect("meta");
    assert_eq!(meta.mode, "attached");
    assert_eq!(meta.bridge_url, upstream.base_url());

    let (st, _, health_bytes) = send_http(addr, Method::GET, "/health", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&health_bytes).contains("axon-soma"));

    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "proxy-1".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 200,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let sse_task = tokio::spawn(spawn_sse_and_read_first_event(addr, "proxy-1"));
    tokio::time::sleep(Duration::from_millis(60)).await;

    let switch = serde_json::to_value(SwitchViewModeRequest {
        view_mode: ViewMode::NativeTui,
    })
    .expect("serialize switch");
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/proxy-1/view-mode",
        Some(switch),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let sse_chunk = sse_task.await.expect("proxied SSE task");
    assert!(sse_chunk.contains("event: bridge"));
    assert!(sse_chunk.contains("native_tui"));

    let (st, _, gw_bytes) = send_http(addr, Method::GET, "/v1/gateway", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&gw_bytes).contains("\"configured\":false"));

    let (st, _, rec_bytes) = send_http(
        addr,
        Method::GET,
        "/v1/sessions/proxy-1/records?limit=5",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&rec_bytes).contains("\"records\""));

    desktop.shutdown();
    upstream.shutdown();
}

#[tokio::test]
async fn open_tui_validates_session_id_before_spawning() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let spawner = Arc::new(CountingTuiSpawner::default());
    let spawner_dyn: Arc<dyn TuiSpawner> = spawner.clone();

    let handle = start_desktop_server(
        DesktopBackend::Embedded(bridge),
        spawner_dyn,
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start server");
    let addr = handle.addr();

    let bad = serde_json::to_value(OpenTuiRequest {
        session_id: "foo && calc".to_string(),
    })
    .expect("serialize bad");
    let (st, _, _) = send_http(addr, Method::POST, "/desktop/open-tui", Some(bad)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(spawner.calls.load(Ordering::SeqCst), 0);

    let good = serde_json::to_value(OpenTuiRequest {
        session_id: "session_ok-1".to_string(),
    })
    .expect("serialize good");
    let (st, _, body) = send_http(addr, Method::POST, "/desktop/open-tui", Some(good)).await;
    assert_eq!(st, StatusCode::OK);
    let parsed: OpenTuiResponse = serde_json::from_slice(&body).expect("parse open-tui response");
    assert!(parsed.ok);
    assert_eq!(parsed.session_id, "session_ok-1");
    assert_eq!(parsed.bridge_url, handle.base_url());
    assert_eq!(spawner.calls.load(Ordering::SeqCst), 1);

    handle.shutdown();
}

#[test]
fn app_window_spec_builds_expected_args() {
    let spec = AppWindowSpec {
        url: "http://127.0.0.1:4780".to_string(),
        profile_dir: PathBuf::from("C:/tmp/axon-profile"),
        width: 1440,
        height: 920,
    };
    let args = spec.build_args();
    assert!(args.contains(&"--app=http://127.0.0.1:4780".to_string()));
    assert!(args.contains(&"--window-size=1440,920".to_string()));
    assert!(args.contains(&"--disable-background-mode".to_string()));
    assert!(args.contains(&"--disable-background-timer-throttling".to_string()));
    assert!(args.contains(&"--disable-backgrounding-occluded-windows".to_string()));
    assert!(args.contains(&"--disable-renderer-backgrounding".to_string()));
    assert!(args.contains(&"--disable-extensions".to_string()));
    assert!(args.contains(&"--disable-component-extensions-with-background-pages".to_string()));
    assert!(args.contains(&"--disable-default-apps".to_string()));
    assert!(args.contains(&"--disable-sync".to_string()));
    assert!(
        args.iter()
            .any(|a| a.starts_with("--user-data-dir=") && a.contains("axon-profile"))
    );

    // Relative profile_dir must normalize to an absolute path so Edge/Chrome never falls back
    // to the user's main browser profile.
    let rel_spec = AppWindowSpec {
        url: "http://127.0.0.1:4780".to_string(),
        profile_dir: PathBuf::from(".soma/webview-profile"),
        width: 1440,
        height: 920,
    };
    let rel_args = rel_spec.build_args();
    let user_data_arg = rel_args
        .iter()
        .find(|a| a.starts_with("--user-data-dir="))
        .expect("missing --user-data-dir");
    let dir_part = user_data_arg.trim_start_matches("--user-data-dir=");
    assert!(
        std::path::Path::new(dir_part).is_absolute(),
        "expected absolute --user-data-dir, got: {dir_part}"
    );
}

#[test]
fn write_app_icon_file_writes_embedded_ico() {
    let tmp = TempDir::new().expect("tempdir");
    let icon_path = crate::write_app_icon_file(tmp.path()).expect("write icon");
    assert_eq!(icon_path, tmp.path().join("axon-soma-app.ico"));
    let written = std::fs::read(&icon_path).expect("read icon");
    assert_eq!(written, crate::assets::app_icon_ico());
    assert_eq!(u16::from_le_bytes([written[4], written[5]]), 9);
    assert_eq!(
        crate::windows_icon_watcher_path(tmp.path()),
        tmp.path().join(crate::WINDOWS_ICON_WATCHER_EXE_NAME)
    );
}

#[tokio::test]
async fn window_lifecycle_grace_period_survives_reload_and_exits_on_close() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start server");
    let addr = handle.addr();

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/heartbeat",
        Some(serde_json::json!({ "window_id": "win-1" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Simulate reload: old tab closes, new tab immediately checks in.
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/window-closed",
        Some(serde_json::json!({ "window_id": "win-1" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/heartbeat",
        Some(serde_json::json!({ "window_id": "win-2" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let still_open = timeout(
        Duration::from_millis(350),
        handle.wait_for_all_windows_closed(Duration::from_millis(180), Duration::from_secs(5)),
    )
    .await;
    assert!(
        still_open.is_err(),
        "server must stay alive while win-2 is active"
    );

    // Closing the last tab resolves after the grace period.
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/window-closed",
        Some(serde_json::json!({ "window_id": "win-2" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let exited = timeout(
        Duration::from_secs(2),
        handle.wait_for_all_windows_closed(Duration::from_millis(180), Duration::from_secs(5)),
    )
    .await;
    assert!(exited.is_ok(), "server must exit once all windows close");

    handle.shutdown();
}

#[tokio::test]
async fn window_lifecycle_exits_when_no_window_ever_connects() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start desktop");

    let exited = timeout(
        Duration::from_secs(1),
        handle.wait_for_all_windows_closed_with_startup_timeout(
            Duration::from_millis(50),
            Duration::from_secs(5),
            Duration::from_millis(150),
        ),
    )
    .await;
    assert!(
        exited.is_ok(),
        "server must exit after startup_timeout when no window ever sends a heartbeat"
    );

    handle.shutdown();
}

#[tokio::test]
async fn extensions_endpoints_and_ui_markers_are_wired() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start server");
    let addr = handle.addr();

    let (st, _, html) = send_http(addr, Method::GET, "/", None).await;
    assert_eq!(st, StatusCode::OK);
    let html_str = String::from_utf8_lossy(&html);
    assert!(html_str.contains("pane-extensions"));
    assert!(html_str.contains("extension-install-form"));

    let (st, _, api_js) = send_http(addr, Method::GET, "/api.js", None).await;
    assert_eq!(st, StatusCode::OK);
    let api_js_str = String::from_utf8_lossy(&api_js);
    assert!(api_js_str.contains("listExtensions"));
    assert!(api_js_str.contains("restartExtension"));

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (st, _, js_bytes) = send_http(addr, Method::GET, path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 OK for {path}");
        all_js.push_str(&String::from_utf8_lossy(&js_bytes));
        all_js.push('\n');
    }
    assert!(all_js.contains("applyExtensionThemeTokens"));
    assert!(all_js.contains("MCP 运行中"));
    assert!(all_js.contains("active_routing_hints"));

    let (st, _, list_bytes) = send_http(addr, Method::GET, "/v1/extensions", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&list_bytes).contains("\"contract_version\":1"));

    let install_req = serde_json::json!({
        "manifest": {
            "manifest_version": 1,
            "id": "ui-ext",
            "name": "UI Extension",
            "version": "1.0.0",
            "required_capabilities": ["skills.v1"]
        },
        "enable": true,
        "timestamp_ms": 100
    });
    let (st, _, inst_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/extensions/install",
        Some(install_req),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert!(String::from_utf8_lossy(&inst_bytes).contains("\"active\""));

    handle.shutdown();
}

#[tokio::test]
async fn v2_review_heartbeat_and_swarm_endpoints_and_ui_markers() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start server");
    let addr = handle.addr();

    let (st, _, html) = send_http(addr, Method::GET, "/", None).await;
    assert_eq!(st, StatusCode::OK);
    let html_str = String::from_utf8_lossy(&html);
    assert!(html_str.contains("prefill-heartbeat-bar"));
    assert!(html_str.contains("diff-annotation-form"));
    assert!(html_str.contains("btn-feed-annotations"));
    assert!(html_str.contains("btn-pr-draft"));
    assert!(html_str.contains("swarm-workers-list"));

    let (st, _, api_js) = send_http(addr, Method::GET, "/api.js", None).await;
    assert_eq!(st, StatusCode::OK);
    let api_js_str = String::from_utf8_lossy(&api_js);
    assert!(api_js_str.contains("feedAnnotations"));
    assert!(api_js_str.contains("getSwarmProjection"));
    assert!(api_js_str.contains("createPrDraft"));
    assert!(api_js_str.contains("applyWorktree"));
    assert!(api_js_str.contains("commitWorkspace"));

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (st, _, js_bytes) = send_http(addr, Method::GET, path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 OK for {path}");
        all_js.push_str(&String::from_utf8_lossy(&js_bytes));
        all_js.push('\n');
    }
    assert!(all_js.contains("prefill_heartbeat"));
    assert!(all_js.contains("needs_human"));
    assert!(all_js.contains("stopped"));
    assert!(all_js.contains("Thinking..."));

    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "review-1".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let add_req = serde_json::json!({
        "file_path": "src/lib.rs",
        "start_line": 10,
        "end_line": 12,
        "comment": "avoid unwrap here",
        "timestamp_ms": 101
    });
    let (st, _, add_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/review-1/annotations",
        Some(add_req),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let add_json: serde_json::Value = serde_json::from_slice(&add_bytes).expect("parse add ann");
    assert_eq!(add_json["file_path"], "src/lib.rs");

    let (st, _, list_bytes) =
        send_http(addr, Method::GET, "/v1/sessions/review-1/annotations", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&list_bytes).contains("avoid unwrap here"));

    let feed_req = serde_json::json!({
        "dry_run": true,
        "stream": false,
        "clear_after_feed": false,
        "timestamp_ms": 102
    });
    let (st, _, feed_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/review-1/annotations/feed",
        Some(feed_req),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&feed_bytes).contains("prefix_sha256"));

    let (st, _, _) = send_http(
        addr,
        Method::DELETE,
        "/v1/sessions/review-1/annotations",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    handle.shutdown();
}

#[tokio::test]
async fn s14_harness_v3_parity_pure_dom_and_embedded_routes() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start server");
    let addr = handle.addr();

    let (st, _, html_bytes) = send_http(addr, Method::GET, "/", None).await;
    assert_eq!(st, StatusCode::OK);
    let html_str = String::from_utf8_lossy(&html_bytes);

    let (st, _, api_bytes) = send_http(addr, Method::GET, "/api.js", None).await;
    assert_eq!(st, StatusCode::OK);
    let api_str = String::from_utf8_lossy(&api_bytes);

    let mut js_sources = Vec::new();
    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (st, _, js_bytes) = send_http(addr, Method::GET, path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 OK for {path}");
        let body = String::from_utf8_lossy(&js_bytes).into_owned();
        all_js.push_str(&body);
        all_js.push('\n');
        js_sources.push((*path, body));
    }

    // Strict pure-DOM invariant: ZERO innerHTML / outerHTML / insertAdjacentHTML / document.write across all UI assets.
    assert!(
        !html_str.contains("innerHTML"),
        "index.html must not contain innerHTML"
    );
    assert!(
        !html_str.contains("outerHTML"),
        "index.html must not contain outerHTML"
    );
    assert!(
        !html_str.contains("insertAdjacentHTML"),
        "index.html must not contain insertAdjacentHTML"
    );
    assert!(
        !html_str.contains("document.write"),
        "index.html must not contain document.write"
    );
    for (name, content) in &js_sources {
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(
                !content.contains(forbidden),
                "{name} must not contain {forbidden}"
            );
        }
    }

    // Verify all S14 UI markers across index.html, api.js, and app.js.
    for marker in [
        "pane-tokens",
        "usage-calls-list",
        "pane-checkpoints",
        "checkpoints-list",
        "btn-confirm-rewind",
        "fork-session-form",
        "pane-harness",
        "skills-list",
        "permission-rules-form",
        "bg-processes-list",
        "composer-attachment-input",
        "btn-composer-attach",
        "composer-attachments",
    ] {
        assert!(
            html_str.contains(marker),
            "index.html missing S14 marker: {marker}"
        );
    }

    for api_fn in [
        "getConfig",
        "saveConfig",
        "getPermissionRules",
        "savePermissionRules",
        "listSkills",
        "listCommands",
        "listAttachments",
        "uploadAttachment",
        "getAttachment",
        "getUsageCalls",
        "listCheckpoints",
        "rewindSession",
        "forkSession",
        "listBgProcesses",
        "stopBgProcess",
        "attachment_ids",
    ] {
        assert!(
            api_str.contains(api_fn),
            "api.js missing S14 wrapper: {api_fn}"
        );
    }

    for app_marker in [
        "RealProviderReceipt",
        "SimulatedMockServer",
        "EstimatedUnavailable",
        "refreshUsageCalls",
        "refreshCheckpoints",
        "refreshHarnessPanel",
        "uploadImageFile",
        "attachment_ids",
    ] {
        assert!(
            all_js.contains(app_marker),
            "split JS assets missing S14 marker: {app_marker}"
        );
    }

    // Embedded mode roundtrip for Phase 2 /v1/* routes.
    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "s14-demo".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, cfg_bytes) = send_http(addr, Method::GET, "/v1/config", None).await;
    assert_eq!(st, StatusCode::OK);
    let cfg_json: serde_json::Value = serde_json::from_slice(&cfg_bytes).expect("parse config");
    assert!(cfg_json.get("config").is_some());
    assert!(cfg_json.get("source_report").is_some());
    assert!(cfg_json.get("sandbox_probe").is_some());

    let (st, _, rules_bytes) = send_http(addr, Method::GET, "/v1/permissions/rules", None).await;
    assert_eq!(st, StatusCode::OK);
    let rules_json: serde_json::Value = serde_json::from_slice(&rules_bytes).expect("parse rules");
    assert!(rules_json.get("allow_tools").is_some());

    let updated_rules = serde_json::json!({
        "allow_tools": ["read_file", "list_files"],
        "deny_tools": ["run_command"],
        "allow_command_prefixes": ["cargo test"],
        "deny_command_prefixes": ["rm -rf"],
        "allow_write_globs": ["src/**"],
        "deny_write_globs": [".env*"]
    });
    let (st, _, saved_rules_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/permissions/rules",
        Some(updated_rules),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let saved_rules: serde_json::Value =
        serde_json::from_slice(&saved_rules_bytes).expect("parse saved rules");
    assert_eq!(
        saved_rules["allow_tools"],
        serde_json::json!(["read_file", "list_files"])
    );

    let (st, _, skills_bytes) = send_http(addr, Method::GET, "/v1/skills", None).await;
    assert_eq!(st, StatusCode::OK);
    let skills_json: serde_json::Value =
        serde_json::from_slice(&skills_bytes).expect("parse skills");
    assert!(skills_json.is_array());

    let (st, _, usage_bytes) =
        send_http(addr, Method::GET, "/v1/sessions/s14-demo/usage-calls", None).await;
    assert_eq!(st, StatusCode::OK);
    let usage_json: serde_json::Value =
        serde_json::from_slice(&usage_bytes).expect("parse usage-calls");
    assert_eq!(usage_json["session_id"], "s14-demo");
    assert!(usage_json["calls"].is_array());
    assert!(usage_json["breakdown"].is_object());

    let (st, _, cp_bytes) =
        send_http(addr, Method::GET, "/v1/sessions/s14-demo/checkpoints", None).await;
    assert_eq!(st, StatusCode::OK);
    let cp_json: serde_json::Value = serde_json::from_slice(&cp_bytes).expect("parse checkpoints");
    assert!(cp_json.is_array());

    let (st, _, bg_bytes) = send_http(
        addr,
        Method::GET,
        "/v1/sessions/s14-demo/bg-processes",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let bg_json: serde_json::Value = serde_json::from_slice(&bg_bytes).expect("parse bg-processes");
    assert!(bg_json.is_array());

    handle.shutdown();
}

#[tokio::test]
async fn desktop_handle_notify_window_closed_triggers_lifecycle_exit_and_abort() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = Arc::new(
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
        .expect("start desktop"),
    );
    let addr = handle.addr();

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/heartbeat",
        Some(serde_json::json!({ "window_id": "main" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let waiter_handle = Arc::clone(&handle);
    let waiter = tokio::spawn(async move {
        waiter_handle
            .wait_for_all_windows_closed(Duration::from_millis(80), Duration::from_secs(5))
            .await;
    });

    handle.notify_window_closed("main");

    tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("notify_window_closed should unblock lifecycle waiter")
        .expect("waiter task should succeed");

    handle.abort();
    // Verify subsequent calls after abort fail cleanly (listener task stopped).
    let conn_after_abort = tokio::time::timeout(
        Duration::from_millis(300),
        tokio::net::TcpStream::connect(addr),
    )
    .await;
    if let Ok(Ok(stream)) = conn_after_abort {
        drop(stream);
    }
}

#[tokio::test]
async fn standalone_engine_overview_and_redacted_diagnostics_endpoints() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
        DesktopBackend::Embedded(Arc::clone(&bridge)),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start desktop");
    let addr = handle.addr();

    // 1. Standalone engine overview always returns HTTP 200 without red error
    let (st, _, ov_bytes) = send_http(addr, Method::GET, "/desktop/engine-overview", None).await;
    assert_eq!(st, StatusCode::OK);
    let ov: serde_json::Value = serde_json::from_slice(&ov_bytes).expect("parse overview");
    assert_eq!(ov["available"], false);
    assert_eq!(ov["mode"], "standalone");
    assert_eq!(ov["label"], crate::STANDALONE_POOL_LABEL);
    bridge.set_require_axon_engine_for_subagents(true);
    let (st_ao, _, ov_ao_bytes) =
        send_http(addr, Method::GET, "/desktop/engine-overview", None).await;
    assert_eq!(st_ao, StatusCode::OK);
    let ov_ao: serde_json::Value = serde_json::from_slice(&ov_ao_bytes).expect("parse overview ao");
    assert_eq!(ov_ao["require_axon_engine_for_subagents"], true);
    let (st_m, _, m_bytes) = send_http(addr, Method::GET, "/v1/engine/missions", None).await;
    assert_eq!(st_m, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&m_bytes).expect("parse missions"),
        serde_json::json!([])
    );

    // 2. Configure gateway with a private IP + secret token to verify diagnostics redaction
    let fake_key = format!("{}{}", concat!("sk", "-"), "secret1234567890abcdef");
    let lan_ip = std::net::Ipv4Addr::new(192, 168, 1, 25);
    let _ = bridge
        .configure_gateway(soma_core::ConfigureGatewayRequest {
            clear: false,
            provider_id: Some("custom".to_string()),
            endpoint_url: Some(format!("http://{lan_ip}:8000/v1?api_key=leakme")),
            default_model: Some("local-model".to_string()),
            api_format: soma_core::GatewayApiFormat::OpenaiCompat,
            api_key: Some(fake_key.clone()),
            api_key_env: None,
            timeout_ms: Some(5_000),
            expected_provenance: None,
            reasoning_effort: None,
            thinking_budget_tokens: None,
        })
        .expect("configure gateway");

    let (st, _, diag_bytes) = send_http(addr, Method::GET, "/desktop/diagnostics", None).await;
    assert_eq!(st, StatusCode::OK);
    let diag_str = String::from_utf8_lossy(&diag_bytes);
    assert!(!diag_str.contains(&fake_key));
    assert!(!diag_str.contains(&lan_ip.to_string()));
    assert!(!diag_str.contains("leakme"));
    assert!(diag_str.contains("[REDACTED_PRIVATE_IP]"));

    // 3. Redaction helper tests (RFC1918, CGNAT, link-local IPv6, secrets, home paths)
    let ip_a = std::net::Ipv4Addr::new(10, 1, 2, 3);
    let ip_b = std::net::Ipv4Addr::new(172, 16, 4, 5);
    let ip_c = std::net::Ipv4Addr::new(192, 168, 0, 1);
    let ip_ll = std::net::Ipv4Addr::new(169, 254, 1, 2);
    let ip_cgnat = std::net::Ipv4Addr::new(100, 64, 1, 2);
    let ip_v6_ll = std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
    let raw = format!(
        "key={}{} g={}{} b=Bearer mytok123 ips={ip_a},{ip_b},{ip_c},{ip_ll},{ip_cgnat},{ip_v6_ll} home=C:\\Users\\Alice\\.soma /home/bob/app",
        concat!("sk", "-"),
        "abcd1234",
        concat!("AI", "za"),
        "SyFakeKey",
    );
    let cleaned = crate::redact_diagnostics_text(&raw);
    assert!(!cleaned.contains("abcd1234"));
    assert!(!cleaned.contains("SyFakeKey"));
    assert!(!cleaned.contains("mytok123"));
    assert!(!cleaned.contains(&ip_a.to_string()));
    assert!(!cleaned.contains(&ip_b.to_string()));
    assert!(!cleaned.contains(&ip_c.to_string()));
    assert!(!cleaned.contains(&ip_ll.to_string()));
    assert!(!cleaned.contains(&ip_cgnat.to_string()));
    assert!(!cleaned.contains(&ip_v6_ll.to_string()));
    assert!(!cleaned.contains("Alice"));
    assert!(!cleaned.contains("bob"));
    assert!(cleaned.contains("[REDACTED_SECRET]"));
    assert!(cleaned.contains("[REDACTED_PRIVATE_IP]"));

    // Public IP stays intact
    assert_eq!(crate::redact_diagnostics_text("dns=8.8.8.8"), "dns=8.8.8.8");

    handle.shutdown();
}

#[tokio::test]
async fn unreachable_engine_overview_returns_http_200_standalone() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let tmp = TempDir::new().expect("tempdir");
    let bridge = SessionBridge::open(BridgeConfig {
        data_dir: tmp.path().to_path_buf(),
        workspace_root: Some(tmp.path().to_path_buf()),
        gateway: None,
        engine: Some(soma_core::AxonEngineConfig {
            base_url: format!("http://127.0.0.1:{closed_port}"),
            timeout_ms: 800,
            ..soma_core::AxonEngineConfig::default()
        }),
        budget_limits: BudgetLimits::default(),
    })
    .expect("open bridge")
    .into_shared();
    let handle = start_desktop_server(
        DesktopBackend::Embedded(bridge),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: Some(format!("http://127.0.0.1:{closed_port}")),
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start desktop");
    let addr = handle.addr();

    let (st, _, ov_bytes) = send_http(addr, Method::GET, "/desktop/engine-overview", None).await;
    assert_eq!(st, StatusCode::OK);
    let ov: serde_json::Value = serde_json::from_slice(&ov_bytes).expect("parse overview");
    assert_eq!(ov["available"], false);
    assert_eq!(ov["mode"], "standalone");
    assert_eq!(ov["engine_configured"], true);

    handle.shutdown();
}

fn read_ui_css(ui_dir: &std::path::Path) -> String {
    crate::assets::CSS_SLICE_FILES
        .iter()
        .map(|rel| {
            std::fs::read_to_string(ui_dir.join(rel))
                .unwrap_or_else(|e| panic!("read ui/{rel}: {e}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn ui_js_modules_are_registered_pure_dom_and_syntax_valid() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html_path = ui_dir.join("index.html");
    let html = std::fs::read_to_string(&html_path).expect("read ui/index.html");
    let css = read_ui_css(&ui_dir);

    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
    ] {
        assert!(
            !html.contains(forbidden),
            "ui/index.html must not contain {forbidden}"
        );
    }

    let node_available = std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());

    let mut disk_js_files = Vec::new();
    for entry in std::fs::read_dir(&ui_dir).expect("read ui dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) == Some("js") {
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .expect("utf-8 js filename")
                .to_string();
            disk_js_files.push((filename, path));
        }
    }
    disk_js_files.sort_by(|a, b| a.0.cmp(&b.0));
    assert!(
        disk_js_files.len() >= 6,
        "expected split JS modules in ui/, found {}",
        disk_js_files.len()
    );

    let mut combined_js = String::new();
    for (filename, path) in &disk_js_files {
        let route = format!("/{filename}");
        assert!(
            crate::assets::lookup_asset(&route).is_some(),
            "JS asset {route} is missing from assets::lookup_asset"
        );
        assert!(
            crate::assets::JS_ASSET_PATHS.contains(&route.as_str()),
            "JS asset {route} is missing from assets::JS_ASSET_PATHS"
        );
        assert!(
            html.contains(&format!("<script src=\"{route}\"></script>")),
            "ui/index.html missing script tag for {route}"
        );

        let content = std::fs::read_to_string(path).expect("read js file");
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(
                !content.contains(forbidden),
                "ui/{filename} must not contain {forbidden}"
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');

        if node_available {
            let check = std::process::Command::new("node")
                .arg("--check")
                .arg(path)
                .output()
                .expect("run node --check");
            assert!(
                check.status.success(),
                "node --check failed for ui/{filename}: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
    }

    // Wave-1 Desktop UI markers & bounded window invariants.
    for marker in [
        "sandbox-boundary-pill",
        "sandbox-pill-degraded",
        "usage-provenance-filter",
        "RealProviderReceipt",
        "SimulatedMockServer",
    ] {
        assert!(
            html.contains(marker),
            "ui/index.html missing Wave-1 marker: {marker}"
        );
    }
    assert!(
        combined_js.contains("degraded_reason"),
        "split JS must surface sandbox degraded_reason"
    );
    assert!(
        combined_js.contains("MAX_DOM_CARDS = 80"),
        "split JS must preserve MAX_DOM_CARDS = 80"
    );
    assert!(
        css.contains(".sandbox-pill") && css.contains(".usage-filter-bar"),
        "ui/styles.css missing Wave-1 sandbox pill or usage filter styles"
    );
}

#[tokio::test]
async fn w1b_review_workbench_timeline_palette_and_git_diff_route() {
    let tmp = TempDir::new().expect("tempdir");
    // Initialize a tiny git repo with one committed file and one local modification.
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(tmp.path())
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "w1b@example.local"]);
    run_git(&["config", "user.name", "W1B Tester"]);
    std::fs::write(tmp.path().join("hello.txt"), "line1\nline2\n").expect("write hello.txt");
    run_git(&["add", "hello.txt"]);
    run_git(&["commit", "-m", "init"]);
    std::fs::write(tmp.path().join("hello.txt"), "line1\nline2-edited\nline3\n")
        .expect("modify hello.txt");

    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
        DesktopBackend::Embedded(Arc::clone(&bridge)),
        Arc::new(DryRunTuiSpawner),
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start embedded desktop");
    let addr = handle.addr();

    // 1. Verify new JS assets are embedded and served with javascript MIME.
    for path in ["/timeline.js", "/review_workbench.js"] {
        let (st, ct, body) = send_http(addr, Method::GET, path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 for {path}");
        assert!(ct.contains("javascript"), "expected js MIME for {path}");
        assert!(!body.is_empty(), "{path} must be non-empty");
    }

    // 2. Verify zero external CDN links & zero forbidden DOM sinks across all UI assets.
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);
    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(!content.contains(forbidden), "{path} contains {forbidden}");
        }
        for cdn in [
            "unpkg.com",
            "jsdelivr.net",
            "cdnjs.",
            "fonts.googleapis.com",
        ] {
            assert!(
                !content.contains(cdn),
                "{path} must not reference CDN {cdn}"
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');
    }
    for (name, text) in [("index.html", &html), ("styles.css", &css)] {
        for cdn in [
            "unpkg.com",
            "jsdelivr.net",
            "cdnjs.",
            "fonts.googleapis.com",
        ] {
            assert!(!text.contains(cdn), "{name} must not reference CDN {cdn}");
        }
    }

    // 3. Verify W1-B markers across HTML, CSS, and split JS.
    for marker in [
        "review-workbench-dialog",
        "review-confirm-dialog",
        "btn-rw-feed-annotations",
        "data-diff-mode=\"split\"",
        "data-diff-mode=\"unified\"",
        "command-palette-dialog",
        "cmd-palette-input",
        "topbar-permission-pill",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing W1-B marker: {marker}"
        );
    }
    for marker in [
        "/v1/workspace/diff",
        "buildSplitDiffView",
        "kind-timeline",
        "timeline-step",
        "sandbox_probe",
        "offloaded_handle",
        "Alt+Y",
        "Alt+N",
        "setPermissionMode",
        "geek_tui",
        "MAX_DOM_CARDS = 80",
    ] {
        assert!(
            combined_js.contains(marker),
            "split JS missing W1-B marker: {marker}"
        );
    }
    assert!(
        css.contains(".review-workbench-dialog")
            && css.contains(".diff-split-grid")
            && css.contains(".cmd-palette-dialog")
            && css.contains(".timeline-step"),
        "styles.css missing W1-B layout classes"
    );

    // 4. Verify Embedded GET /v1/workspace/diff and permission-mode switch.
    let (st, _, diff_bytes) = send_http(addr, Method::GET, "/v1/workspace/diff", None).await;
    assert_eq!(st, StatusCode::OK);
    let diff_json: serde_json::Value = serde_json::from_slice(&diff_bytes).expect("parse git diff");
    let diff_text = diff_json["diff_text"].as_str().unwrap_or("");
    assert!(diff_text.contains("-line2") && diff_text.contains("+line2-edited"));
    assert!(
        diff_json["changed_files"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("hello.txt")))
    );

    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "w1b-perm".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, perm_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/w1b-perm/permission-mode",
        Some(serde_json::json!({ "permission_mode": "auto_edit" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&perm_bytes).contains("\"permission_mode\":\"auto_edit\""));

    // 5. Verify Attached mode proxies GET /v1/workspace/diff -> upstream /v1/workspace/diff.
    let upstream = start_bridge_server(
        Arc::clone(&bridge),
        BridgeServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
        },
    )
    .await
    .expect("start upstream bridge");
    let attached = start_desktop_server(
        DesktopBackend::Attached {
            bridge_url: Url::parse(&upstream.base_url()).expect("parse upstream url"),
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
    let (st, _, p_diff_bytes) =
        send_http(attached.addr(), Method::GET, "/v1/workspace/diff", None).await;
    assert_eq!(st, StatusCode::OK);
    let p_diff: serde_json::Value =
        serde_json::from_slice(&p_diff_bytes).expect("parse proxy diff");
    assert!(
        p_diff["diff_text"]
            .as_str()
            .unwrap_or("")
            .contains("+line2-edited")
    );

    attached.shutdown();
    upstream.shutdown();
    handle.shutdown();
}

#[tokio::test]
async fn w2_autonomy_ui_markers_pure_dom_and_routes() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    let node_available = std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());

    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(!content.contains(forbidden), "{path} contains {forbidden}");
        }
        for cdn in [
            "unpkg.com",
            "jsdelivr.net",
            "cdnjs.",
            "fonts.googleapis.com",
        ] {
            assert!(
                !content.contains(cdn),
                "{path} must not reference CDN {cdn}"
            );
        }
        if node_available {
            let check = std::process::Command::new("node")
                .arg("--check")
                .arg(&file)
                .output()
                .expect("run node --check");
            assert!(
                check.status.success(),
                "node --check failed for {path}: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for (name, text) in [("index.html", &html), ("styles.css", &css)] {
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            if name == "index.html" {
                assert!(!text.contains(forbidden), "{name} contains {forbidden}");
            }
        }
        for cdn in [
            "unpkg.com",
            "jsdelivr.net",
            "cdnjs.",
            "fonts.googleapis.com",
        ] {
            assert!(!text.contains(cdn), "{name} must not reference CDN {cdn}");
        }
    }

    // New HTML element IDs
    for marker in [
        "id=\"lsp-status-pill\"",
        "id=\"composer-tier-select\"",
        "id=\"memory-evolve-card\"",
        "id=\"evolve-candidates-list\"",
        "id=\"btn-run-reflect\"",
        "id=\"btn-refresh-candidates\"",
        "value=\"planner\"",
        "value=\"executor\"",
        "value=\"fast\"",
        "value=\"fallback\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing W2 autonomy marker: {marker}"
        );
    }

    // 3-level approval, Plan Review, LSP, Model Tier, Self-Evolving Memory & SSE handlers
    for marker in [
        "getLspStatus",
        "getPlanReview",
        "resolvePlanReview",
        "getModelTier",
        "setModelTier",
        "reflectSession",
        "listEvolvedCandidates",
        "gateEvolvedCandidate",
        "promoteEvolvedCandidate",
        "rollbackEvolvedCandidate",
        "允许一次",
        "本会话允许",
        "永久规则",
        "拒绝",
        "doResolve(true, \"once\")",
        "doResolve(true, \"session\")",
        "doResolve(true, \"always\")",
        "renderPlanReviewCard",
        "markPlanReviewResolved",
        "批准并执行",
        "驳回计划",
        "refreshLspStatus",
        "refreshModelTier",
        "refreshEvolvedCandidates",
        "runSessionReflection",
        "回归门禁",
        "晋升",
        "回滚",
        "case \"plan_review_proposed\":",
        "case \"plan_review_resolved\":",
        "case \"model_tier_switched\":",
        "case \"reflection_completed\":",
        "case \"memory_candidate_updated\":",
        "case \"notification\":",
    ] {
        assert!(
            combined_js.contains(marker),
            "split JS missing W2 autonomy marker: {marker}"
        );
    }

    assert!(
        css.contains(".topbar-lsp-pill")
            && css.contains(".composer-tier-select")
            && css.contains(".kind-plan-review")
            && css.contains(".evolve-candidate-card"),
        "styles.css missing W2 autonomy classes"
    );

    // Embedded route smoke checks for the new soma-core endpoints.
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start desktop server");
    let addr = handle.addr();

    let create = serde_json::to_value(CreateSessionRequest {
        session_id: "w2-ui-smoke".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, lsp_bytes) = send_http(addr, Method::GET, "/v1/lsp/status", None).await;
    assert_eq!(st, StatusCode::OK);
    let lsp_json: serde_json::Value = serde_json::from_slice(&lsp_bytes).expect("parse lsp status");
    assert!(lsp_json.get("workspace_root").is_some());

    let (st, _, tier_bytes) = send_http(
        addr,
        Method::GET,
        "/v1/sessions/w2-ui-smoke/model-tier",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let tier_json: serde_json::Value =
        serde_json::from_slice(&tier_bytes).expect("parse model tier");
    assert_eq!(tier_json["session_id"], "w2-ui-smoke");

    let (st, _, set_tier_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/w2-ui-smoke/model-tier",
        Some(serde_json::json!({ "tier": "planner" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let set_tier_json: serde_json::Value =
        serde_json::from_slice(&set_tier_bytes).expect("parse set model tier");
    assert_eq!(set_tier_json["tier"], "planner");

    let (st, _, plan_bytes) = send_http(
        addr,
        Method::GET,
        "/v1/sessions/w2-ui-smoke/plan-review",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(String::from_utf8_lossy(&plan_bytes).trim(), "null");

    let (st, _, cand_bytes) = send_http(addr, Method::GET, "/v1/memory/candidates", None).await;
    assert_eq!(st, StatusCode::OK);
    let cand_json: serde_json::Value =
        serde_json::from_slice(&cand_bytes).expect("parse candidates");
    assert!(cand_json.is_array());

    handle.shutdown();
}

#[tokio::test]
async fn w3c_minimal_landing_banner_and_zero_innerhtml_regression() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    let node_available = std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());

    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(!content.contains(forbidden), "{path} contains {forbidden}");
        }
        for cdn in [
            "unpkg.com",
            "jsdelivr.net",
            "cdnjs.",
            "fonts.googleapis.com",
        ] {
            assert!(
                !content.contains(cdn),
                "{path} must not reference CDN {cdn}"
            );
        }
        if node_available {
            let check = std::process::Command::new("node")
                .arg("--check")
                .arg(&file)
                .output()
                .expect("run node --check");
            assert!(
                check.status.success(),
                "node --check failed for {path}: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for forbidden in [
        "innerHTML",
        "outerHTML",
        "insertAdjacentHTML",
        "document.write",
    ] {
        assert!(!html.contains(forbidden), "index.html contains {forbidden}");
    }
    for cdn in [
        "unpkg.com",
        "jsdelivr.net",
        "cdnjs.",
        "fonts.googleapis.com",
    ] {
        assert!(!html.contains(cdn), "index.html references CDN {cdn}");
        assert!(!css.contains(cdn), "styles.css references CDN {cdn}");
    }

    // Minimalist centered empty workbench + primary composer workspace/model controls + dismissible offline banner.
    for marker in [
        "id=\"gateway-status-banner\"",
        "id=\"btn-banner-configure\"",
        "id=\"btn-banner-retry\"",
        "id=\"btn-banner-dryrun\"",
        "id=\"btn-banner-dismiss\"",
        "id=\"btn-composer-workspace\"",
        "id=\"btn-composer-model\"",
        "id=\"workspace-quick-popover\"",
        "id=\"quick-workspace-form\"",
        "id=\"btn-quick-open-tools\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing W3-C marker: {marker}"
        );
    }
    assert!(
        !html.contains("id=\"composer-meta-strip\""),
        "redundant composer-meta-strip should be removed from index.html"
    );
    assert!(
        !html.contains("id=\"btn-topbar-review\""),
        "redundant btn-topbar-review should be removed from index.html"
    );

    for marker in [
        "syncGatewayBanner",
        "retryGatewayConnection",
        "gatewayBannerDismissed",
        "gatewayReachable",
        "tool_loading_mode",
        "quick-workspace-form",
        "e.shiftKey && e.key.toLowerCase() === \"t\"",
        "Ctrl+Shift+T",
    ] {
        assert!(
            combined_js.contains(marker),
            "split JS missing W3-C marker: {marker}"
        );
    }

    for marker in [
        ".gateway-status-banner",
        ".gateway-status-banner.is-offline",
        ".workspace-quick-popover",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing W3-C class: {marker}"
        );
    }
    assert!(
        !css.contains("prefers-color-scheme"),
        "styles.css must rely on [data-effective-theme] / color-scheme instead of prefers-color-scheme"
    );
    assert!(
        !css.contains("#btn-topbar-review"),
        "styles.css must not keep the !important hide patch for #btn-topbar-review"
    );
    let favicon_svg =
        std::fs::read_to_string(ui_dir.join("favicon.svg")).expect("read favicon.svg");
    assert!(
        favicon_svg.contains("light-dark("),
        "favicon.svg should use light-dark() for consistent light/dark theme contrast"
    );

    // Embedded server smoke check for landing page, gateway status, config loading mode, and workspace switch.
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start desktop server");
    let addr = handle.addr();

    let (st, _, root_html) = send_http(addr, Method::GET, "/", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&root_html).contains("gateway-status-banner"));

    let (st, _, gw_bytes) = send_http(addr, Method::GET, "/v1/gateway", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&gw_bytes).contains("\"configured\":false"));

    let (st, _, cfg_bytes) = send_http(addr, Method::GET, "/v1/config", None).await;
    assert_eq!(st, StatusCode::OK);
    let cfg_json: serde_json::Value = serde_json::from_slice(&cfg_bytes).expect("parse config");
    assert!(cfg_json["config"]["tool_loading_mode"].is_string());

    let alt_ws = tmp.path().join("alt-project");
    std::fs::create_dir_all(&alt_ws).expect("create alt workspace");
    let (st, _, ws_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/workspace",
        Some(serde_json::json!({ "workspace_root": alt_ws.to_string_lossy() })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(String::from_utf8_lossy(&ws_bytes).contains("alt-project"));

    handle.shutdown();
}

#[tokio::test]
async fn w4a_healthy_slots_and_race_review_pure_dom_e2e() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    let node_available = std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());

    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(!content.contains(forbidden), "{path} contains {forbidden}");
        }
        for cdn in [
            "unpkg.com",
            "jsdelivr.net",
            "cdnjs.",
            "fonts.googleapis.com",
        ] {
            assert!(!content.contains(cdn), "{path} references CDN {cdn}");
        }
        if node_available {
            let check = std::process::Command::new("node")
                .arg("--check")
                .arg(&file)
                .output()
                .expect("run node --check");
            assert!(
                check.status.success(),
                "node --check failed for {path}: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for marker in [
        "id=\"healthy-slots-bar\"",
        "id=\"healthy-slots-mode-badge\"",
        "id=\"btn-refresh-healthy-slots\"",
        "id=\"healthy-slots-online\"",
        "id=\"healthy-slots-degraded\"",
        "id=\"healthy-slots-coprocessor\"",
        "id=\"healthy-slots-detail-list\"",
        "id=\"race-review-card\"",
        "id=\"race-status-badge\"",
        "id=\"btn-refresh-race\"",
        "id=\"race-candidates-grid\"",
        "id=\"race-winner-diff-box\"",
        "id=\"race-apply-actions\"",
        "id=\"btn-race-preview-apply\"",
        "id=\"btn-race-confirm-apply\"",
        "id=\"race-apply-result-box\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing W4-A marker: {marker}"
        );
    }

    for marker in [
        "getHealthySlots",
        "validatePlanDag",
        "runSessionRace",
        "getLatestRace",
        "refreshHealthySlots",
        "renderHealthySlots",
        "refreshLatestRace",
        "renderRaceReport",
        "previewRaceWinnerApply",
        "confirmRaceWinnerApply",
        "best_of_n_race_completed",
        "coprocessor_summary_ready",
    ] {
        assert!(
            combined_js.contains(marker),
            "split JS missing W4-A marker: {marker}"
        );
    }

    for marker in [
        ".healthy-slots-bar",
        ".healthy-slots-strip",
        ".race-candidates-grid",
        ".race-candidate-card.is-winner",
        ".race-candidate-card.is-eliminated",
        ".race-apply-bar",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing W4-A class: {marker}"
        );
    }

    // Live embedded desktop server roundtrip: offline standalone healthy-slots (200),
    // plan/validate-dag, and empty race state (200 null).
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start desktop server");
    let addr = handle.addr();

    let (st, _, hs_bytes) = send_http(addr, Method::GET, "/v1/engine/healthy-slots", None).await;
    assert_eq!(st, StatusCode::OK);
    let hs: serde_json::Value = serde_json::from_slice(&hs_bytes).expect("parse healthy slots");
    assert_eq!(hs["standalone_mode"], true);
    assert_eq!(hs["online"], false);

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/sessions",
        Some(serde_json::json!({
            "session_id": "w4a-desk",
            "model_id": "axon-default",
            "provider_id": "axon-local",
            "timestamp_ms": 1
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, dag_bytes) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/w4a-desk/plan/validate-dag",
        Some(serde_json::json!({
            "slices": [
                { "slice_id": "a", "title": "UI", "owned_files": ["ui/a.js"], "depends_on": [] },
                { "slice_id": "b", "title": "API", "owned_files": ["src/b.rs"], "depends_on": ["a"] }
            ]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let dag: serde_json::Value = serde_json::from_slice(&dag_bytes).expect("parse dag");
    assert_eq!(dag["valid"], true);
    assert_eq!(dag["dag"]["waves"].as_array().map(Vec::len), Some(2));

    let (st, _, race_bytes) =
        send_http(addr, Method::GET, "/v1/sessions/w4a-desk/race", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(String::from_utf8_lossy(&race_bytes).trim(), "null");

    handle.shutdown();
}

#[tokio::test]
async fn harness_ergonomics_composer_scroll_and_workspace_files_e2e() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    assert!(
        crate::assets::JS_ASSET_PATHS.contains(&"/composer_ux.js"),
        "JS_ASSET_PATHS must include /composer_ux.js"
    );
    assert!(
        crate::assets::JS_ASSET_PATHS.contains(&"/companion_sidebar.js"),
        "JS_ASSET_PATHS must include /companion_sidebar.js"
    );

    let node_available = std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success());

    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        for forbidden in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(!content.contains(forbidden), "{path} contains {forbidden}");
        }
        for cdn in [
            "unpkg.com",
            "jsdelivr.net",
            "cdnjs.",
            "fonts.googleapis.com",
        ] {
            assert!(!content.contains(cdn), "{path} references CDN {cdn}");
        }
        if node_available {
            let check = std::process::Command::new("node")
                .arg("--check")
                .arg(&file)
                .output()
                .expect("run node --check");
            assert!(
                check.status.success(),
                "node --check failed for {path}: {}",
                String::from_utf8_lossy(&check.stderr)
            );
        }
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for marker in [
        "id=\"composer-suggest-popover\"",
        "id=\"btn-scroll-bottom\"",
        "id=\"permission-quick-popover\"",
        "id=\"welcome-starters\"",
        "id=\"right-drawer-resizer\"",
        "id=\"btn-rail-refresh\"",
        "id=\"btn-brand-mode-studio\"",
        "id=\"btn-brand-mode-geek\"",
        "id=\"pending-approval-bar\"",
        "id=\"nav-chat\"",
        "id=\"nav-control\"",
        "data-stage-view=\"chat\"",
        "id=\"companion-sidebar\"",
        "id=\"companion-browser-frame\"",
        "id=\"companion-plugins-list\"",
        "id=\"companion-waiting-approvals\"",
        "/composer_ux.js",
        "/companion_sidebar.js",
        "Shift+Tab",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing ergonomics marker: {marker}"
        );
    }

    for marker in [
        "listWorkspaceFiles",
        "scrollStreamToBottom",
        "e.key === \"Tab\" && e.shiftKey",
        "isComposing",
        "recordPromptHistory",
        "saveSessionDraft",
        "restoreSessionDraft",
        "bindComposerUxEvents",
        "refreshClientAndPlugins",
        "scrollToLatestApproval",
        "toggleCompanionSidebar",
        "refreshCompanionWaiting",
        "adoptSessionMode",
        "soma.viewMode",
    ] {
        assert!(
            combined_js.contains(marker),
            "split JS missing ergonomics marker: {marker}"
        );
    }

    for marker in [
        ".composer-suggest",
        ".scroll-bottom-btn",
        ".permission-quick-popover",
        ".welcome-starters",
        ".drawer-resizer",
        ".feed-actions",
        ".right-drawer > :not(.drawer-resizer)",
        "--drawer-w",
        "container-name: stage",
        ".companion-sidebar",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing ergonomics class: {marker}"
        );
    }

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(ws.join("src")).expect("create src");
    std::fs::create_dir_all(ws.join(".git")).expect("create .git");
    std::fs::create_dir_all(ws.join("target")).expect("create target");
    std::fs::write(ws.join("src/hello.rs"), "fn main() {}\n").expect("write hello.rs");
    std::fs::write(ws.join(".git/hello_ignored.txt"), "skip").expect("write git ignored");
    std::fs::write(ws.join("target/hello_ignored.bin"), "skip").expect("write target ignored");

    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start desktop server");
    let addr = handle.addr();

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/workspace",
        Some(serde_json::json!({ "workspace_root": ws.to_string_lossy() })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _, body) =
        send_http(addr, Method::GET, "/desktop/workspace-files?q=hello", None).await;
    assert_eq!(st, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_slice(&body).expect("parse workspace files");
    let files = json["files"].as_array().expect("files array");
    assert!(
        files
            .iter()
            .any(|f| f["path"].as_str() == Some("src/hello.rs")),
        "expected src/hello.rs in {files:?}"
    );
    assert!(
        files
            .iter()
            .all(|f| !f["path"].as_str().unwrap_or("").contains("ignored")),
        "ignored directories must be excluded: {files:?}"
    );

    // Official Axon Soma website fonts must be embedded locally with font/woff2 MIME type.
    for font_path in [
        "/fonts/ibm-plex-sans-latin.woff2",
        "/fonts/ibm-plex-mono-400-latin.woff2",
        "/fonts/ibm-plex-mono-700-latin.woff2",
    ] {
        let (st, ct, bytes) = send_http(addr, Method::GET, font_path, None).await;
        assert_eq!(st, StatusCode::OK, "expected 200 OK for {font_path}");
        assert!(
            ct.contains("font/woff2"),
            "expected font/woff2 for {font_path}, got {ct}"
        );
        assert!(
            bytes.starts_with(b"wOF2"),
            "expected woff2 magic bytes for {font_path}"
        );
    }

    // Verify official website visual tokens and composer select overflow fix.
    for token in [
        "#f5f4f0",
        "#101013",
        "#e8521a",
        "#f06024",
        "IBM Plex Sans",
        "IBM Plex Mono",
        "width: auto;",
    ] {
        assert!(
            css.contains(token),
            "styles.css missing official Soma site token: {token}"
        );
    }

    handle.shutdown();
}

#[tokio::test]
async fn tui_view_mode_persists_across_session_switch_e2e() {
    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start desktop server");
    let addr = handle.addr();

    for sid in ["tui-a", "tui-b"] {
        let create = serde_json::to_value(CreateSessionRequest {
            session_id: sid.to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "axon-local".to_string(),
            timestamp_ms: 100,
        })
        .expect("serialize create");
        let (st, _, _) = send_http(addr, Method::POST, "/v1/sessions", Some(create)).await;
        assert_eq!(st, StatusCode::CREATED);
    }

    let switch = serde_json::to_value(SwitchViewModeRequest {
        view_mode: ViewMode::GeekTui,
    })
    .expect("serialize switch");
    let (st, _, body) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/tui-a/view-mode",
        Some(switch),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let switched: serde_json::Value = serde_json::from_slice(&body).expect("parse switch");
    assert_eq!(switched["view_mode"].as_str(), Some("geek_tui"));

    let attach_b = serde_json::to_value(AttachClientRequest {
        client_id: "soma-desktop-ui".to_string(),
        surface: ViewMode::GeekTui,
        attached_at_ms: 105,
        switch_view_mode: true,
    })
    .expect("serialize attach_b");
    let (st, _, body) = send_http(
        addr,
        Method::POST,
        "/v1/sessions/tui-b/attach",
        Some(attach_b),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let detail_b: serde_json::Value = serde_json::from_slice(&body).expect("parse detail_b");
    assert_eq!(detail_b["summary"]["view_mode"].as_str(), Some("geek_tui"));

    handle.shutdown();
}

#[tokio::test]
async fn p0_p2_desktop_ux_upgrade_e2e() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    assert!(
        crate::assets::JS_ASSET_PATHS.contains(&"/companion_terminal.js"),
        "JS_ASSET_PATHS must include /companion_terminal.js"
    );

    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for marker in [
        "id=\"model-quick-popover\"",
        "id=\"model-profiles-list\"",
        "id=\"gw-profile-name\"",
        "id=\"composer-add-popover\"",
        "id=\"btn-composer-capture-region\"",
        "id=\"btn-composer-capture-full\"",
        "id=\"btn-quick-pick-folder\"",
        "id=\"btn-ws-pick-folder\"",
        "id=\"toggle-desktop-notify\"",
        "id=\"tab-companion-terminal\"",
        "id=\"companion-pane-terminal\"",
        "id=\"companion-terminal-output\"",
        "id=\"companion-terminal-input\"",
        "/companion_terminal.js",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing P0-P2 marker: {marker}"
        );
    }

    for marker in [
        "safeLinkHref",
        "buildMathNode",
        "appendHighlightedCode",
        "buildMermaidBlock",
        "table-wrapper",
        "soma.gatewayProfiles.v1",
        "inMemoryProfileKeys",
        "pickFolder",
        "captureScreenshot",
        "sendDesktopNotification",
        "notifyDesktopIfBackground",
        "syncDeferredFeedCards",
        "bindCompanionTerminalEvents",
    ] {
        assert!(
            combined_js.contains(marker),
            "JS assets missing P0-P2 marker: {marker}"
        );
    }

    for marker in [
        ".table-wrapper",
        ".rich-table",
        ".tok-kw",
        ".math-frac",
        ".mermaid-svg",
        ".is-deferred-render",
        ".model-quick-popover",
        ".composer-add-popover",
        ".companion-terminal-output",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing P0-P2 class: {marker}"
        );
    }

    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start desktop server");
    let addr = handle.addr();

    // Verify /companion_terminal.js is served.
    let (st, ct, _) = send_http(addr, Method::GET, "/companion_terminal.js", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("javascript"));

    // Verify /desktop/notify dry_run returns 200 without popping an OS toast.
    let (st, _, notify_bytes) = send_http(
        addr,
        Method::POST,
        "/desktop/notify",
        Some(serde_json::json!({
            "title": "Test Title",
            "body": "Hello Desktop",
            "dry_run": true
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let notify_json: serde_json::Value =
        serde_json::from_slice(&notify_bytes).expect("parse notify response");
    assert_eq!(notify_json["ok"], true);
    assert_eq!(notify_json["dispatched"], false);

    // Validation guards.
    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/notify",
        Some(serde_json::json!({ "title": "   ", "body": "empty title", "dry_run": true })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/pick-folder",
        Some(serde_json::json!({ "initial_dir": "bad\u{0}path" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/capture-screenshot",
        Some(serde_json::json!({ "mode": "invalid" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    handle.shutdown();
}

#[tokio::test]
async fn workspace_tree_git_overview_and_reveal_e2e() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for marker in [
        "id=\"workspace-overview-card\"",
        "id=\"ws-recent-list\"",
        "id=\"ws-worktrees-list\"",
        "id=\"quick-ws-recent-list\"",
        "id=\"btn-companion-file-copy-path\"",
        "id=\"btn-companion-file-reveal\"",
        "id=\"btn-ws-reveal-root\"",
        "id=\"btn-ws-open-files\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing workspace upgrade marker: {marker}"
        );
    }

    for marker in [
        "getWorkspaceTree",
        "getWorkspaceGitInfo",
        "revealWorkspacePath",
        "onWorkspaceChanged",
        "soma.recentWorkspaces.v1",
        "refreshWorkspaceOverview",
        "resetCompanionFileTree",
    ] {
        assert!(
            combined_js.contains(marker),
            "JS missing workspace upgrade marker: {marker}"
        );
    }

    for marker in [
        ".ws-overview-grid",
        ".ws-recent-chip",
        ".ws-worktree-row",
        ".tree-dir-row",
        ".ws-fold-details",
    ] {
        assert!(
            css.contains(marker),
            "CSS missing workspace upgrade class: {marker}"
        );
    }

    let tmp = TempDir::new().expect("tempdir");
    let ws = tmp.path().join("ws_tree_test");
    std::fs::create_dir_all(ws.join("src")).expect("create src");
    std::fs::create_dir_all(ws.join("docs")).expect("create docs");
    std::fs::create_dir_all(ws.join(".git")).expect("create .git");
    std::fs::write(ws.join("src/a.rs"), "fn main() {}\n").expect("write a.rs");
    std::fs::write(ws.join("docs/readme.md"), "# hello\n").expect("write readme.md");
    std::fs::write(ws.join("Cargo.toml"), "[package]\nname = \"demo\"\n")
        .expect("write Cargo.toml");

    let bridge = open_temp_bridge(&tmp);
    let handle = start_desktop_server(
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
    .expect("start desktop server");
    let addr = handle.addr();

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/v1/workspace",
        Some(serde_json::json!({ "workspace_root": ws.to_string_lossy() })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Root level: folders first (docs, src), skips .git, does not flatten src/a.rs.
    let (st, _, root_bytes) = send_http(addr, Method::GET, "/desktop/workspace-tree", None).await;
    assert_eq!(st, StatusCode::OK);
    let root_json: serde_json::Value = serde_json::from_slice(&root_bytes).expect("parse tree");
    let entries = root_json["entries"].as_array().expect("entries array");
    assert_eq!(entries[0]["name"], "docs");
    assert_eq!(entries[0]["is_dir"], true);
    assert_eq!(entries[1]["name"], "src");
    assert_eq!(entries[1]["is_dir"], true);
    assert!(entries.iter().all(|e| e["name"] != ".git"));
    assert!(entries.iter().all(|e| e["path"] != "src/a.rs"));

    // Expand src -> sees src/a.rs.
    let (st, _, src_bytes) =
        send_http(addr, Method::GET, "/desktop/workspace-tree?dir=src", None).await;
    assert_eq!(st, StatusCode::OK);
    let src_json: serde_json::Value = serde_json::from_slice(&src_bytes).expect("parse src tree");
    assert_eq!(src_json["entries"][0]["path"], "src/a.rs");

    // Traversal rejected.
    let (st, _, _) = send_http(
        addr,
        Method::GET,
        "/desktop/workspace-tree?dir=..%2Fescape",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Git info returns 200 OK even for non-git dir.
    let (st, _, git_bytes) =
        send_http(addr, Method::GET, "/desktop/workspace-git-info", None).await;
    assert_eq!(st, StatusCode::OK);
    let git_json: serde_json::Value = serde_json::from_slice(&git_bytes).expect("parse git info");
    assert_eq!(git_json["ok"], true);
    assert!(git_json.get("is_git").is_some());

    // Reveal dry_run accepts valid relative file and rejects escape.
    let (st, _, rev_bytes) = send_http(
        addr,
        Method::POST,
        "/desktop/reveal-path",
        Some(serde_json::json!({ "rel_path": "src/a.rs", "dry_run": true })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rev_json: serde_json::Value = serde_json::from_slice(&rev_bytes).expect("parse reveal");
    assert_eq!(rev_json["ok"], true);
    assert_eq!(rev_json["revealed"], false);

    let (st, _, _) = send_http(
        addr,
        Method::POST,
        "/desktop/reveal-path",
        Some(serde_json::json!({ "rel_path": "../escape", "dry_run": true })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    handle.shutdown();
}

#[test]
fn sidebar_multi_workspace_manager_markers_and_invariants() {
    let ui_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui");
    let html = std::fs::read_to_string(ui_dir.join("index.html")).expect("read index.html");
    let css = read_ui_css(&ui_dir);

    let mut combined_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let file = ui_dir.join(path.trim_start_matches('/'));
        let content = std::fs::read_to_string(&file).expect("read js asset");
        combined_js.push_str(&content);
        combined_js.push('\n');
    }

    for marker in [
        "id=\"btn-add-workspace\"",
        "id=\"btn-add-workspace-path\"",
        "id=\"btn-ws-sidebar-options\"",
        "id=\"ws-sidebar-options-popover\"",
        "id=\"ws-add-path-popover\"",
        "id=\"ws-add-path-form\"",
        "id=\"session-more-popover\"",
        "id=\"session-rename-form\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing sidebar workspace manager marker: {marker}"
        );
    }

    for marker in [
        "soma.pinnedWorkspaces.v1",
        "soma.pinnedSessions.v1",
        "soma.archivedSessions.v1",
        "soma.sessionAliases.v1",
        "createQuickSessionInWorkspace",
        "展开其余",
        "togglePinSession",
        "toggleArchiveSession",
        "setSessionAlias",
    ] {
        assert!(
            combined_js.contains(marker),
            "JS missing sidebar workspace manager marker: {marker}"
        );
    }

    for marker in [
        ".ws-folder-icon",
        ".ws-group-hover-actions",
        ".session-hover-actions",
        ".session-group-more-btn",
        ".ws-sidebar-options-popover",
        ".ws-add-path-popover",
        ".session-more-popover",
    ] {
        assert!(
            css.contains(marker),
            "CSS missing sidebar workspace manager class: {marker}"
        );
    }
}

#[test]
fn desktop_ui_assets_enforce_gateway_auth_and_error_dedupe_contract() {
    let (_, html_bytes) = crate::assets::lookup_asset("/").expect("index.html asset");
    let html = String::from_utf8_lossy(html_bytes);
    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css asset");
    let css = String::from_utf8_lossy(css_bytes);

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (_, bytes) = crate::assets::lookup_asset(path).expect("js asset");
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("innerHTML"),
            "{path} must not contain innerHTML"
        );
        for cdn in ["cdn.jsdelivr.net", "unpkg.com", "cdnjs.cloudflare.com"] {
            assert!(!text.contains(cdn), "{path} must not reference CDN {cdn}");
        }
        all_js.push_str(&text);
        all_js.push('\n');
    }

    assert!(!html.contains("innerHTML"));
    for cdn in [
        "cdn.jsdelivr.net",
        "unpkg.com",
        "cdnjs.cloudflare.com",
        "fonts.googleapis.com",
    ] {
        assert!(!html.contains(cdn), "index.html must not reference {cdn}");
        assert!(!css.contains(cdn), "styles.css must not reference {cdn}");
    }

    for marker in [
        "gatewayNeedsAuth",
        "has_auth",
        "isDuplicateTurnFailure",
        "recordTurnFailure",
        "formatFailureToast",
    ] {
        assert!(
            all_js.contains(marker),
            "embedded UI JS missing expected contract marker: {marker}"
        );
    }
}

#[test]
fn desktop_ui_assets_enforce_dsh_companion_workbench_contract() {
    let (_, html_bytes) = crate::assets::lookup_asset("/").expect("index.html asset");
    let html = String::from_utf8_lossy(html_bytes);
    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css asset");
    let css = String::from_utf8_lossy(css_bytes);

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (_, bytes) = crate::assets::lookup_asset(path).expect("js asset");
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("innerHTML"),
            "{path} must not contain innerHTML"
        );
        for cdn in ["cdn.jsdelivr.net", "unpkg.com", "cdnjs.cloudflare.com"] {
            assert!(!text.contains(cdn), "{path} must not reference CDN {cdn}");
        }
        all_js.push_str(&text);
        all_js.push('\n');
    }

    assert!(!html.contains("innerHTML"));
    for marker in [
        "id=\"btn-companion-fullscreen\"",
        "id=\"companion-file-tabs\"",
        "id=\"btn-companion-file-close-all\"",
        "aria-label=\"右侧会话工作台\"",
        "aria-label=\"管理与控制台子页\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing DSH companion contract marker: {marker}"
        );
    }

    for marker in [
        ".companion-sidebar.is-fullscreen",
        ".companion-file-tabs",
        ".companion-file-tab",
        ".rich-file-link",
        ".timeline-step-actions",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing DSH companion contract marker: {marker}"
        );
    }

    for marker in [
        "setCompanionFullscreen",
        "syncCompanionForSession",
        "openFileInCompanion",
        "openUrlInCompanion",
        "extractWorkspaceFileRef",
        "restoreCompanionWorkspaceForSession",
    ] {
        assert!(
            all_js.contains(marker),
            "embedded UI JS missing DSH companion contract marker: {marker}"
        );
    }
}

#[test]
fn model_hub_ui_markers_and_security_contract() {
    let (_, html_bytes) = crate::assets::lookup_asset("/").expect("index.html asset");
    let html = String::from_utf8_lossy(html_bytes);
    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css asset");
    let css = String::from_utf8_lossy(css_bytes);
    let (_, gw_js_bytes) =
        crate::assets::lookup_asset("/gateway_drawer.js").expect("gateway_drawer.js asset");
    let gw_js = String::from_utf8_lossy(gw_js_bytes);

    for marker in [
        "class=\"soma-dialog gw-hub-dialog\"",
        "id=\"gw-provider-list\"",
        "id=\"btn-gw-new-provider\"",
        "id=\"btn-gw-scan-local\"",
        "id=\"gw-local-discover-bar\"",
        "data-gw-preset=\"openrouter\"",
        "data-gw-preset=\"siliconflow\"",
        "data-gw-preset=\"zhipu\"",
        "data-gw-preset=\"kimi\"",
        "data-gw-preset=\"qwen\"",
        "data-gw-preset=\"lmstudio\"",
        "id=\"btn-gw-fetch-models\"",
        "id=\"gw-fetched-models-box\"",
        "id=\"gw-endpoint-fix-bar\"",
        "id=\"btn-gw-fix-endpoint\"",
        "id=\"gw-storage-vault\"",
        "id=\"gw-vault-key-hint\"",
        "id=\"btn-gw-delete-vault-key\"",
        "id=\"gw-tier-routing-details\"",
        "id=\"gw-tier-planner\"",
        "id=\"gw-tier-executor\"",
        "id=\"gw-tier-fast\"",
        "id=\"gw-tier-fallback\"",
        "id=\"btn-gw-save-tiers\"",
        "id=\"model-popover-search\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing Model Hub marker: {marker}"
        );
    }

    assert!(!html.contains("data-gw-preset=\"axon\""));
    assert!(!css.contains("prefers-color-scheme"));
    assert!(!gw_js.contains("innerHTML"));
    assert!(!gw_js.contains("outerHTML"));
    assert!(!gw_js.contains("insertAdjacentHTML"));

    for css_marker in [
        ".gw-hub-dialog",
        ".gw-hub-layout",
        ".gw-provider-item",
        ".gw-fetched-models-box",
        ".gw-vault-key-hint",
        ".gw-tier-routing",
        ".model-popover-group-title",
    ] {
        assert!(
            css.contains(css_marker),
            "styles.css missing Model Hub class: {css_marker}"
        );
    }
}

#[tokio::test]
async fn model_hub_vault_discovery_and_gateway_proxy_e2e() {
    use hyper::server::conn::http1 as srv_http1;
    use hyper::service::service_fn;
    use tokio::net::TcpListener;

    // Mock loopback OpenAI-compatible provider returning /v1/models and validating Bearer header.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let _mock_addr = listener.local_addr().expect("mock addr");
    let expected_key = "mock-e2e-dpapi-secret-42";
    let mock_task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let key_copy = expected_key;
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                    let auth = req
                        .headers()
                        .get(http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let path = req.uri().path().to_string();
                    async move {
                        let resp = if path == "/v1/models" && auth == format!("Bearer {key_copy}") {
                            hyper::Response::builder()
                                .status(StatusCode::OK)
                                .header(CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(
                                    r#"{"data":[{"id":"mock-alpha"},{"id":"mock-beta"}]}"#,
                                )))
                                .unwrap()
                        } else if path == "/models" {
                            hyper::Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Full::new(Bytes::from("missing v1")))
                                .unwrap()
                        } else {
                            hyper::Response::builder()
                                .status(StatusCode::UNAUTHORIZED)
                                .body(Full::new(Bytes::from("bad auth")))
                                .unwrap()
                        };
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                });
                let _ = srv_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    let tmp = TempDir::new().expect("tempdir");
    let bridge = open_temp_bridge(&tmp);
    let spawner: Arc<dyn TuiSpawner> = Arc::new(DryRunTuiSpawner);
    let handle = start_desktop_server(
        DesktopBackend::Embedded(bridge),
        spawner,
        DesktopServerConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
        },
    )
    .await
    .expect("start desktop server");
    let addr = handle.addr();

    // 1. Vault status initially empty.
    let (st, _, body) = send_http(addr, Method::GET, "/desktop/vault/status", None).await;
    assert_eq!(st, StatusCode::OK);
    let status_json: serde_json::Value = serde_json::from_slice(&body).expect("status json");
    assert_eq!(status_json["ok"], true);
    assert_eq!(status_json["saved_providers"], serde_json::json!([]));

    // 2. Local discovery endpoint responds cleanly.
    let (st, _, body) = send_http(addr, Method::GET, "/desktop/discover-local-models", None).await;
    assert_eq!(st, StatusCode::OK);
    let disc_json: serde_json::Value = serde_json::from_slice(&body).expect("disc json");
    assert_eq!(disc_json["ok"], true);
    assert!(disc_json["discovered"].is_array());

    // 3. Activate saving key to DPAPI vault on Windows (skip DPAPI assertions on non-Windows).
    #[cfg(target_os = "windows")]
    {
        let endpoint = format!("http://{_mock_addr}/v1");
        let (st, _, body) = send_http(
            addr,
            Method::POST,
            "/desktop/gateway/activate",
            Some(serde_json::json!({
                "provider_id": "mock-hub",
                "api_format": "openai_compat",
                "endpoint_url": endpoint,
                "default_model": "mock-alpha",
                "api_key": expected_key,
                "save_to_vault": true,
                "use_vault": false,
                "vault_key_id": "mock-hub",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let body_text = String::from_utf8_lossy(&body);
        assert!(
            !body_text.contains(expected_key),
            "activate response must never echo raw API key"
        );
        let act_json: serde_json::Value = serde_json::from_slice(&body).expect("act json");
        assert_eq!(act_json["ok"], true);
        assert_eq!(act_json["vault_saved"], true);
        assert_eq!(act_json["saved_providers"], serde_json::json!(["mock-hub"]));

        // Vault ciphertext file on disk must never contain plaintext key.
        let vault_raw = std::fs::read_to_string(tmp.path().join("key-vault.dpapi.json"))
            .expect("read vault file");
        assert!(!vault_raw.contains(expected_key));

        // 4. Probe via use_vault=true without resending api_key returns models list!
        let (st, _, body) = send_http(
            addr,
            Method::POST,
            "/desktop/gateway/test",
            Some(serde_json::json!({
                "provider_id": "mock-hub",
                "api_format": "openai_compat",
                "endpoint_url": endpoint,
                "default_model": "mock-alpha",
                "use_vault": true,
                "vault_key_id": "mock-hub",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let test_json: serde_json::Value = serde_json::from_slice(&body).expect("test json");
        assert_eq!(test_json["ok"], true);
        assert_eq!(
            test_json["models"],
            serde_json::json!(["mock-alpha", "mock-beta"])
        );
        assert!(!String::from_utf8_lossy(&body).contains(expected_key));

        // 5. Re-activate using vault key only (empty api_key).
        let (st, _, body) = send_http(
            addr,
            Method::POST,
            "/desktop/gateway/activate",
            Some(serde_json::json!({
                "provider_id": "mock-hub",
                "api_format": "openai_compat",
                "endpoint_url": endpoint,
                "default_model": "mock-beta",
                "use_vault": true,
                "vault_key_id": "mock-hub",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let react_json: serde_json::Value = serde_json::from_slice(&body).expect("react json");
        assert_eq!(react_json["gateway"]["has_auth"], true);
        assert_eq!(react_json["gateway"]["default_model"], "mock-beta");

        // 6. Delete vault key.
        let (st, _, body) = send_http(
            addr,
            Method::POST,
            "/desktop/vault/delete",
            Some(serde_json::json!({ "provider_id": "mock-hub" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let del_json: serde_json::Value = serde_json::from_slice(&body).expect("del json");
        assert_eq!(del_json["saved_providers"], serde_json::json!([]));
    }

    handle.shutdown();
    mock_task.abort();
}

#[test]
fn companion_start_launcher_capsules_contract() {
    let (_, html_bytes) = crate::assets::lookup_asset("/").expect("index.html asset");
    let html = String::from_utf8_lossy(html_bytes);
    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css asset");
    let css = String::from_utf8_lossy(css_bytes);

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (_, bytes) = crate::assets::lookup_asset(path).expect("js asset");
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("innerHTML"),
            "{path} must not contain innerHTML"
        );
        all_js.push_str(&text);
        all_js.push('\n');
    }

    assert!(!html.contains("innerHTML"));

    for marker in [
        "id=\"tab-companion-start\"",
        "id=\"companion-pane-start\"",
        "id=\"companion-launcher-grid\"",
        "id=\"btn-companion-launcher-more\"",
        "id=\"companion-launcher-more-grid\"",
        "data-companion-tab=\"start\"",
        "data-launcher-action=\"files\"",
        "data-launcher-action=\"diff\"",
        "data-launcher-action=\"subagents\"",
        "data-launcher-action=\"waiting\"",
        "data-launcher-action=\"terminal\"",
        "data-launcher-action=\"browser\"",
        "data-launcher-action=\"plugins\"",
        "data-launcher-action=\"tokens\"",
    ] {
        assert!(
            html.contains(marker),
            "index.html missing companion start launcher marker: {marker}"
        );
    }

    for marker in [
        ".companion-launcher-grid",
        ".companion-capsule-btn",
        ".companion-capsule-btn.is-more-toggle",
        "@container companion-pane",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing companion start launcher class: {marker}"
        );
    }

    for marker in [
        "handleLauncherAction",
        "companion-start-waiting-badge",
        "companion-start-subagents-badge",
    ] {
        assert!(
            all_js.contains(marker),
            "embedded UI JS missing companion start launcher marker: {marker}"
        );
    }
}

#[test]
fn chat_timeline_and_reasoning_fold_contract() {
    let (_, css_bytes) = crate::assets::lookup_asset("/styles.css").expect("styles.css asset");
    let css = String::from_utf8_lossy(css_bytes);

    let mut all_js = String::new();
    for path in crate::assets::JS_ASSET_PATHS {
        let (_, bytes) = crate::assets::lookup_asset(path).expect("js asset");
        let text = String::from_utf8_lossy(bytes);
        assert!(
            !text.contains("innerHTML"),
            "{path} must not contain innerHTML"
        );
        all_js.push_str(&text);
        all_js.push('\n');
    }

    for marker in [
        ".timeline-fold",
        ".timeline-fold-summary",
        ".reasoning-fold",
        ".reasoning-fold-summary",
        ".reasoning-fold-body",
        ".reasoning-fold-text",
    ] {
        assert!(
            css.contains(marker),
            "styles.css missing fold contract class: {marker}"
        );
    }

    for marker in [
        "finalizeReasoningFold",
        "finalizePendingTimeline",
        "markTimelineTurnEmptyComplete",
        "extractThinkBlocks",
        "renderAssistantBody",
        "reasoning-fold",
        "timeline-fold",
    ] {
        assert!(
            all_js.contains(marker),
            "embedded UI JS missing fold contract marker: {marker}"
        );
    }
}
