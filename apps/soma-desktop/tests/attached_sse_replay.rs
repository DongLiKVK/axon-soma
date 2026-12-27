#![cfg(feature = "embedded-bridge")]
#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axon_budget::BudgetLimits;
use http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, COOKIE, HOST};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use soma_core::{
    BridgeConfig, BridgeServerConfig, CreateSessionRequest, SessionBridge, SwitchViewModeRequest,
    ViewMode, start_bridge_server,
};
use soma_desktop::{
    DesktopBackend, DesktopServerConfig, DryRunTuiSpawner, SESSION_COOKIE_NAME, TOKEN_HEADER_NAME,
    start_desktop_server,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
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

async fn send_desktop_json(
    addr: SocketAddr,
    token: &str,
    method: Method,
    path: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, Bytes) {
    let stream = TcpStream::connect(addr).await.expect("connect desktop");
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
    let payload = if let Some(val) = body {
        builder = builder.header(CONTENT_TYPE, "application/json");
        Bytes::from(serde_json::to_vec(&val).expect("serialize json"))
    } else {
        Bytes::new()
    };
    let req = builder.body(Full::new(payload)).expect("build request");
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, bytes)
}

struct SseStream {
    body: Incoming,
    buf: String,
    _keep_alive: tokio::task::JoinHandle<()>,
}

impl SseStream {
    async fn open(addr: SocketAddr, token: &str, path: &str, last_event_id: Option<u64>) -> Self {
        let stream = TcpStream::connect(addr).await.expect("connect SSE");
        let io = TokioIo::new(stream);
        let (mut sender, conn) = http1::handshake(io).await.expect("SSE handshake");
        let keep_alive = tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut builder = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(HOST, addr.to_string())
            .header(TOKEN_HEADER_NAME, token);
        if let Some(id) = last_event_id {
            builder = builder.header("Last-Event-ID", id.to_string());
        }
        let req = builder
            .body(Full::new(Bytes::new()))
            .expect("build SSE request");
        let resp = sender.send_request(req).await.expect("SSE response");
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.contains("text/event-stream"), "unexpected ct: {ct}");
        Self {
            body: resp.into_body(),
            buf: String::new(),
            _keep_alive: keep_alive,
        }
    }

    async fn read_frames(&mut self, expected: usize, wait: Duration) -> Vec<(u64, String)> {
        let mut frames = Vec::new();
        let deadline = tokio::time::Instant::now() + wait;
        while frames.len() < expected {
            if let Some(frame) = self.pop_next_frame() {
                frames.push(frame);
                continue;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match timeout(remaining, self.body.frame()).await {
                Ok(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        let chunk = String::from_utf8_lossy(&data).replace("\r\n", "\n");
                        self.buf.push_str(&chunk);
                    }
                }
                Ok(Some(Err(_))) | Ok(None) | Err(_) => break,
            }
        }
        frames
    }

    fn pop_next_frame(&mut self) -> Option<(u64, String)> {
        while let Some(idx) = self.buf.find("\n\n") {
            let block = self.buf[..idx].to_string();
            self.buf.drain(..idx + 2);
            let mut id: Option<u64> = None;
            let mut data: Option<String> = None;
            for line in block.lines() {
                if let Some(rest) = line.strip_prefix("id:") {
                    id = rest.trim().parse::<u64>().ok();
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data = Some(rest.trim().to_string());
                }
            }
            if let (Some(eid), Some(payload)) = (id, data) {
                return Some((eid, payload));
            }
        }
        None
    }
}

async fn emit_view_mode(addr: SocketAddr, token: &str, session_id: &str, mode: ViewMode) {
    let body = serde_json::to_value(SwitchViewModeRequest { view_mode: mode })
        .expect("serialize view mode");
    let (status, _) = send_desktop_json(
        addr,
        token,
        Method::POST,
        &format!("/v1/sessions/{session_id}/view-mode"),
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn attached_proxy_forwards_last_event_id_for_sse_cursor_replay() {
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

    let desktop = start_desktop_server(
        DesktopBackend::Attached {
            bridge_url: Url::parse(&upstream.base_url()).expect("parse bridge url"),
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
    let token = desktop.auth_token().to_string();

    let session_id = "sse-replay-1";
    let create = serde_json::to_value(CreateSessionRequest {
        session_id: session_id.to_string(),
        model_id: "axon-default".to_string(),
        provider_id: "axon-local".to_string(),
        timestamp_ms: 100,
    })
    .expect("serialize create");
    let (status, _) =
        send_desktop_json(addr, &token, Method::POST, "/v1/sessions", Some(create)).await;
    assert_eq!(status, StatusCode::CREATED);

    let sse_path = format!("/v1/sessions/{session_id}/events");
    let mut first_leg = SseStream::open(addr, &token, &sse_path, None).await;

    emit_view_mode(addr, &token, session_id, ViewMode::GeekTui).await;
    emit_view_mode(addr, &token, session_id, ViewMode::Studio).await;
    emit_view_mode(addr, &token, session_id, ViewMode::GeekTui).await;

    let first_frames = first_leg.read_frames(3, Duration::from_secs(3)).await;
    assert!(
        first_frames.len() >= 2,
        "expected at least 2 SSE frames with numeric id, got {}",
        first_frames.len()
    );
    let mut seen_ids: HashSet<u64> = HashSet::new();
    for (id, _) in &first_frames {
        assert!(seen_ids.insert(*id), "duplicate id on first leg: {id}");
    }
    let cursor_id = first_frames.last().expect("at least one frame").0;
    drop(first_leg);

    emit_view_mode(addr, &token, session_id, ViewMode::Studio).await;
    emit_view_mode(addr, &token, session_id, ViewMode::GeekTui).await;

    // Reconnect strictly via Last-Event-ID header (no ?last_event_id= query param).
    assert!(!sse_path.contains("last_event_id"));
    let mut second_leg = SseStream::open(addr, &token, &sse_path, Some(cursor_id)).await;
    let replayed = second_leg.read_frames(2, Duration::from_secs(3)).await;
    assert_eq!(
        replayed.len(),
        2,
        "expected both subsequent events replayed, got {replayed:?}"
    );
    let mut prev = cursor_id;
    for (id, _) in &replayed {
        assert!(*id > cursor_id, "replayed id {id} must be > {cursor_id}");
        assert!(*id > prev, "replayed ids must be strictly increasing");
        assert!(seen_ids.insert(*id), "duplicate id across legs: {id}");
        prev = *id;
    }
    assert!(
        replayed[0].1.contains("\"studio\""),
        "got {}",
        replayed[0].1
    );
    assert!(
        replayed[1].1.contains("\"geek_tui\""),
        "got {}",
        replayed[1].1
    );

    let extra = second_leg.read_frames(1, Duration::from_millis(120)).await;
    assert!(extra.is_empty(), "unexpected extra frames: {extra:?}");

    desktop.shutdown();
    upstream.shutdown();
}

async fn start_header_capture_upstream() -> (SocketAddr, mpsc::UnboundedReceiver<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock upstream");
    let addr = listener.local_addr().expect("mock local_addr");
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                while let Ok(Ok(n)) = timeout(Duration::from_secs(3), stream.read(&mut tmp)).await {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let raw = String::from_utf8_lossy(&buf);
                let headers: Vec<String> = raw
                    .split("\r\n")
                    .skip(1)
                    .take_while(|line| !line.is_empty())
                    .map(|line| line.to_ascii_lowercase())
                    .collect();
                let _ = tx.send(headers);
                let resp = concat!(
                    "HTTP/1.1 200 OK\r\n",
                    "Content-Type: application/json\r\n",
                    "Content-Length: 11\r\n",
                    "Connection: close\r\n\r\n",
                    "{\"ok\":true}"
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });
    (addr, rx)
}

#[tokio::test]
async fn attached_proxy_strips_desktop_auth_headers_and_forwards_cache_control() {
    let tmp = TempDir::new().expect("tempdir");
    let (mock_addr, mut header_rx) = start_header_capture_upstream().await;
    let desktop = start_desktop_server(
        DesktopBackend::Attached {
            bridge_url: Url::parse(&format!("http://{mock_addr}")).expect("parse mock url"),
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
    let token = desktop.auth_token().to_string();

    let send_with_headers = |last_event_id: &str| {
        let token = token.clone();
        let last_event_id = last_event_id.to_string();
        async move {
            let stream = TcpStream::connect(addr).await.expect("connect desktop");
            let io = TokioIo::new(stream);
            let (mut sender, conn) = http1::handshake(io).await.expect("http1 handshake");
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let req = Request::builder()
                .method(Method::GET)
                .uri("/v1/sessions")
                .header(HOST, addr.to_string())
                .header(COOKIE, format!("{SESSION_COOKIE_NAME}={token}"))
                .header(TOKEN_HEADER_NAME, &token)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .header(CACHE_CONTROL, "no-cache")
                .header("Last-Event-ID", last_event_id)
                .body(Full::new(Bytes::new()))
                .expect("build request");
            let resp = sender.send_request(req).await.expect("send request");
            assert_eq!(resp.status(), StatusCode::OK);
            let _ = resp.into_body().collect().await.expect("collect body");
        }
    };

    send_with_headers("42").await;
    let first_headers = timeout(Duration::from_secs(3), header_rx.recv())
        .await
        .expect("upstream header timeout")
        .expect("upstream headers");
    assert!(
        first_headers.iter().any(|h| h == "last-event-id: 42"),
        "missing last-event-id: {first_headers:?}"
    );
    assert!(
        first_headers.iter().any(|h| h == "cache-control: no-cache"),
        "missing cache-control: {first_headers:?}"
    );
    for forbidden in ["cookie:", "x-soma-token:", "authorization:"] {
        assert!(
            !first_headers.iter().any(|h| h.starts_with(forbidden)),
            "upstream must not receive {forbidden}: {first_headers:?}"
        );
    }

    let oversized = "9".repeat(257);
    send_with_headers(&oversized).await;
    let second_headers = timeout(Duration::from_secs(3), header_rx.recv())
        .await
        .expect("second upstream header timeout")
        .expect("second upstream headers");
    assert!(
        !second_headers
            .iter()
            .any(|h| h.starts_with("last-event-id:")),
        "oversized Last-Event-ID must be dropped: {second_headers:?}"
    );
    for forbidden in ["cookie:", "x-soma-token:", "authorization:"] {
        assert!(
            !second_headers.iter().any(|h| h.starts_with(forbidden)),
            "upstream must not receive {forbidden}: {second_headers:?}"
        );
    }

    desktop.shutdown();
}
