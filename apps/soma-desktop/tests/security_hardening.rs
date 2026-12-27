#![cfg(feature = "embedded-bridge")]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axon_budget::BudgetLimits;
use axon_protocol::{base64_encode, sha256_hex};
use http::header::{
    AUTHORIZATION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, HOST, ORIGIN, REFERRER_POLICY,
    SET_COOKIE, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use soma_core::{
    BridgeConfig, BridgeServerConfig, CreateSessionRequest, SessionBridge, SwitchViewModeRequest,
    ViewMode, start_bridge_server,
};
use soma_desktop::security::extract_inline_scripts;
use soma_desktop::{
    DEFAULT_MAX_BODY_BYTES, DesktopBackend, DesktopServerConfig, DesktopServerHandle,
    DryRunTuiSpawner, SESSION_COOKIE_NAME, TOKEN_HEADER_NAME, WINDOW_EVENT_MAX_BODY_BYTES,
    start_desktop_server,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::Url;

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

async fn send_raw(
    addr: SocketAddr,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Bytes,
) -> (StatusCode, HeaderMap, Bytes) {
    let stream = TcpStream::connect(addr).await.expect("connect server");
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io).await.expect("http1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut has_host = false;
    let mut builder = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        builder = builder.header(*k, *v);
    }
    if !has_host {
        builder = builder.header(HOST, addr.to_string());
    }

    let req = builder.body(Full::new(body)).expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let resp_body = resp
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();
    (status, resp_headers, resp_body)
}

fn decode_hex_32(hex: &str) -> [u8; 32] {
    let mut out = [0u8; 32];
    let raw = hex.as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = (raw[i * 2] as char).to_digit(16).expect("hex hi") as u8;
        let lo = (raw[i * 2 + 1] as char).to_digit(16).expect("hex lo") as u8;
        *slot = (hi << 4) | lo;
    }
    out
}

fn script_src_directive(csp: &str) -> &str {
    csp.split(';')
        .map(str::trim)
        .find(|d| d.starts_with("script-src"))
        .expect("CSP missing script-src directive")
}

#[tokio::test]
async fn blocks_cross_site_origin_and_sec_fetch_site() {
    let tmp = TempDir::new().expect("tempdir");
    let handle = start_embedded_server(&tmp).await;
    let addr = handle.addr();
    let token = handle.auth_token();
    let port = addr.port();
    let valid_origin = format!("http://127.0.0.1:{port}");
    let wrong_port_origin = format!("http://127.0.0.1:{}", port.wrapping_add(1).max(1));
    let open_tui_body = Bytes::from_static(br#"{"session_id":"sec-1"}"#);

    // Evil Origin blocked on /v1/sessions and /desktop/open-tui even with valid token.
    let (st, _, _) = send_raw(
        addr,
        Method::GET,
        "/v1/sessions",
        &[
            (ORIGIN.as_str(), "https://evil.example"),
            (TOKEN_HEADER_NAME, token),
        ],
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, _) = send_raw(
        addr,
        Method::POST,
        "/desktop/open-tui",
        &[
            (ORIGIN.as_str(), "https://evil.example"),
            (TOKEN_HEADER_NAME, token),
            (CONTENT_TYPE.as_str(), "application/json"),
        ],
        open_tui_body.clone(),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Null origin and wrong-port loopback origin blocked.
    for bad_origin in ["null", wrong_port_origin.as_str()] {
        let (st, _, _) = send_raw(
            addr,
            Method::GET,
            "/v1/sessions",
            &[(ORIGIN.as_str(), bad_origin), (TOKEN_HEADER_NAME, token)],
            Bytes::new(),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "expected 403 for {bad_origin}");
    }

    // Sec-Fetch-Site cross-site and same-site blocked.
    for bad_fetch_site in ["cross-site", "same-site"] {
        let (st, _, _) = send_raw(
            addr,
            Method::GET,
            "/v1/sessions",
            &[
                ("sec-fetch-site", bad_fetch_site),
                (TOKEN_HEADER_NAME, token),
            ],
            Bytes::new(),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "expected 403 for Sec-Fetch-Site: {bad_fetch_site}"
        );
    }

    // Valid same-origin request with cookie succeeds.
    let cookie = format!("{SESSION_COOKIE_NAME}={token}");
    let (st, _, _) = send_raw(
        addr,
        Method::GET,
        "/v1/sessions",
        &[
            (ORIGIN.as_str(), valid_origin.as_str()),
            ("sec-fetch-site", "same-origin"),
            (COOKIE.as_str(), cookie.as_str()),
        ],
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    handle.shutdown();
}

#[tokio::test]
async fn blocks_dns_rebinding_forged_host_and_allows_loopback_variants() {
    let tmp = TempDir::new().expect("tempdir");
    let handle = start_embedded_server(&tmp).await;
    let addr = handle.addr();
    let token = handle.auth_token();
    let port = addr.port();

    for path in ["/v1/sessions", "/desktop/meta", "/"] {
        let (st, headers, _) = send_raw(
            addr,
            Method::GET,
            path,
            &[(HOST.as_str(), "evil.example"), (TOKEN_HEADER_NAME, token)],
            Bytes::new(),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::FORBIDDEN,
            "expected 403 for forged Host on {path}"
        );
        assert!(
            headers.get(SET_COOKIE).is_none(),
            "must not emit Set-Cookie on rejected Host request"
        );
    }

    let localhost_host = format!("localhost:{port}");
    let ipv6_host = format!("[::1]:{port}");
    for valid_host in [localhost_host.as_str(), ipv6_host.as_str()] {
        let (st, _, _) = send_raw(
            addr,
            Method::GET,
            "/v1/sessions",
            &[(HOST.as_str(), valid_host), (TOKEN_HEADER_NAME, token)],
            Bytes::new(),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "expected 200 for valid Host {valid_host}"
        );
    }

    handle.shutdown();
}

#[tokio::test]
async fn enforces_per_launch_token_auth_and_keeps_public_assets_open() {
    let tmp = TempDir::new().expect("tempdir");
    let handle1 = start_embedded_server(&tmp).await;
    let handle2 = start_embedded_server(&tmp).await;
    let token1 = handle1.auth_token().to_string();
    let token2 = handle2.auth_token().to_string();
    handle2.shutdown();

    assert_eq!(token1.len(), 64);
    assert!(token1.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(
        token1, token2,
        "each server launch must rotate session token"
    );

    let addr = handle1.addr();

    // Public health and static assets stay reachable without credentials.
    for path in ["/health", "/styles.css", "/api.js"] {
        let (st, _, body) = send_raw(addr, Method::GET, path, &[], Bytes::new()).await;
        assert_eq!(st, StatusCode::OK, "expected 200 for public route {path}");
        if path == "/api.js" {
            let text = String::from_utf8_lossy(&body);
            assert!(text.contains("credentials: \"same-origin\""));
            assert!(text.contains("X-Soma-Client"));
        }
    }

    // GET / sets HttpOnly SameSite=Strict session cookie matching handle token.
    let (st, headers, _) = send_raw(addr, Method::GET, "/", &[], Bytes::new()).await;
    assert_eq!(st, StatusCode::OK);
    let set_cookie = headers
        .get(SET_COOKIE)
        .expect("missing Set-Cookie on GET /")
        .to_str()
        .expect("valid Set-Cookie header");
    assert!(set_cookie.contains(&format!("{SESSION_COOKIE_NAME}={token1}")));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("SameSite=Strict"));

    // Missing and invalid credentials return 401 on protected endpoints.
    for path in ["/v1/sessions", "/desktop/meta"] {
        let (st, _, _) = send_raw(addr, Method::GET, path, &[], Bytes::new()).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "missing creds on {path}");
        let (st, _, _) = send_raw(
            addr,
            Method::GET,
            path,
            &[(TOKEN_HEADER_NAME, "wrong-token")],
            Bytes::new(),
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "wrong creds on {path}");
    }
    let (st, _, _) = send_raw(
        addr,
        Method::POST,
        "/desktop/open-tui",
        &[(CONTENT_TYPE.as_str(), "application/json")],
        Bytes::from_static(br#"{"session_id":"sec-auth"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    for protected_post in [
        "/desktop/pick-folder",
        "/desktop/capture-screenshot",
        "/desktop/notify",
        "/desktop/reveal-path",
    ] {
        let (st, _, _) = send_raw(
            addr,
            Method::POST,
            protected_post,
            &[(CONTENT_TYPE.as_str(), "application/json")],
            Bytes::from_static(br#"{}"#),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::UNAUTHORIZED,
            "missing creds on {protected_post}"
        );
    }

    // Cookie, Bearer, and X-Soma-Token are all accepted.
    let cookie_hdr = format!("other=1; {SESSION_COOKIE_NAME}={token1}");
    let (st, _, _) = send_raw(
        addr,
        Method::GET,
        "/v1/sessions",
        &[(COOKIE.as_str(), cookie_hdr.as_str())],
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let bearer_hdr = format!("Bearer {token1}");
    let (st, _, _) = send_raw(
        addr,
        Method::GET,
        "/desktop/meta",
        &[(AUTHORIZATION.as_str(), bearer_hdr.as_str())],
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _, _) = send_raw(
        addr,
        Method::POST,
        "/desktop/open-tui",
        &[
            (TOKEN_HEADER_NAME, token1.as_str()),
            (CONTENT_TYPE.as_str(), "application/json"),
        ],
        Bytes::from_static(br#"{"session_id":"sec-auth"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    handle1.shutdown();
}

#[tokio::test]
async fn emits_security_headers_and_matching_csp_sha256_for_inline_script() {
    let tmp = TempDir::new().expect("tempdir");
    let handle = start_embedded_server(&tmp).await;
    let addr = handle.addr();

    let (st, headers, html_bytes) = send_raw(addr, Method::GET, "/", &[], Bytes::new()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        headers
            .get(X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        headers.get(REFERRER_POLICY).and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        headers.get(X_FRAME_OPTIONS).and_then(|v| v.to_str().ok()),
        Some("DENY")
    );

    let csp = headers
        .get(CONTENT_SECURITY_POLICY)
        .expect("missing Content-Security-Policy")
        .to_str()
        .expect("valid CSP header");
    let script_src = script_src_directive(csp);
    assert!(
        !script_src.contains("'unsafe-inline'"),
        "script-src must not allow 'unsafe-inline': {script_src}"
    );
    assert!(
        csp.contains("frame-src http: https:"),
        "CSP must preserve frame-src http: https: for companion preview: {csp}"
    );
    assert!(
        csp.contains("frame-ancestors 'none'"),
        "CSP must deny framing by external origins: {csp}"
    );

    let html = String::from_utf8(html_bytes.to_vec()).expect("valid UTF-8 index.html");
    let scripts = extract_inline_scripts(&html);
    assert!(
        !scripts.is_empty(),
        "expected inline theme script in index.html"
    );
    assert!(
        scripts[0].contains("localStorage.getItem(\"color-scheme\")"),
        "expected inline theme script"
    );
    let normalized = scripts[0].replace("\r\n", "\n").replace('\r', "\n");
    let hex = sha256_hex(normalized.as_bytes());
    let expected_hash = format!("'sha256-{}'", base64_encode(&decode_hex_32(&hex)));
    assert!(
        script_src.contains(&expected_hash),
        "expected {expected_hash} in {script_src}"
    );

    // Static assets carry the defensive headers as well.
    let (st, js_headers, _) = send_raw(addr, Method::GET, "/api.js", &[], Bytes::new()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(
        js_headers
            .get(X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        js_headers
            .get(REFERRER_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        js_headers
            .get(X_FRAME_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    assert!(js_headers.get(CONTENT_SECURITY_POLICY).is_some());

    handle.shutdown();
}

async fn send_oversized_header_only(
    addr: SocketAddr,
    path: &str,
    token: &str,
    content_length: usize,
) -> u16 {
    let mut stream = TcpStream::connect(addr).await.expect("connect server");
    let raw_req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\n{TOKEN_HEADER_NAME}: {token}\r\nContent-Type: application/json\r\nContent-Length: {content_length}\r\n\r\n"
    );
    stream
        .write_all(raw_req.as_bytes())
        .await
        .expect("write oversized request headers");
    let mut buf = vec![0u8; 1024];
    let n = timeout(Duration::from_secs(3), stream.read(&mut buf))
        .await
        .expect("response timeout")
        .expect("read response");
    let head = String::from_utf8_lossy(&buf[..n]);
    let status_line = head.lines().next().expect("missing HTTP status line");
    status_line
        .split_whitespace()
        .nth(1)
        .expect("missing HTTP status code")
        .parse()
        .expect("numeric status code")
}

async fn send_chunked_post(addr: SocketAddr, path: &str, token: &str, payload: &[u8]) -> u16 {
    let mut stream = TcpStream::connect(addr).await.expect("connect server");
    let headers = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\n{TOKEN_HEADER_NAME}: {token}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n"
    );
    stream
        .write_all(headers.as_bytes())
        .await
        .expect("write chunked headers");
    // Send in 16 KiB chunks and ignore early close once the server rejects with 413.
    for chunk in payload.chunks(16 * 1024) {
        let frame_head = format!("{:x}\r\n", chunk.len());
        if stream.write_all(frame_head.as_bytes()).await.is_err()
            || stream.write_all(chunk).await.is_err()
            || stream.write_all(b"\r\n").await.is_err()
        {
            break;
        }
    }
    let _ = stream.write_all(b"0\r\n\r\n").await;
    let mut buf = vec![0u8; 1024];
    let n = timeout(Duration::from_secs(3), stream.read(&mut buf))
        .await
        .expect("chunked response timeout")
        .expect("read chunked response");
    let head = String::from_utf8_lossy(&buf[..n]);
    let status_line = head.lines().next().expect("missing HTTP status line");
    status_line
        .split_whitespace()
        .nth(1)
        .expect("missing HTTP status code")
        .parse()
        .expect("numeric status code")
}

#[tokio::test]
async fn rejects_oversized_bodies_and_keeps_proxied_sse_and_diff_working() {
    let tmp = TempDir::new().expect("tempdir");
    let embedded = start_embedded_server(&tmp).await;
    let emb_addr = embedded.addr();
    let emb_token = embedded.auth_token();

    // > 64 KiB on /desktop/heartbeat (both Content-Length and chunked without Content-Length) -> 413
    let st = send_oversized_header_only(
        emb_addr,
        "/desktop/heartbeat",
        emb_token,
        WINDOW_EVENT_MAX_BODY_BYTES + 1,
    )
    .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE.as_u16());

    let huge_hb = vec![b'a'; WINDOW_EVENT_MAX_BODY_BYTES + 1024];
    let st = send_chunked_post(emb_addr, "/desktop/heartbeat", emb_token, &huge_hb).await;
    assert_eq!(
        st,
        StatusCode::PAYLOAD_TOO_LARGE.as_u16(),
        "chunked heartbeat exceeding limit must return 413"
    );

    // 16 MiB + 1 byte on /desktop/open-tui and /v1/sessions (embedded) -> 413
    for path in ["/desktop/open-tui", "/v1/sessions"] {
        let st =
            send_oversized_header_only(emb_addr, path, emb_token, DEFAULT_MAX_BODY_BYTES + 1).await;
        assert_eq!(
            st,
            StatusCode::PAYLOAD_TOO_LARGE.as_u16(),
            "expected 413 on {path}"
        );
    }

    // Embedded /v1/workspace/diff runs via spawn_blocking without failing or panicking.
    let git_ok = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(tmp.path())
        .status()
        .expect("git init")
        .success();
    assert!(git_ok, "git init failed in temp workspace");
    let (st, _, diff_bytes) = send_raw(
        emb_addr,
        Method::GET,
        "/v1/workspace/diff",
        &[(TOKEN_HEADER_NAME, emb_token)],
        Bytes::new(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let diff_json: serde_json::Value =
        serde_json::from_slice(&diff_bytes).expect("valid diff JSON");
    assert!(diff_json.get("diff_text").is_some());
    embedded.shutdown();

    // Attached mode: 413 on oversized body + bounded proxied SSE still delivers events.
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
    let att_addr = attached.addr();
    let att_token = attached.auth_token();

    let st = send_oversized_header_only(
        att_addr,
        "/v1/sessions",
        att_token,
        DEFAULT_MAX_BODY_BYTES + 1,
    )
    .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE.as_u16());

    let create = serde_json::to_vec(&CreateSessionRequest {
        session_id: "sse-sec".to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (st, _, _) = send_raw(
        att_addr,
        Method::POST,
        "/v1/sessions",
        &[
            (TOKEN_HEADER_NAME, att_token),
            (CONTENT_TYPE.as_str(), "application/json"),
        ],
        Bytes::from(create),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let token_owned = att_token.to_string();
    let sse_task = tokio::spawn(async move {
        let stream = TcpStream::connect(att_addr).await.expect("connect SSE");
        let io = TokioIo::new(stream);
        let (mut sender, conn) = http1::handshake(io).await.expect("SSE handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method(Method::GET)
            .uri("/v1/sessions/sse-sec/events")
            .header(HOST, att_addr.to_string())
            .header(TOKEN_HEADER_NAME, token_owned)
            .body(Full::new(Bytes::new()))
            .expect("build SSE request");
        let resp = sender.send_request(req).await.expect("SSE response");
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body();
        let frame = timeout(Duration::from_secs(3), body.frame())
            .await
            .expect("SSE timeout")
            .expect("SSE stream open")
            .expect("SSE frame ok")
            .into_data()
            .expect("SSE data");
        String::from_utf8_lossy(&frame).to_string()
    });

    tokio::time::sleep(Duration::from_millis(60)).await;
    let switch = serde_json::to_vec(&SwitchViewModeRequest {
        view_mode: ViewMode::GeekTui,
    })
    .expect("serialize switch");
    let (st, _, _) = send_raw(
        att_addr,
        Method::POST,
        "/v1/sessions/sse-sec/view-mode",
        &[
            (TOKEN_HEADER_NAME, att_token),
            (CONTENT_TYPE.as_str(), "application/json"),
        ],
        Bytes::from(switch),
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let sse_chunk = sse_task.await.expect("SSE task join");
    assert!(sse_chunk.contains("event: bridge"));
    assert!(sse_chunk.contains("geek_tui"));

    attached.shutdown();
    upstream.shutdown();
}

#[tokio::test]
async fn model_hub_vault_and_discovery_routes_require_session_auth() {
    let tmp = TempDir::new().expect("tempdir");
    let handle = start_embedded_server(&tmp).await;
    let addr = handle.addr();

    for (method, path, body) in [
        (Method::GET, "/desktop/vault/status", Bytes::new()),
        (
            Method::POST,
            "/desktop/vault/delete",
            Bytes::from_static(br#"{"provider_id":"openai"}"#),
        ),
        (
            Method::POST,
            "/desktop/gateway/activate",
            Bytes::from_static(br#"{"provider_id":"openai"}"#),
        ),
        (
            Method::POST,
            "/desktop/gateway/test",
            Bytes::from_static(br#"{"provider_id":"openai"}"#),
        ),
        (Method::GET, "/desktop/discover-local-models", Bytes::new()),
    ] {
        let headers: &[(&str, &str)] = if method == Method::POST {
            &[(CONTENT_TYPE.as_str(), "application/json")]
        } else {
            &[]
        };
        let (st, _, _) = send_raw(addr, method.clone(), path, headers, body).await;
        assert_eq!(
            st,
            StatusCode::UNAUTHORIZED,
            "expected 401 for unauthenticated {method} {path}"
        );
    }

    handle.shutdown();
}

#[test]
fn tauri_conf_csp_stays_aligned_with_index_html_and_frame_policy() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let tauri_cargo_path = manifest_dir.join("../../packaging/tauri/Cargo.toml");
    let tauri_conf_path = manifest_dir.join("../../packaging/tauri/tauri.conf.json");

    let cargo_toml =
        std::fs::read_to_string(&tauri_cargo_path).expect("read packaging/tauri/Cargo.toml");
    let soma_desktop_line = cargo_toml
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("soma-desktop"))
        .expect("missing soma-desktop dependency in packaging/tauri/Cargo.toml");
    assert!(
        soma_desktop_line.contains("\"embedded-bridge\""),
        "packaging/tauri/Cargo.toml must enable embedded-bridge feature: {soma_desktop_line}"
    );

    let conf_raw =
        std::fs::read_to_string(&tauri_conf_path).expect("read packaging/tauri/tauri.conf.json");
    let conf: serde_json::Value =
        serde_json::from_str(&conf_raw).expect("parse packaging/tauri/tauri.conf.json");
    let csp = conf
        .pointer("/app/security/csp")
        .and_then(serde_json::Value::as_str)
        .expect("missing app.security.csp in tauri.conf.json");

    let hashes = soma_desktop::security::inline_script_csp_hashes(include_str!("../ui/index.html"));
    assert!(
        !hashes.is_empty(),
        "expected inline script CSP hashes for apps/soma-desktop/ui/index.html"
    );
    let script_src = script_src_directive(csp);
    assert!(
        script_src.contains(&hashes[0]),
        "expected {} in tauri.conf.json script-src: {script_src}",
        hashes[0]
    );
    assert!(
        !script_src.contains("'unsafe-inline'"),
        "tauri.conf.json script-src must not allow 'unsafe-inline': {script_src}"
    );

    for required in [
        "frame-src http: https:",
        "frame-ancestors 'none'",
        "object-src 'none'",
        "base-uri 'self'",
        "form-action 'self'",
    ] {
        assert!(
            csp.contains(required),
            "tauri.conf.json CSP missing required directive '{required}': {csp}"
        );
    }
}
