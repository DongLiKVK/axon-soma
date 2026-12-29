#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axon_budget::BudgetLimits;
use axon_protocol::context_meter::ContextOccupancyBreakdown;
use http::header::CONTENT_TYPE;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_core::model_profile::ModelProfileV1;
use soma_core::{
    BridgeConfig, BridgeServerConfig, BridgeServerHandle, ConfigureGatewayRequest,
    CreateSessionRequest, DEFAULT_CONTEXT_WINDOW_TOKENS, GatewayApiFormat, PermissionMode,
    SessionBridge, start_bridge_server,
};
use tempfile::{TempDir, tempdir};

fn is_cmd_exe() -> bool {
    #[cfg(windows)]
    {
        matches!(
            soma_core::sandbox::detect_windows_shell(),
            soma_core::sandbox::WindowsShellBackend::CmdExe
        )
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn line_ending() -> &'static str {
    if is_cmd_exe() { "\r\n" } else { "\n" }
}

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

async fn poll_until_contains(
    base_url: &str,
    session_id: &str,
    offset: &mut u64,
    needle: &str,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    let mut collected = String::new();
    while Instant::now() < deadline {
        let path = format!("/v1/sessions/{session_id}/terminal/poll?offset={}", *offset);
        let (status, val) = http_json(base_url, Method::GET, &path, None).await;
        assert_eq!(status, StatusCode::OK, "poll failed: {val}");
        if let Some(next) = val.get("next_offset").and_then(Value::as_u64) {
            *offset = next;
        }
        if let Some(chunk) = val.get("data").and_then(Value::as_str) {
            collected.push_str(chunk);
        }
        if collected.contains(needle) {
            return collected;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!(
        "timed out waiting for {:?} in HTTP terminal output; got: {:?}",
        needle, collected
    );
}

#[tokio::test]
async fn context_meter_returns_valid_breakdown_and_respects_model_profile() {
    let (_tmp, bridge, server) = spawn_test_server().await;

    // Unknown model falls back to DEFAULT_CONTEXT_WINDOW_TOKENS (128_000).
    let unknown_sid = "w2c-ctx-unknown";
    bridge
        .create_session(CreateSessionRequest {
            session_id: unknown_sid.to_string(),
            model_id: "custom-unknown-model".to_string(),
            provider_id: "custom".to_string(),
            timestamp_ms: 1_699_999_999_999,
        })
        .expect("create unknown session");
    let unknown_path = format!("/v1/sessions/{unknown_sid}/context-meter");
    let (u_status, u_val) = http_json(&server.base_url(), Method::GET, &unknown_path, None).await;
    assert_eq!(
        u_status,
        StatusCode::OK,
        "unknown context-meter response: {u_val}"
    );
    let u_breakdown: ContextOccupancyBreakdown =
        serde_json::from_value(u_val).expect("deserialize unknown breakdown");
    assert_eq!(
        u_breakdown.context_window_tokens,
        DEFAULT_CONTEXT_WINDOW_TOKENS
    );

    // Known model (o3-mini) auto-detects 200_000 without a manual profile.
    let sid = "w2c-ctx-session";
    bridge
        .create_session(CreateSessionRequest {
            session_id: sid.to_string(),
            model_id: "o3-mini".to_string(),
            provider_id: "openai".to_string(),
            timestamp_ms: 1_700_000_000_000,
        })
        .expect("create session");

    let path = format!("/v1/sessions/{sid}/context-meter");
    let (status, val) = http_json(&server.base_url(), Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "context-meter response: {val}");

    let breakdown: ContextOccupancyBreakdown =
        serde_json::from_value(val).expect("deserialize ContextOccupancyBreakdown");
    assert_eq!(breakdown.context_window_tokens, 200_000);
    assert!(breakdown.occupancy_pct >= 0.0);
    assert_eq!(breakdown.used_tokens, 0);
    assert!(!breakdown.compaction_recommended);

    // Save a custom ModelProfileV1 override and verify context-meter picks it up.
    let mut cfg = bridge.config_view().config;
    cfg.model_profiles.push(ModelProfileV1 {
        provider_id: "openai".to_string(),
        model_id: "o3-mini".to_string(),
        reasoning_effort: None,
        context_window_tokens: Some(271_360),
        extra_headers: BTreeMap::new(),
        proxy_url: None,
    });
    bridge.save_config(cfg).expect("save config with profile");

    let (status2, val2) = http_json(&server.base_url(), Method::GET, &path, None).await;
    assert_eq!(status2, StatusCode::OK, "context-meter response 2: {val2}");
    let breakdown2: ContextOccupancyBreakdown =
        serde_json::from_value(val2).expect("deserialize updated breakdown");
    assert_eq!(breakdown2.context_window_tokens, 271_360);
    assert!(breakdown2.occupancy_pct >= 0.0);

    server.shutdown();
}

#[tokio::test]
async fn context_meter_resolves_placeholder_session_from_active_gateway() {
    let (_tmp, bridge, server) = spawn_test_server().await;
    let sid = "w2c-ctx-studio-placeholder";
    bridge
        .create_session(CreateSessionRequest {
            session_id: sid.to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "axon-local".to_string(),
            timestamp_ms: 1_700_000_000_100,
        })
        .expect("create placeholder session");

    bridge
        .configure_gateway(ConfigureGatewayRequest {
            clear: false,
            provider_id: Some("openrouter".to_string()),
            endpoint_url: Some("https://openrouter.example/api/v1".to_string()),
            default_model: Some("openai/gpt-5.4".to_string()),
            api_format: GatewayApiFormat::OpenaiCompat,
            ..Default::default()
        })
        .expect("configure gateway");

    let path = format!("/v1/sessions/{sid}/context-meter");
    let (status, val) = http_json(&server.base_url(), Method::GET, &path, None).await;
    assert_eq!(status, StatusCode::OK, "placeholder context-meter: {val}");
    let auto_breakdown: ContextOccupancyBreakdown =
        serde_json::from_value(val).expect("deserialize auto breakdown");
    assert_eq!(auto_breakdown.context_window_tokens, 400_000);

    // Explicit user override for (gateway.provider_id, gateway.default_model) wins.
    let mut cfg = bridge.config_view().config;
    cfg.model_profiles.push(ModelProfileV1 {
        provider_id: "openrouter".to_string(),
        model_id: "openai/gpt-5.4".to_string(),
        reasoning_effort: None,
        context_window_tokens: Some(271_360),
        extra_headers: BTreeMap::new(),
        proxy_url: None,
    });
    bridge.save_config(cfg).expect("save override profile");

    let (status2, val2) = http_json(&server.base_url(), Method::GET, &path, None).await;
    assert_eq!(status2, StatusCode::OK, "placeholder override: {val2}");
    let override_breakdown: ContextOccupancyBreakdown =
        serde_json::from_value(val2).expect("deserialize override breakdown");
    assert_eq!(override_breakdown.context_window_tokens, 271_360);

    server.shutdown();
}

#[tokio::test]
async fn terminal_http_write_poll_resize_and_close_roundtrip() {
    let (tmp, bridge, server) = spawn_test_server().await;
    let subdir = tmp.path().join("workspace").join("w2c_persist_dir");
    std::fs::create_dir_all(&subdir).expect("create subdir");

    let sid = "w2c-term-http";
    bridge
        .create_session(CreateSessionRequest {
            session_id: sid.to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "axon-local".to_string(),
            timestamp_ms: 1_700_000_000_001,
        })
        .expect("create session");

    let base = server.base_url();
    let nl = line_ending();
    let marker = "W2C_HTTP_ECHO_MARKER_7391";

    // Write echo + cd command.
    let (w_status, w_val) = http_json(
        &base,
        Method::POST,
        &format!("/v1/sessions/{sid}/terminal/write"),
        Some(json!({
            "data": format!("echo {marker}{nl}cd w2c_persist_dir{nl}echo CD_OK_1{nl}"),
            "cols": 120,
            "rows": 36
        })),
    )
    .await;
    assert_eq!(w_status, StatusCode::OK, "terminal write failed: {w_val}");
    assert_eq!(w_val.get("ok").and_then(Value::as_bool), Some(true));

    let mut offset = 0u64;
    let out1 =
        poll_until_contains(&base, sid, &mut offset, "CD_OK_1", Duration::from_secs(10)).await;
    assert!(
        out1.contains(marker),
        "expected marker {marker:?} in output: {out1:?}"
    );

    // Resize terminal over HTTP.
    let (r_status, r_val) = http_json(
        &base,
        Method::POST,
        &format!("/v1/sessions/{sid}/terminal/resize"),
        Some(json!({ "cols": 140, "rows": 40 })),
    )
    .await;
    assert_eq!(r_status, StatusCode::OK, "terminal resize failed: {r_val}");
    assert_eq!(r_val.get("ok").and_then(Value::as_bool), Some(true));

    // Verify persistent cwd across separate HTTP write calls.
    let pwd_cmd = if is_cmd_exe() {
        format!("cd{nl}echo PWD_OK_2{nl}")
    } else {
        format!("pwd{nl}echo PWD_OK_2{nl}")
    };
    let (w2_status, w2_val) = http_json(
        &base,
        Method::POST,
        &format!("/v1/sessions/{sid}/terminal/write"),
        Some(json!({ "data": pwd_cmd })),
    )
    .await;
    assert_eq!(w2_status, StatusCode::OK, "second write failed: {w2_val}");

    let out2 =
        poll_until_contains(&base, sid, &mut offset, "PWD_OK_2", Duration::from_secs(10)).await;
    assert!(
        out2.to_ascii_lowercase().contains("w2c_persist_dir"),
        "expected persistent cwd to contain w2c_persist_dir, got: {out2:?}"
    );

    // Close terminal cleanly over HTTP.
    let (c_status, c_val) = http_json(
        &base,
        Method::POST,
        &format!("/v1/sessions/{sid}/terminal/close"),
        Some(json!({})),
    )
    .await;
    assert_eq!(c_status, StatusCode::OK, "terminal close failed: {c_val}");
    assert_eq!(c_val.get("ok").and_then(Value::as_bool), Some(true));

    server.shutdown();
}

#[tokio::test]
async fn plan_only_session_rejects_terminal_write_with_400() {
    let (_tmp, bridge, server) = spawn_test_server().await;
    let sid = "w2c-plan-only";
    bridge
        .create_session(CreateSessionRequest {
            session_id: sid.to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "axon-local".to_string(),
            timestamp_ms: 1_700_000_000_002,
        })
        .expect("create session");
    bridge
        .set_permission_mode(sid, PermissionMode::PlanOnly)
        .expect("set plan_only");

    let (status, val) = http_json(
        &server.base_url(),
        Method::POST,
        &format!("/v1/sessions/{sid}/terminal/write"),
        Some(json!({ "data": "echo SHOULD_NOT_RUN\n" })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "expected 400 for PlanOnly terminal write, got {status}: {val}"
    );
    let err_msg = val
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    assert!(
        err_msg.contains("plan_only"),
        "expected plan_only error message, got: {val}"
    );

    server.shutdown();
}

#[tokio::test]
async fn todos_and_ask_user_endpoints_return_200_valid_json() {
    let (_tmp, bridge, server) = spawn_test_server().await;
    let sid = "w2c-todos-ask";
    bridge
        .create_session(CreateSessionRequest {
            session_id: sid.to_string(),
            model_id: "axon-default".to_string(),
            provider_id: "axon-local".to_string(),
            timestamp_ms: 1_700_000_000_003,
        })
        .expect("create session");

    let base = server.base_url();

    let (t_status, t_val) = http_json(
        &base,
        Method::GET,
        &format!("/v1/sessions/{sid}/todos"),
        None,
    )
    .await;
    assert_eq!(t_status, StatusCode::OK, "todos failed: {t_val}");
    assert!(t_val.is_array(), "expected todos JSON array, got: {t_val}");

    let (q_status, q_val) = http_json(
        &base,
        Method::GET,
        &format!("/v1/sessions/{sid}/ask-user"),
        None,
    )
    .await;
    assert_eq!(q_status, StatusCode::OK, "ask-user failed: {q_val}");
    assert!(
        q_val.is_null() || q_val.is_object(),
        "expected ask-user JSON null or object, got: {q_val}"
    );

    server.shutdown();
}
