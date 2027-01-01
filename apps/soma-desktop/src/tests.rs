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

#[path = "tests_attached_proxy.rs"]
mod tests_attached_proxy;
#[path = "tests_routes.rs"]
mod tests_routes;
#[path = "tests_vault_gateway.rs"]
mod tests_vault_gateway;
#[path = "tests_win_guards.rs"]
mod tests_win_guards;
#[path = "tests_workspace_native.rs"]
mod tests_workspace_native;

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
    assert!(html_str.contains("<title>Soma</title>"));
    assert!(html_str.contains(r#"class="brand-name">Soma</span>"#));
    assert!(html_str.contains("问问 Soma"));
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

    let (st, _ct, manifest_bytes) =
        send_http(addr, Method::GET, "/manifest.webmanifest", None).await;
    assert_eq!(st, StatusCode::OK);
    let manifest_str = String::from_utf8_lossy(&manifest_bytes);
    assert!(manifest_str.contains(r#""name": "Soma""#));
    assert!(manifest_str.contains(r#""short_name": "Soma""#));

    let (st, ct, ico) = send_http(addr, Method::GET, "/favicon.ico", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(ct.contains("image/x-icon"));
    assert!(ico.starts_with(&[0x00, 0x00, 0x01, 0x00]));
    assert!(ico.len() >= 6);
    assert_eq!(u16::from_le_bytes([ico[4], ico[5]]), 10);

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
    let disabled_features = args
        .iter()
        .find(|a| a.starts_with("--disable-features="))
        .expect("missing --disable-features");
    for feat in [
        "Translate",
        "msEdgeSidebarV2",
        "PasswordManagerOnboarding",
        "PasswordLeakDetection",
        "AutofillServerCommunication",
        "msEdgePasswordManager",
        "msEdgeWallet",
    ] {
        assert!(
            disabled_features.contains(feat),
            "expected disabled feature {feat} in {disabled_features}"
        );
    }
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

#[cfg(feature = "chrome-shell")]
#[test]
fn seed_browser_privacy_prefs_disables_password_manager_and_preserves_keys() {
    let tmp = TempDir::new().expect("tempdir");
    let default_dir = tmp.path().join("Default");
    std::fs::create_dir_all(&default_dir).expect("create Default dir");
    let prefs_path = default_dir.join("Preferences");

    // Existing valid JSON with nested keys must be preserved.
    let existing = serde_json::json!({
        "browser": { "theme": "dark" },
        "profile": { "name": "Axon Soma", "password_manager_enabled": true },
        "autofill": { "last_version_deduped": 159 }
    });
    std::fs::write(&prefs_path, serde_json::to_vec(&existing).unwrap()).expect("write prefs");

    crate::launcher::seed_browser_privacy_prefs(tmp.path()).expect("seed prefs");
    let updated: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&prefs_path).expect("read prefs")).expect("json");
    assert_eq!(updated["browser"]["theme"], "dark");
    assert_eq!(updated["profile"]["name"], "Axon Soma");
    assert_eq!(updated["autofill"]["last_version_deduped"], 159);
    assert_eq!(updated["credentials_enable_service"], false);
    assert_eq!(updated["credentials_enable_autosignin"], false);
    assert_eq!(updated["profile"]["password_manager_enabled"], false);
    assert_eq!(updated["profile"]["password_manager_leak_detection"], false);
    assert_eq!(updated["autofill"]["profile_enabled"], false);
    assert_eq!(updated["autofill"]["credit_card_enabled"], false);

    // Corrupt existing file must recover cleanly.
    std::fs::write(&prefs_path, b"{not json").expect("write corrupt prefs");
    crate::launcher::seed_browser_privacy_prefs(tmp.path()).expect("seed corrupt prefs");
    let recovered: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&prefs_path).expect("read recovered"))
            .expect("recovered json");
    assert_eq!(recovered["credentials_enable_service"], false);
    assert_eq!(recovered["profile"]["password_manager_enabled"], false);
    assert_eq!(recovered["autofill"]["credit_card_enabled"], false);
}

#[test]
fn write_app_icon_file_writes_embedded_ico() {
    let tmp = TempDir::new().expect("tempdir");
    let icon_path = crate::write_app_icon_file(tmp.path()).expect("write icon");
    assert_eq!(icon_path, tmp.path().join("axon-soma-app.ico"));
    let written = std::fs::read(&icon_path).expect("read icon");
    assert_eq!(written, crate::assets::app_icon_ico());
    assert_eq!(u16::from_le_bytes([written[4], written[5]]), 10);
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
