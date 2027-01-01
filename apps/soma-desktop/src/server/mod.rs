mod engineering;
mod gateway_routes;
mod lifecycle;
mod metadata;
mod native_desktop;
mod proxy;
mod route_handlers;
mod secret_vault;
mod ui_prefs;

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HeaderValue, SET_COOKIE, WWW_AUTHENTICATE,
};
use http::{Method, Request, Response, StatusCode};
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
#[cfg(feature = "embedded-bridge")]
use soma_core::{BridgeBody, route_bridge_request};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::security::{
    DesktopSecurity, SecurityRejection, apply_security_headers, max_body_bytes_for_path,
};
use crate::{
    DesktopBackend, DesktopError, DesktopMeta, DesktopServerConfig, SOMA_DESKTOP_VERSION,
    TuiSpawner, assets, detect_shell_metadata, parse_loopback_http_url,
};

pub use self::lifecycle::DesktopServerHandle;
use self::lifecycle::WindowLifecycle;
use self::proxy::proxy_to_bridge;
use self::route_handlers::{
    error_response, fallback_internal_error, json_response, read_body_with_limit,
};

#[derive(Debug)]
pub(super) enum DesktopBody {
    Single(Option<Bytes>),
    BoundedSse(mpsc::Receiver<Bytes>),
    #[cfg(feature = "embedded-bridge")]
    Bridge(BridgeBody),
}

impl DesktopBody {
    fn single_body(bytes: Bytes) -> Self {
        Self::Single(Some(bytes))
    }

    pub(super) fn bounded_sse(rx: mpsc::Receiver<Bytes>) -> Self {
        Self::BoundedSse(rx)
    }
}

impl Body for DesktopBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            Self::Single(slot) => Poll::Ready(slot.take().map(|bytes| Ok(Frame::data(bytes)))),
            Self::BoundedSse(rx) => match rx.poll_recv(cx) {
                Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            },
            #[cfg(feature = "embedded-bridge")]
            Self::Bridge(inner) => Pin::new(inner).poll_frame(cx),
        }
    }
}

#[derive(Debug)]
pub(super) struct DesktopState {
    pub(super) backend: DesktopBackend,
    pub(super) spawner: Arc<dyn TuiSpawner>,
    #[cfg_attr(not(feature = "embedded-bridge"), allow(dead_code))]
    pub(super) self_url: String,
    pub(super) engine_url: Option<String>,
    pub(super) data_dir: std::path::PathBuf,
    pub(super) vault_path: std::path::PathBuf,
    pub(super) lifecycle: Arc<WindowLifecycle>,
    pub(super) security: DesktopSecurity,
}

impl DesktopState {
    pub(super) fn effective_bridge_url(&self) -> String {
        match &self.backend {
            #[cfg(feature = "embedded-bridge")]
            DesktopBackend::Embedded(_) => self.self_url.clone(),
            DesktopBackend::Attached { bridge_url } => {
                bridge_url.as_str().trim_end_matches('/').to_string()
            }
        }
    }

    pub(super) fn meta(&self) -> DesktopMeta {
        let (shell_kind, shell_detected) = detect_shell_metadata();
        let mode = match &self.backend {
            #[cfg(feature = "embedded-bridge")]
            DesktopBackend::Embedded(_) => "embedded",
            DesktopBackend::Attached { .. } => "attached",
        };
        DesktopMeta {
            app: "axon-soma-desktop".to_string(),
            version: SOMA_DESKTOP_VERSION.to_string(),
            license: "LicenseRef-MITNC-1.1".to_string(),
            mode: mode.to_string(),
            bridge_url: self.effective_bridge_url(),
            engine_url: self.engine_url.clone(),
            shell_kind,
            shell_detected,
            tui_binary_detected: self.spawner.tui_binary_detected(),
        }
    }
}

async fn restore_embedded_gateway_from_vault(
    backend: &DesktopBackend,
    vault_path: &std::path::Path,
) {
    #[cfg(feature = "embedded-bridge")]
    {
        let DesktopBackend::Embedded(bridge) = backend else {
            return;
        };
        let status = bridge.gateway_status();
        if status.has_auth {
            return;
        }
        let cfg_gw = bridge.config_view().config.gateway;
        let (
            provider_id,
            endpoint_url,
            default_model,
            api_format,
            api_key_env,
            timeout_ms,
            reasoning_effort,
            thinking_budget_tokens,
        ) = if let Some(gw) = cfg_gw {
            (
                gw.provider_id,
                gw.endpoint_url,
                gw.default_model,
                gw.api_format,
                gw.api_key_env,
                gw.timeout_ms,
                gw.reasoning_effort,
                gw.thinking_budget_tokens,
            )
        } else if status.configured {
            let (Some(p), Some(e), Some(m)) = (
                status.provider_id,
                status.endpoint_url,
                status.default_model,
            ) else {
                return;
            };
            (
                p,
                e,
                m,
                status.api_format.unwrap_or_default(),
                None,
                None,
                status.reasoning_effort,
                status.thinking_budget_tokens,
            )
        } else {
            return;
        };
        let pid = provider_id.trim().to_string();
        let ep = endpoint_url.trim().to_string();
        let model = default_model.trim().to_string();
        if pid.is_empty() || ep.is_empty() || model.is_empty() {
            return;
        }
        let norm_id = pid.split_whitespace().collect::<Vec<_>>().join("-");
        let mut candidates = vec![pid.clone()];
        if !norm_id.is_empty() && norm_id != pid {
            candidates.push(norm_id);
        }
        let vp = vault_path.to_path_buf();
        let secret = tokio::task::spawn_blocking(move || {
            for cid in candidates {
                if let Ok(Some(val)) = secret_vault::load_secret(&vp, &cid)
                    && !val.trim().is_empty()
                {
                    return Some(val);
                }
            }
            None
        })
        .await
        .ok()
        .flatten();
        if let Some(api_key) = secret {
            let _ = bridge.configure_gateway(axon_protocol::ConfigureGatewayRequest {
                clear: false,
                provider_id: Some(pid),
                endpoint_url: Some(ep),
                default_model: Some(model),
                api_format,
                api_key: Some(api_key),
                api_key_env,
                timeout_ms,
                reasoning_effort,
                thinking_budget_tokens,
                ..Default::default()
            });
        }
    }
    #[cfg(not(feature = "embedded-bridge"))]
    {
        let _ = (backend, vault_path);
    }
}

fn validate_loopback_host(host: &str) -> Result<(), DesktopError> {
    let trimmed = host.trim();
    match trimmed {
        "127.0.0.1" | "::1" | "localhost" => Ok(()),
        _ => Err(DesktopError::NonLoopbackForbidden(trimmed.to_string())),
    }
}

/// Starts the loopback-only HTTP/1.1 + SSE server hosting the Axon Soma dual-mode UI.
pub async fn start_desktop_server(
    backend: DesktopBackend,
    spawner: Arc<dyn TuiSpawner>,
    config: DesktopServerConfig,
) -> Result<DesktopServerHandle, DesktopError> {
    validate_loopback_host(&config.host)?;
    #[cfg_attr(not(feature = "embedded-bridge"), allow(irrefutable_let_patterns))]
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

    let security = DesktopSecurity::new(addr.port(), !cfg!(test));
    let auth_token = security.auth_token().to_string();
    let vault_path = secret_vault::resolve_vault_path(&config.data_dir);
    restore_embedded_gateway_from_vault(&backend, &vault_path).await;
    let lifecycle = Arc::new(WindowLifecycle::default());
    let state = Arc::new(DesktopState {
        backend,
        spawner,
        self_url: format!("http://{addr}"),
        engine_url: config.engine_url,
        data_dir: config.data_dir,
        vault_path,
        lifecycle: Arc::clone(&lifecycle),
        security,
    });

    let task = tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            };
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

    Ok(DesktopServerHandle::new(addr, auth_token, lifecycle, task))
}

fn is_canonical_request_path(path: &str) -> bool {
    path.starts_with('/') && !path.contains("//")
}

async fn drain_oversized_body(mut body: Incoming, max_drain_bytes: usize) {
    use http_body_util::BodyExt;

    let mut drained = 0usize;
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), async {
        while drained < max_drain_bytes {
            match body.frame().await {
                Some(Ok(frame)) => {
                    if let Some(chunk) = frame.data_ref() {
                        drained = drained.saturating_add(chunk.len());
                    }
                }
                Some(Err(_)) | None => break,
            }
        }
    })
    .await;
}

async fn route_desktop_request(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    if let Err(rej) = state.security.validate_request(&req) {
        if rej.status == StatusCode::PAYLOAD_TOO_LARGE {
            let max_body = max_body_bytes_for_path(req.uri().path());
            drain_oversized_body(req.into_body(), max_body.saturating_add(64 * 1024)).await;
        }
        return security_error_response(rej);
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();
    if !is_canonical_request_path(&path) {
        return error_response(DesktopError::InvalidRequest(
            "non-canonical request path".to_string(),
        ));
    }
    let max_body = max_body_bytes_for_path(&path);
    if req.body().size_hint().lower() > max_body as u64 {
        drain_oversized_body(req.into_body(), max_body.saturating_add(64 * 1024)).await;
        return error_response(DesktopError::PayloadTooLarge(format!(
            "request body exceeds limit of {max_body} bytes"
        )));
    }

    if method == Method::GET
        && let Some((content_type, body)) = assets::lookup_asset(&path)
    {
        return serve_static_asset(&state, &path, content_type, body);
    }

    match (&method, path.as_str()) {
        (&Method::POST, "/desktop/engineering") => engineering::handle(req).await,
        (&Method::GET, "/desktop/meta") => {
            let state_bg = Arc::clone(&state);
            match tokio::task::spawn_blocking(move || state_bg.meta()).await {
                Ok(meta) => json_response(StatusCode::OK, &meta),
                Err(_) => error_response(DesktopError::Io("desktop meta probe failed".into())),
            }
        }
        (&Method::GET, "/desktop/engine-overview") => {
            route_handlers::handle_engine_overview(state).await
        }
        (&Method::GET, "/desktop/diagnostics") => route_handlers::handle_diagnostics(state).await,
        (&Method::GET, "/desktop/system-metrics") => {
            native_desktop::handle_system_metrics(Arc::clone(&state)).await
        }
        (&Method::GET, "/desktop/workspace-files") => {
            route_handlers::handle_workspace_files(state, req).await
        }
        (&Method::GET, "/desktop/workspace-tree") => {
            let query = req.uri().query().unwrap_or("").to_string();
            match route_handlers::resolve_active_workspace_root(&state).await {
                Ok(root) => native_desktop::handle_workspace_tree(root, &query).await,
                Err(err) => error_response(err),
            }
        }
        (&Method::GET, "/desktop/workspace-git-info") => {
            match route_handlers::resolve_active_workspace_root(&state).await {
                Ok(root) => native_desktop::handle_workspace_git_info(root).await,
                Err(err) => error_response(err),
            }
        }
        (&Method::POST, "/desktop/reveal-path") => {
            match route_handlers::resolve_active_workspace_root(&state).await {
                Ok(root) => native_desktop::handle_reveal_path(root, req).await,
                Err(err) => error_response(err),
            }
        }
        (&Method::POST, "/desktop/open-tui") => route_handlers::handle_open_tui(state, req).await,
        (&Method::POST, "/desktop/pick-folder") => native_desktop::handle_pick_folder(req).await,
        (&Method::POST, "/desktop/capture-screenshot") => {
            native_desktop::handle_capture_screenshot(req).await
        }
        (&Method::POST, "/desktop/notify") => native_desktop::handle_notify(req).await,
        (&Method::GET, "/desktop/vault/status") => {
            let vp = state.vault_path.clone();
            match tokio::task::spawn_blocking(move || secret_vault::vault_status(&vp)).await {
                Ok(status) => json_response(StatusCode::OK, &status),
                Err(_) => error_response(DesktopError::Io("vault status task failed".into())),
            }
        }
        (&Method::POST, "/desktop/vault/delete") => {
            gateway_routes::handle_vault_delete(state, req).await
        }
        (&Method::POST, "/desktop/gateway/activate") => {
            gateway_routes::handle_desktop_gateway_activate(state, req).await
        }
        (&Method::POST, "/desktop/gateway/test") => {
            gateway_routes::handle_desktop_gateway_test(state, req).await
        }
        (&Method::GET, "/desktop/discover-local-models") => {
            let resp = secret_vault::discover_local_models().await;
            json_response(StatusCode::OK, &resp)
        }
        (&Method::POST, "/desktop/heartbeat") => {
            route_handlers::handle_window_event(state, req, false).await
        }
        (&Method::POST, "/desktop/window-closed") => {
            route_handlers::handle_window_event(state, req, true).await
        }
        (&Method::GET, "/desktop/ui-prefs") => ui_prefs::handle_get_ui_prefs(state).await,
        (&Method::POST, "/desktop/ui-prefs") => ui_prefs::handle_post_ui_prefs(state, req).await,
        #[cfg(feature = "embedded-bridge")]
        (_, p) if p.starts_with("/desktop/v022/") => {
            let mut resp = crate::v022_http::handle_v022_http(
                req,
                state.engine_url.as_deref(),
                &state.data_dir,
            )
            .await
            .map(DesktopBody::Bridge);
            apply_security_headers(resp.headers_mut(), None);
            resp
        }
        _ => forward_to_backend(&state.backend, req).await,
    }
}

fn serve_static_asset(
    state: &DesktopState,
    path: &str,
    content_type: &'static str,
    body: &'static [u8],
) -> Response<DesktopBody> {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .header(CACHE_CONTROL, "no-store");
    if (path == "/" || path == "/index.html")
        && let Ok(cookie_val) = HeaderValue::from_str(&state.security.session_cookie_header())
    {
        builder = builder.header(SET_COOKIE, cookie_val);
    }
    match builder.body(DesktopBody::single_body(Bytes::from_static(body))) {
        Ok(mut resp) => {
            apply_security_headers(resp.headers_mut(), Some(state.security.csp_header()));
            resp
        }
        Err(_) => fallback_internal_error(),
    }
}

async fn forward_to_backend(
    backend: &DesktopBackend,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    match backend {
        #[cfg(feature = "embedded-bridge")]
        DesktopBackend::Embedded(bridge) => {
            let mut resp = route_bridge_request(Arc::clone(bridge), req)
                .await
                .map(DesktopBody::Bridge);
            if !resp.headers().contains_key(CACHE_CONTROL) {
                resp.headers_mut()
                    .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            }
            apply_security_headers(resp.headers_mut(), None);
            resp
        }
        DesktopBackend::Attached { bridge_url } => proxy_to_bridge(bridge_url, req, None).await,
    }
}

fn security_error_response(rej: SecurityRejection) -> Response<DesktopBody> {
    let mut resp = json_response(
        rej.status,
        &serde_json::json!({ "ok": false, "error": rej.message }),
    );
    if rej.www_authenticate {
        resp.headers_mut().insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"axon-soma\""),
        );
    }
    if rej.status == StatusCode::PAYLOAD_TOO_LARGE {
        resp.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use crate::security::TOKEN_HEADER_NAME;
    use crate::{DEFAULT_MAX_BODY_BYTES, OpenTuiResponse, WINDOW_EVENT_MAX_BODY_BYTES};

    #[derive(Debug)]
    struct NoopSpawner;

    impl TuiSpawner for NoopSpawner {
        fn spawn_tui(
            &self,
            _bridge_url: &str,
            _session_id: &str,
        ) -> Result<OpenTuiResponse, DesktopError> {
            Err(DesktopError::Launcher("noop".to_string()))
        }

        fn tui_binary_detected(&self) -> bool {
            false
        }
    }

    async fn send_raw_http(addr: SocketAddr, raw: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.expect("connect server");
        stream.write_all(raw.as_bytes()).await.expect("write req");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read resp");
        let text = String::from_utf8_lossy(&buf).into_owned();
        let status_line = text.lines().next().unwrap_or("");
        let code = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (code, text)
    }

    #[tokio::test]
    async fn non_canonical_slash_paths_cannot_bypass_security_or_reach_backend() {
        let backend_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind dummy backend");
        let backend_addr = backend_listener.local_addr().expect("backend addr");
        let backend_hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&backend_hits);
        let backend_task = tokio::spawn(async move {
            while let Ok((_stream, _)) = backend_listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
            }
        });

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind desktop server");
        let addr = listener.local_addr().expect("desktop addr");
        let security = DesktopSecurity::new(addr.port(), true);
        let token = security.auth_token().to_string();
        let tmp = tempfile::tempdir().expect("tempdir");
        let state = Arc::new(DesktopState {
            backend: DesktopBackend::Attached {
                bridge_url: url::Url::parse(&format!("http://{backend_addr}"))
                    .expect("backend url"),
            },
            spawner: Arc::new(NoopSpawner),
            self_url: format!("http://{addr}"),
            engine_url: None,
            data_dir: tmp.path().to_path_buf(),
            vault_path: tmp.path().join("vault.json"),
            lifecycle: Arc::new(WindowLifecycle::default()),
            security,
        });
        let server_task = tokio::spawn(async move {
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

        let over_default = DEFAULT_MAX_BODY_BYTES + 1;
        let over_window = WINDOW_EVENT_MAX_BODY_BYTES + 1;
        for path in ["//v1/sessions", "///v1/gateway", "//desktop/meta"] {
            let (code, body) = send_raw_http(
                addr,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                    addr.port()
                ),
            )
            .await;
            assert_eq!(code, 401, "expected 401 for unauth {path}: {body}");

            let (code, body) = send_raw_http(
                addr,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{TOKEN_HEADER_NAME}: {token}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n",
                    addr.port()
                ),
            )
            .await;
            assert_eq!(code, 403, "expected 403 for bad origin {path}: {body}");

            let (code, body) = send_raw_http(
                addr,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{TOKEN_HEADER_NAME}: {token}\r\nSec-Fetch-Site: cross-site\r\nConnection: close\r\n\r\n",
                    addr.port()
                ),
            )
            .await;
            assert_eq!(code, 403, "expected 403 for bad fetch-site {path}: {body}");

            let (code, body) = send_raw_http(
                addr,
                &format!(
                    "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{TOKEN_HEADER_NAME}: {token}\r\nContent-Length: {over_default}\r\nConnection: close\r\n\r\n",
                    addr.port()
                ),
            )
            .await;
            assert_eq!(code, 413, "expected 413 for oversized {path}: {body}");

            let (code, body) = send_raw_http(
                addr,
                &format!(
                    "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{TOKEN_HEADER_NAME}: {token}\r\nOrigin: http://127.0.0.1:{}\r\nSec-Fetch-Site: same-origin\r\nConnection: close\r\n\r\n",
                    addr.port(),
                    addr.port()
                ),
            )
            .await;
            assert_eq!(code, 400, "expected 400 for non-canonical {path}: {body}");
        }

        let (code, body) = send_raw_http(
            addr,
            &format!(
                "POST //desktop/heartbeat HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{TOKEN_HEADER_NAME}: {token}\r\nContent-Length: {over_window}\r\nConnection: close\r\n\r\n",
                addr.port()
            ),
        )
        .await;
        assert_eq!(code, 413, "expected 413 for //desktop/heartbeat: {body}");

        let (code, body) = send_raw_http(
            addr,
            &format!(
                "GET /v1//sessions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{TOKEN_HEADER_NAME}: {token}\r\nConnection: close\r\n\r\n",
                addr.port()
            ),
        )
        .await;
        assert_eq!(code, 400, "expected 400 for /v1//sessions: {body}");

        assert_eq!(backend_hits.load(Ordering::SeqCst), 0);
        server_task.abort();
        backend_task.abort();
    }
}
