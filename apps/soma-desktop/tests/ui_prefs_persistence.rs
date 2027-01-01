use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use http::header::{CONTENT_TYPE, HOST};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use soma_desktop::security::DesktopSecurity;
use soma_desktop::{
    DesktopBackend, DesktopError, DesktopServerConfig, DesktopServerHandle, OpenTuiResponse,
    TOKEN_HEADER_NAME, TuiSpawner, WINDOW_EVENT_MAX_BODY_BYTES, start_desktop_server,
};
use tempfile::TempDir;
use tokio::net::TcpStream;
use url::Url;

#[derive(Debug)]
struct NoopTuiSpawner;

impl TuiSpawner for NoopTuiSpawner {
    fn spawn_tui(
        &self,
        bridge_url: &str,
        session_id: &str,
    ) -> Result<OpenTuiResponse, DesktopError> {
        Ok(OpenTuiResponse {
            ok: true,
            session_id: session_id.to_string(),
            bridge_url: bridge_url.to_string(),
            command_preview: String::new(),
            spawned: false,
        })
    }

    fn tui_binary_detected(&self) -> bool {
        false
    }
}

async fn start_attached_server(tmp: &TempDir) -> DesktopServerHandle {
    let bridge_url = Url::parse("http://127.0.0.1:4780").expect("valid loopback url");
    start_desktop_server(
        DesktopBackend::Attached { bridge_url },
        Arc::new(NoopTuiSpawner),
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

async fn send_json(
    addr: SocketAddr,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Bytes>,
) -> (StatusCode, Value) {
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
        Some(bytes) => {
            builder = builder.header(CONTENT_TYPE, "application/json");
            bytes
        }
        None => Bytes::new(),
    };

    let req = builder.body(Full::new(payload)).expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let collected = resp
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();
    let json_body: Value = serde_json::from_slice(&collected).expect("valid json response");
    (status, json_body)
}

#[tokio::test]
async fn ui_prefs_persist_across_port_restart() {
    let tmp = TempDir::new().expect("temp dir");
    let server_a = start_attached_server(&tmp).await;
    let addr_a = server_a.addr();
    let token_a = server_a.auth_token();

    let (get_status, empty_body) =
        send_json(addr_a, token_a, Method::GET, "/desktop/ui-prefs", None).await;
    assert_eq!(get_status, StatusCode::OK);
    assert_eq!(empty_body["ok"], true);
    assert!(empty_body["color_scheme"].is_null());
    assert_eq!(empty_body["default_permission_mode"], "safe_auto");
    assert_eq!(empty_body["terminal_history"], json!([]));
    assert_eq!(empty_body["extension_settings"], json!({}));

    let patch = json!({
        "color_scheme": "dark",
        "default_permission_mode": "full_auto",
        "terminal_history": ["cargo check", "git status"],
        "extension_settings": {
            "soma.sample-ext": {
                "enabled": true,
                "label": "Default profile"
            }
        }
    });
    let (post_status, post_body) = send_json(
        addr_a,
        token_a,
        Method::POST,
        "/desktop/ui-prefs",
        Some(Bytes::from(serde_json::to_vec(&patch).expect("serialize"))),
    )
    .await;
    assert_eq!(post_status, StatusCode::OK);
    assert_eq!(post_body["ok"], true);
    assert_eq!(post_body["color_scheme"], "dark");
    assert_eq!(
        post_body["terminal_history"],
        json!(["cargo check", "git status"])
    );
    assert_eq!(
        post_body["extension_settings"],
        json!({
            "soma.sample-ext": {
                "enabled": true,
                "label": "Default profile"
            }
        })
    );

    server_a.shutdown();

    let server_b = start_attached_server(&tmp).await;
    let addr_b = server_b.addr();
    let token_b = server_b.auth_token();

    let (read_status, read_body) =
        send_json(addr_b, token_b, Method::GET, "/desktop/ui-prefs", None).await;
    assert_eq!(read_status, StatusCode::OK);
    assert_eq!(read_body, post_body);

    let clear_scheme = json!({ "color_scheme": null });
    let (clear_status, clear_body) = send_json(
        addr_b,
        token_b,
        Method::POST,
        "/desktop/ui-prefs",
        Some(Bytes::from(
            serde_json::to_vec(&clear_scheme).expect("serialize"),
        )),
    )
    .await;
    assert_eq!(clear_status, StatusCode::OK);
    assert_eq!(clear_body["ok"], true);
    assert!(clear_body["color_scheme"].is_null());
    assert_eq!(clear_body["default_permission_mode"], "full_auto");
    assert_eq!(
        clear_body["terminal_history"],
        json!(["cargo check", "git status"])
    );
    assert_eq!(
        clear_body["extension_settings"],
        json!({
            "soma.sample-ext": {
                "enabled": true,
                "label": "Default profile"
            }
        })
    );

    server_b.shutdown();
}

#[tokio::test]
async fn ui_prefs_rejects_invalid_and_oversized_payloads() {
    let tmp = TempDir::new().expect("temp dir");
    let server = start_attached_server(&tmp).await;
    let addr = server.addr();
    let token = server.auth_token();

    let too_many_history: Vec<String> = (0..41).map(|i| format!("cmd-{i}")).collect();
    let too_long_entry = "x".repeat(513);
    let mut too_many_keys = BTreeMap::new();
    for i in 0..17 {
        too_many_keys.insert(format!("k{i}"), json!("v"));
    }

    let invalid_cases = vec![
        (
            "unknown default permission",
            json!({"default_permission_mode":"unknown"}),
        ),
        ("invalid color_scheme", json!({ "color_scheme": "sepia" })),
        (
            "history > 40",
            json!({ "terminal_history": too_many_history }),
        ),
        (
            "multiline entry",
            json!({ "terminal_history": ["echo a\necho b"] }),
        ),
        (
            "entry > 512 bytes",
            json!({ "terminal_history": [too_long_entry] }),
        ),
        (
            "invalid ext_id traversal",
            json!({ "extension_settings": { "../bad": { "flag": true } } }),
        ),
        (
            "ext > 16 keys",
            json!({ "extension_settings": { "valid-ext": too_many_keys } }),
        ),
        (
            "nested object value",
            json!({ "extension_settings": { "valid-ext": { "obj": { "a": 1 } } } }),
        ),
        (
            "number value",
            json!({ "extension_settings": { "valid-ext": { "num": 42 } } }),
        ),
        (
            "null value",
            json!({ "extension_settings": { "valid-ext": { "nil": null } } }),
        ),
        (
            "xss script tag",
            json!({
                "extension_settings": { "valid-ext": { "note": "<script>alert(1)</script>" } }
            }),
        ),
        (
            "xss javascript uri",
            json!({ "extension_settings": { "valid-ext": { "note": "JaVaScRiPt:alert(1)" } } }),
        ),
    ];

    for (label, payload) in invalid_cases {
        let (status, body) = send_json(
            addr,
            token,
            Method::POST,
            "/desktop/ui-prefs",
            Some(Bytes::from(
                serde_json::to_vec(&payload).expect("serialize"),
            )),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "case failed: {label}");
        assert_eq!(body["ok"], false, "case failed: {label}");
    }

    let oversized = vec![b'a'; WINDOW_EVENT_MAX_BODY_BYTES + 1];
    let (status, body) = send_json(
        addr,
        token,
        Method::POST,
        "/desktop/ui-prefs",
        Some(Bytes::from(oversized)),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body["ok"], false);

    server.shutdown();
}

#[test]
fn ui_prefs_requires_session_auth_in_security_guard() {
    let security = DesktopSecurity::new(4781, true);
    let token = security.auth_token().to_string();

    let missing_req = Request::builder()
        .method(Method::GET)
        .uri("/desktop/ui-prefs")
        .header(HOST, "127.0.0.1:4781")
        .body(())
        .expect("build request");
    let rej = security
        .validate_request(&missing_req)
        .expect_err("missing token must fail");
    assert_eq!(rej.status, StatusCode::UNAUTHORIZED);

    let wrong_req = Request::builder()
        .method(Method::POST)
        .uri("/desktop/ui-prefs")
        .header(HOST, "127.0.0.1:4781")
        .header(TOKEN_HEADER_NAME, "wrong-token-value")
        .body(())
        .expect("build request");
    let rej = security
        .validate_request(&wrong_req)
        .expect_err("wrong token must fail");
    assert_eq!(rej.status, StatusCode::UNAUTHORIZED);

    let ok_req = Request::builder()
        .method(Method::POST)
        .uri("/desktop/ui-prefs")
        .header(HOST, "127.0.0.1:4781")
        .header(TOKEN_HEADER_NAME, token)
        .body(())
        .expect("build request");
    assert!(security.validate_request(&ok_req).is_ok());
}
