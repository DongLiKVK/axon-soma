use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http::header::{ACCEPT, CACHE_CONTROL, CONTENT_TYPE, HOST};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1 as client_http1;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use soma_core::{BridgeBody, BridgeServerConfig, route_bridge_request};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use url::Url;

use crate::{
    DesktopBackend, DesktopError, DesktopMeta, DesktopServerConfig, OpenTuiRequest,
    SOMA_DESKTOP_VERSION, TuiSpawner, assets, detect_app_shell, parse_loopback_http_url,
    validate_desktop_session_id,
};

const UPSTREAM_CONNECT_TIMEOUT_MS: u64 = 10_000;
const UPSTREAM_BODY_TIMEOUT_MS: u64 = 90_000;

#[derive(Debug, Default)]
struct WindowLifecycle {
    windows: Mutex<HashMap<String, Instant>>,
    ever_connected: AtomicBool,
    changed: Notify,
}

impl WindowLifecycle {
    fn record_heartbeat(&self, window_id: &str) {
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(window_id.to_string(), Instant::now());
        self.ever_connected.store(true, Ordering::Release);
        drop(map);
        self.changed.notify_waiters();
    }

    fn record_closed(&self, window_id: &str) {
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        map.remove(window_id);
        drop(map);
        self.changed.notify_waiters();
    }

    fn active_count(&self, stale_after: Duration) -> usize {
        let now = Instant::now();
        let mut map = self.windows.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, last_seen| now.duration_since(*last_seen) <= stale_after);
        map.len()
    }

    async fn wait_for_all_windows_closed(&self, grace_period: Duration, stale_after: Duration) {
        loop {
            while !self.ever_connected.load(Ordering::Acquire) || self.active_count(stale_after) > 0
            {
                let notified = self.changed.notified();
                let _ = timeout(Duration::from_secs(1), notified).await;
            }

            let notified = self.changed.notified();
            let _ = timeout(grace_period, notified).await;
            if self.ever_connected.load(Ordering::Acquire) && self.active_count(stale_after) == 0 {
                return;
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct WindowLifecyclePayload {
    #[serde(default)]
    window_id: String,
}

/// Running handle to the loopback desktop workbench HTTP/1.1 + SSE server.
#[derive(Debug)]
pub struct DesktopServerHandle {
    addr: SocketAddr,
    lifecycle: Arc<WindowLifecycle>,
    task: JoinHandle<()>,
}

impl DesktopServerHandle {
    /// Returns the bound local socket address.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Returns the `http://<addr>` base URL.
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Resolves once at least one desktop window has connected and all windows remain closed
    /// (or stale past `stale_after`) for `grace_period`.
    pub async fn wait_for_all_windows_closed(&self, grace_period: Duration, stale_after: Duration) {
        self.lifecycle
            .wait_for_all_windows_closed(grace_period, stale_after)
            .await;
    }

    /// Records that a desktop window closed so the `WindowLifecycle` watchdog can trigger exit.
    pub fn notify_window_closed(&self, window_id: &str) {
        self.lifecycle.record_closed(window_id);
    }

    /// Aborts the background accept loop without consuming `self`.
    pub fn abort(&self) {
        self.task.abort();
    }

    /// Immediately stops the background accept loop.
    pub fn shutdown(self) {
        self.task.abort();
    }
}

impl Drop for DesktopServerHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug)]
struct DesktopState {
    backend: DesktopBackend,
    spawner: Arc<dyn TuiSpawner>,
    self_url: String,
    engine_url: Option<String>,
    lifecycle: Arc<WindowLifecycle>,
}

impl DesktopState {
    fn effective_bridge_url(&self) -> String {
        match &self.backend {
            DesktopBackend::Embedded(_) => self.self_url.clone(),
            DesktopBackend::Attached { bridge_url } => {
                bridge_url.as_str().trim_end_matches('/').to_string()
            }
        }
    }

    fn meta(&self) -> DesktopMeta {
        let shell = detect_app_shell();
        let (shell_kind, shell_detected) = match shell {
            Some((kind, _)) => (kind, true),
            None => ("browser-manual".to_string(), false),
        };
        let mode = match &self.backend {
            DesktopBackend::Embedded(_) => "embedded",
            DesktopBackend::Attached { .. } => "attached",
        };
        DesktopMeta {
            app: "axon-soma-desktop".to_string(),
            version: SOMA_DESKTOP_VERSION.to_string(),
            license: "AGPL-3.0-only".to_string(),
            mode: mode.to_string(),
            bridge_url: self.effective_bridge_url(),
            engine_url: self.engine_url.clone(),
            shell_kind,
            shell_detected,
            tui_binary_detected: self.spawner.tui_binary_detected(),
        }
    }
}

/// Starts the loopback-only HTTP/1.1 + SSE server hosting the Axon Soma dual-mode UI.
pub async fn start_desktop_server(
    backend: DesktopBackend,
    spawner: Arc<dyn TuiSpawner>,
    config: DesktopServerConfig,
) -> Result<DesktopServerHandle, DesktopError> {
    let check = BridgeServerConfig {
        host: config.host.clone(),
        port: config.port,
    };
    check.validate_loopback()?;
    if let DesktopBackend::Attached { bridge_url } = &backend {
        parse_loopback_http_url(bridge_url.as_str())?;
    }

    let bind_host = if config.host.trim() == "localhost" {
        "127.0.0.1"
    } else {
        config.host.trim()
    };
    let listener = TcpListener::bind((bind_host, config.port))
        .await
        .map_err(|err| DesktopError::Io(err.to_string()))?;
    let addr = listener
        .local_addr()
        .map_err(|err| DesktopError::Io(err.to_string()))?;

    let lifecycle = Arc::new(WindowLifecycle::default());
    let state = Arc::new(DesktopState {
        backend,
        spawner,
        self_url: format!("http://{addr}"),
        engine_url: config.engine_url,
        lifecycle: Arc::clone(&lifecycle),
    });

    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let conn_state = Arc::clone(&state);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let req_state = Arc::clone(&conn_state);
                    async move { Ok::<_, Infallible>(route_desktop_request(req_state, req).await) }
                });
                let _ = server_http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    Ok(DesktopServerHandle {
        addr,
        lifecycle,
        task,
    })
}

async fn route_desktop_request(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<BridgeBody> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if method == Method::GET
        && let Some((content_type, body)) = assets::lookup_asset(&path)
    {
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, content_type)
            .header(CACHE_CONTROL, "no-store")
            .body(BridgeBody::single_body(Bytes::from_static(body)))
            .expect("build static asset response");
    }

    if method == Method::GET && path == "/desktop/meta" {
        return json_response(StatusCode::OK, &state.meta());
    }

    if method == Method::POST && path == "/desktop/open-tui" {
        return handle_open_tui(state, req).await;
    }

    if method == Method::POST && path == "/desktop/heartbeat" {
        return handle_window_event(state, req, false).await;
    }

    if method == Method::POST && path == "/desktop/window-closed" {
        return handle_window_event(state, req, true).await;
    }

    match &state.backend {
        DesktopBackend::Embedded(bridge) => route_bridge_request(Arc::clone(bridge), req).await,
        DesktopBackend::Attached { bridge_url } => proxy_to_bridge(bridge_url, req).await,
    }
}

async fn handle_window_event(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
    closed: bool,
) -> Response<BridgeBody> {
    let bytes = req
        .into_body()
        .collect()
        .await
        .map_or_else(|_| Bytes::new(), |c| c.to_bytes());
    let window_id = serde_json::from_slice::<WindowLifecyclePayload>(&bytes)
        .ok()
        .map(|p| p.window_id.trim().to_string())
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .unwrap_or_else(|| "default".to_string());
    if closed {
        state.lifecycle.record_closed(&window_id);
    } else {
        state.lifecycle.record_heartbeat(&window_id);
    }
    json_response(StatusCode::OK, &serde_json::json!({ "ok": true }))
}

async fn handle_open_tui(state: Arc<DesktopState>, req: Request<Incoming>) -> Response<BridgeBody> {
    let bytes = match req.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "failed reading request body: {err}"
            )));
        }
    };
    let parsed: OpenTuiRequest = match serde_json::from_slice(&bytes) {
        Ok(val) => val,
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "invalid JSON body: {err}"
            )));
        }
    };
    if let Err(err) = validate_desktop_session_id(&parsed.session_id) {
        return error_response(err);
    }
    let bridge_url = state.effective_bridge_url();
    match state.spawner.spawn_tui(&bridge_url, &parsed.session_id) {
        Ok(res) => json_response(StatusCode::OK, &res),
        Err(err) => error_response(err),
    }
}

async fn proxy_to_bridge(base_url: &Url, req: Request<Incoming>) -> Response<BridgeBody> {
    let method = req.method().clone();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string());
    let req_content_type = req.headers().get(CONTENT_TYPE).cloned();
    let req_accept = req.headers().get(ACCEPT).cloned();
    let is_sse_path = req.uri().path().ends_with("/events");

    let body_bytes = match req.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "failed reading request body: {err}"
            )));
        }
    };

    let host = match base_url.host_str() {
        Some(h) => h.trim_matches(['[', ']']),
        None => {
            return error_response(DesktopError::InvalidUrl(
                "attached bridge_url missing host".to_string(),
            ));
        }
    };
    let port = base_url.port_or_known_default().unwrap_or(80);
    let host_header = format!("{host}:{port}");

    let stream = match timeout(
        Duration::from_millis(UPSTREAM_CONNECT_TIMEOUT_MS),
        TcpStream::connect((host, port)),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(err)) => {
            return error_response(DesktopError::Upstream(format!(
                "connect failed to {host_header}: {err}"
            )));
        }
        Err(_) => {
            return error_response(DesktopError::Upstream(format!(
                "connect timed out to {host_header}"
            )));
        }
    };

    let io = TokioIo::new(stream);
    let (mut sender, conn) = match client_http1::handshake(io).await {
        Ok(pair) => pair,
        Err(err) => {
            return error_response(DesktopError::Upstream(format!("handshake failed: {err}")));
        }
    };
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(&path_and_query)
        .header(HOST, &host_header);
    if let Some(ct) = req_content_type {
        builder = builder.header(CONTENT_TYPE, ct);
    }
    if let Some(ac) = req_accept {
        builder = builder.header(ACCEPT, ac);
    }
    let upstream_req = match builder.body(Full::new(body_bytes)) {
        Ok(r) => r,
        Err(err) => return error_response(DesktopError::InvalidRequest(err.to_string())),
    };

    let resp = match timeout(
        Duration::from_millis(UPSTREAM_CONNECT_TIMEOUT_MS),
        sender.send_request(upstream_req),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            return error_response(DesktopError::Upstream(format!(
                "upstream request error: {err}"
            )));
        }
        Err(_) => {
            return error_response(DesktopError::Upstream(
                "upstream response header timeout".to_string(),
            ));
        }
    };

    let status = resp.status();
    let content_type = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let is_sse = is_sse_path || content_type.contains("text/event-stream");

    if is_sse {
        let mut body = resp.into_body();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(frame_res) = body.frame().await {
                match frame_res {
                    Ok(frame) => {
                        if let Ok(data) = frame.into_data()
                            && tx.send(data).is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        return Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "text/event-stream")
            .header(CACHE_CONTROL, "no-store")
            .body(BridgeBody::sse_body(rx))
            .expect("build proxied SSE response");
    }

    let bytes = match timeout(
        Duration::from_millis(UPSTREAM_BODY_TIMEOUT_MS),
        resp.into_body().collect(),
    )
    .await
    {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(err)) => {
            return error_response(DesktopError::Upstream(format!("read upstream body: {err}")));
        }
        Err(_) => {
            return error_response(DesktopError::Upstream("upstream body timeout".to_string()));
        }
    };

    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .body(BridgeBody::single_body(bytes))
        .expect("build proxied response")
}

fn json_response<T: Serialize>(status: StatusCode, payload: &T) -> Response<BridgeBody> {
    let bytes = serde_json::to_vec(payload).expect("serialize JSON response");
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .header(CACHE_CONTROL, "no-store")
        .body(BridgeBody::single_body(Bytes::from(bytes)))
        .expect("build JSON response")
}

fn error_response(err: DesktopError) -> Response<BridgeBody> {
    let status = match &err {
        DesktopError::NonLoopbackForbidden(_) => StatusCode::FORBIDDEN,
        DesktopError::InvalidRequest(_) | DesktopError::InvalidUrl(_) => StatusCode::BAD_REQUEST,
        DesktopError::Upstream(_) => StatusCode::BAD_GATEWAY,
        DesktopError::Launcher(_) => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    json_response(
        status,
        &serde_json::json!({
            "ok": false,
            "error": err.to_string(),
        }),
    )
}
