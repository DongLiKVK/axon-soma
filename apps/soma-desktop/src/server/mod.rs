mod lifecycle;
mod native_desktop;
mod proxy;
mod secret_vault;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use http::header::{
    CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HeaderValue, SET_COOKIE, WWW_AUTHENTICATE,
};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use soma_core::{BridgeBody, BridgeServerConfig, route_bridge_request};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::security::{
    DesktopSecurity, SecurityRejection, apply_security_headers, max_body_bytes_for_path,
};
use crate::{
    DEFAULT_MAX_BODY_BYTES, DesktopBackend, DesktopError, DesktopMeta, DesktopServerConfig,
    DiagnosticsResponse, EngineOverviewResponse, OpenTuiRequest, SOMA_DESKTOP_VERSION,
    STANDALONE_POOL_LABEL, TuiSpawner, WINDOW_EVENT_MAX_BODY_BYTES, assets, detect_shell_metadata,
    parse_loopback_http_url, redact_diagnostics_text, validate_desktop_session_id,
};

use self::lifecycle::{WindowLifecycle, WindowLifecyclePayload};
use self::proxy::{fetch_upstream_json, post_upstream_json, proxy_to_bridge};

#[derive(Debug)]
pub(super) enum DesktopBody {
    Single(Option<Bytes>),
    BoundedSse(mpsc::Receiver<Bytes>),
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
            Self::Bridge(inner) => Pin::new(inner).poll_frame(cx),
        }
    }
}

/// Running handle to the loopback desktop workbench HTTP/1.1 + SSE server.
#[derive(Debug)]
pub struct DesktopServerHandle {
    addr: SocketAddr,
    auth_token: String,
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

    /// Returns the per-launch session token accepted for `/v1/*` and `/desktop/*`.
    #[must_use]
    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    /// Resolves once at least one desktop window has connected and all windows remain closed
    /// (or stale past `stale_after`) for `grace_period`, or if no window connects before the
    /// default startup timeout.
    pub async fn wait_for_all_windows_closed(&self, grace_period: Duration, stale_after: Duration) {
        self.lifecycle
            .wait_for_all_windows_closed(grace_period, stale_after)
            .await;
    }

    /// Same as [`Self::wait_for_all_windows_closed`], with an explicit `startup_timeout` before
    /// exiting when no window ever connects.
    pub async fn wait_for_all_windows_closed_with_startup_timeout(
        &self,
        grace_period: Duration,
        stale_after: Duration,
        startup_timeout: Duration,
    ) {
        self.lifecycle
            .wait_for_all_windows_closed_with_startup_timeout(
                grace_period,
                stale_after,
                startup_timeout,
            )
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
    vault_path: std::path::PathBuf,
    lifecycle: Arc<WindowLifecycle>,
    security: DesktopSecurity,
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
        let (shell_kind, shell_detected) = detect_shell_metadata();
        let mode = match &self.backend {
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

    let security = DesktopSecurity::new(addr.port(), !cfg!(test));
    let auth_token = security.auth_token().to_string();
    let vault_path = secret_vault::resolve_vault_path(&config.data_dir);
    let lifecycle = Arc::new(WindowLifecycle::default());
    let state = Arc::new(DesktopState {
        backend,
        spawner,
        self_url: format!("http://{addr}"),
        engine_url: config.engine_url,
        vault_path,
        lifecycle: Arc::clone(&lifecycle),
        security,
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
        auth_token,
        lifecycle,
        task,
    })
}

async fn route_desktop_request(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    if let Err(rej) = state.security.validate_request(&req) {
        return security_error_response(rej);
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let max_body = max_body_bytes_for_path(&path);
    if req.body().size_hint().lower() > max_body as u64 {
        return error_response(DesktopError::PayloadTooLarge(format!(
            "request body exceeds limit of {max_body} bytes"
        )));
    }

    if method == Method::GET
        && let Some((content_type, body)) = assets::lookup_asset(&path)
    {
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, content_type)
            .header(CACHE_CONTROL, "no-store");
        if (path == "/" || path == "/index.html")
            && let Ok(cookie_val) = HeaderValue::from_str(&state.security.session_cookie_header())
        {
            builder = builder.header(SET_COOKIE, cookie_val);
        }
        return match builder.body(DesktopBody::single_body(Bytes::from_static(body))) {
            Ok(mut resp) => {
                apply_security_headers(resp.headers_mut(), Some(state.security.csp_header()));
                resp
            }
            Err(_) => fallback_internal_error(),
        };
    }

    if method == Method::GET && path == "/desktop/meta" {
        let state_bg = Arc::clone(&state);
        return match tokio::task::spawn_blocking(move || state_bg.meta()).await {
            Ok(meta) => json_response(StatusCode::OK, &meta),
            Err(_) => error_response(DesktopError::Io(
                "desktop metadata probe task failed".to_string(),
            )),
        };
    }

    if method == Method::GET && path == "/desktop/engine-overview" {
        return handle_engine_overview(state).await;
    }

    if method == Method::GET && path == "/desktop/diagnostics" {
        return handle_diagnostics(state).await;
    }

    if method == Method::GET && path == "/desktop/workspace-files" {
        return match &state.backend {
            DesktopBackend::Embedded(bridge) => {
                let query = req.uri().query().unwrap_or("");
                let (q, limit) = parse_simple_files_query(query);
                let bridge_bg = Arc::clone(bridge);
                match tokio::task::spawn_blocking(move || bridge_bg.workspace_files(&q, limit))
                    .await
                {
                    Ok(Ok(payload)) => json_response(StatusCode::OK, &payload),
                    Ok(Err(err)) => error_response(DesktopError::from(err)),
                    Err(_) => error_response(DesktopError::Io(
                        "workspace file indexing task failed".to_string(),
                    )),
                }
            }
            DesktopBackend::Attached { bridge_url } => {
                proxy_to_bridge(bridge_url, req, Some("/v1/workspace/files")).await
            }
        };
    }

    if method == Method::GET && path == "/desktop/workspace-tree" {
        let query = req.uri().query().unwrap_or("").to_string();
        return match resolve_active_workspace_root(&state).await {
            Ok(root) => native_desktop::handle_workspace_tree(root, &query).await,
            Err(err) => error_response(err),
        };
    }

    if method == Method::GET && path == "/desktop/workspace-git-info" {
        return match resolve_active_workspace_root(&state).await {
            Ok(root) => native_desktop::handle_workspace_git_info(root).await,
            Err(err) => error_response(err),
        };
    }

    if method == Method::POST && path == "/desktop/reveal-path" {
        return match resolve_active_workspace_root(&state).await {
            Ok(root) => native_desktop::handle_reveal_path(root, req).await,
            Err(err) => error_response(err),
        };
    }

    if method == Method::POST && path == "/desktop/open-tui" {
        return handle_open_tui(state, req).await;
    }

    if method == Method::POST && path == "/desktop/pick-folder" {
        return native_desktop::handle_pick_folder(req).await;
    }

    if method == Method::POST && path == "/desktop/capture-screenshot" {
        return native_desktop::handle_capture_screenshot(req).await;
    }

    if method == Method::POST && path == "/desktop/notify" {
        return native_desktop::handle_notify(req).await;
    }

    if method == Method::GET && path == "/desktop/vault/status" {
        let vault_path = state.vault_path.clone();
        return match tokio::task::spawn_blocking(move || secret_vault::vault_status(&vault_path))
            .await
        {
            Ok(status) => json_response(StatusCode::OK, &status),
            Err(_) => error_response(DesktopError::Io("vault status task failed".to_string())),
        };
    }

    if method == Method::POST && path == "/desktop/vault/delete" {
        return handle_vault_delete(state, req).await;
    }

    if method == Method::POST && path == "/desktop/gateway/activate" {
        return handle_desktop_gateway_activate(state, req).await;
    }

    if method == Method::POST && path == "/desktop/gateway/test" {
        return handle_desktop_gateway_test(state, req).await;
    }

    if method == Method::GET && path == "/desktop/discover-local-models" {
        let resp = secret_vault::discover_local_models().await;
        return json_response(StatusCode::OK, &resp);
    }

    if method == Method::POST && path == "/desktop/heartbeat" {
        return handle_window_event(state, req, false).await;
    }

    if method == Method::POST && path == "/desktop/window-closed" {
        return handle_window_event(state, req, true).await;
    }

    match &state.backend {
        DesktopBackend::Embedded(bridge) => {
            let mut resp = route_bridge_request(Arc::clone(bridge), req)
                .await
                .map(DesktopBody::Bridge);
            apply_security_headers(resp.headers_mut(), None);
            resp
        }
        DesktopBackend::Attached { bridge_url } => proxy_to_bridge(bridge_url, req, None).await,
    }
}

async fn resolve_active_workspace_root(
    state: &DesktopState,
) -> Result<std::path::PathBuf, DesktopError> {
    match &state.backend {
        DesktopBackend::Embedded(bridge) => Ok(std::path::PathBuf::from(
            bridge
                .tools_overview()
                .map_err(DesktopError::from)?
                .workspace_root,
        )),
        DesktopBackend::Attached { bridge_url } => {
            let val = fetch_upstream_json(bridge_url, "/v1/tools")
                .await
                .ok_or_else(|| {
                    DesktopError::Upstream("failed to query upstream workspace root".to_string())
                })?;
            let root = val
                .get("workspace_root")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    DesktopError::Upstream("upstream missing workspace_root".to_string())
                })?;
            Ok(std::path::PathBuf::from(root))
        }
    }
}

fn standalone_overview(engine_configured: bool) -> EngineOverviewResponse {
    EngineOverviewResponse {
        available: false,
        mode: "standalone".to_string(),
        label: STANDALONE_POOL_LABEL.to_string(),
        engine_configured,
        status: None,
        jobs: None,
        swarm: None,
        require_axon_engine_for_subagents: true,
        missions: Vec::new(),
    }
}

async fn handle_engine_overview(state: Arc<DesktopState>) -> Response<DesktopBody> {
    let overview = match &state.backend {
        DesktopBackend::Embedded(bridge) => bridge.engine_overview().await,
        DesktopBackend::Attached { bridge_url } => {
            match fetch_upstream_json(bridge_url, "/v1/engine/overview").await {
                Some(val) => serde_json::from_value::<EngineOverviewResponse>(val)
                    .unwrap_or_else(|_| standalone_overview(state.engine_url.is_some())),
                None => standalone_overview(state.engine_url.is_some()),
            }
        }
    };
    json_response(StatusCode::OK, &overview)
}

#[derive(serde::Deserialize)]
struct DesktopGatewayActionRequest {
    #[serde(default)]
    provider_id: Option<String>,
    #[serde(default)]
    endpoint_url: Option<String>,
    #[serde(default)]
    default_model: Option<String>,
    #[serde(default)]
    api_format: soma_core::GatewayApiFormat,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    save_to_vault: bool,
    #[serde(default)]
    use_vault: bool,
    #[serde(default)]
    vault_key_id: Option<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

async fn handle_vault_delete(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let body = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let parsed: secret_vault::VaultDeleteRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "invalid vault delete request: {err}"
            )));
        }
    };
    let vault_path = state.vault_path.clone();
    let provider_id = parsed.provider_id.trim().to_string();
    let pid_for_resp = provider_id.clone();
    match tokio::task::spawn_blocking(move || {
        secret_vault::delete_secret(&vault_path, &provider_id)
    })
    .await
    {
        Ok(Ok(saved_providers)) => json_response(
            StatusCode::OK,
            &secret_vault::VaultDeleteResponse {
                ok: true,
                provider_id: pid_for_resp,
                saved_providers,
            },
        ),
        Ok(Err(err)) => error_response(err),
        Err(_) => error_response(DesktopError::Io("vault delete task failed".to_string())),
    }
}

async fn handle_desktop_gateway_activate(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let body = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let payload: DesktopGatewayActionRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "invalid gateway activate request: {err}"
            )));
        }
    };
    let provider_id = payload
        .provider_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let vault_key_id = payload
        .vault_key_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| provider_id.clone());

    let provided_key = payload
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut vault_saved = false;
    let mut saved_providers = None;

    if payload.save_to_vault
        && let Some(ref key) = provided_key
    {
        let Some(vid) = vault_key_id.clone() else {
            return error_response(DesktopError::InvalidRequest(
                "provider_id is required to save key to vault".to_string(),
            ));
        };
        let vp = state.vault_path.clone();
        let key_clone = key.clone();
        match tokio::task::spawn_blocking(move || secret_vault::save_secret(&vp, &vid, &key_clone))
            .await
        {
            Ok(Ok(list)) => {
                vault_saved = true;
                saved_providers = Some(list);
            }
            Ok(Err(err)) => return error_response(err),
            Err(_) => {
                return error_response(DesktopError::Io("vault save task failed".to_string()));
            }
        }
    }

    let effective_key = if let Some(key) = provided_key {
        Some(key)
    } else if payload.use_vault {
        let Some(vid) = vault_key_id.clone() else {
            return error_response(DesktopError::InvalidRequest(
                "provider_id is required to load key from vault".to_string(),
            ));
        };
        let vp = state.vault_path.clone();
        match tokio::task::spawn_blocking(move || secret_vault::load_secret(&vp, &vid)).await {
            Ok(Ok(secret)) => secret,
            Ok(Err(err)) => return error_response(err),
            Err(_) => {
                return error_response(DesktopError::Io("vault load task failed".to_string()));
            }
        }
    } else {
        None
    };

    let cfg_req = soma_core::ConfigureGatewayRequest {
        clear: false,
        provider_id,
        endpoint_url: payload
            .endpoint_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        default_model: payload
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        api_format: payload.api_format,
        api_key: effective_key,
        api_key_env: payload
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        timeout_ms: payload.timeout_ms,
        ..Default::default()
    };

    let gateway_json = match &state.backend {
        DesktopBackend::Embedded(bridge) => match bridge.configure_gateway(cfg_req) {
            Ok(view) => serde_json::to_value(view).unwrap_or_else(|_| serde_json::json!({})),
            Err(err) => return error_response(DesktopError::from(err)),
        },
        DesktopBackend::Attached { bridge_url } => {
            let upstream_payload = match serde_json::to_value(&cfg_req) {
                Ok(v) => v,
                Err(err) => return error_response(DesktopError::InvalidRequest(err.to_string())),
            };
            match post_upstream_json(bridge_url, "/v1/gateway", &upstream_payload, 10_000).await {
                Ok((status, bytes)) if status.is_success() => {
                    serde_json::from_slice(&bytes).unwrap_or_else(|_| serde_json::json!({}))
                }
                Ok((status, bytes)) => {
                    let msg = serde_json::from_slice::<serde_json::Value>(&bytes)
                        .ok()
                        .and_then(|v| {
                            v.get("error")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| format!("upstream returned HTTP {}", status.as_u16()));
                    return error_response(DesktopError::Upstream(msg));
                }
                Err(err) => return error_response(err),
            }
        }
    };

    let final_saved_providers = match saved_providers {
        Some(list) => list,
        None => {
            let vp = state.vault_path.clone();
            tokio::task::spawn_blocking(move || secret_vault::list_saved_providers(&vp))
                .await
                .unwrap_or_default()
        }
    };

    json_response(
        StatusCode::OK,
        &serde_json::json!({
            "ok": true,
            "gateway": gateway_json,
            "vault_saved": vault_saved,
            "saved_providers": final_saved_providers,
        }),
    )
}

async fn handle_desktop_gateway_test(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let body = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let payload: DesktopGatewayActionRequest = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(err) => {
            return error_response(DesktopError::InvalidRequest(format!(
                "invalid gateway test request: {err}"
            )));
        }
    };
    let provider_id = payload
        .provider_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let vault_key_id = payload
        .vault_key_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| provider_id.clone());

    let provided_key = payload
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let effective_key = if let Some(key) = provided_key {
        Some(key)
    } else if payload.use_vault {
        let Some(vid) = vault_key_id else {
            return error_response(DesktopError::InvalidRequest(
                "provider_id is required to load key from vault".to_string(),
            ));
        };
        let vp = state.vault_path.clone();
        match tokio::task::spawn_blocking(move || secret_vault::load_secret(&vp, &vid)).await {
            Ok(Ok(secret)) => secret,
            Ok(Err(err)) => return error_response(err),
            Err(_) => {
                return error_response(DesktopError::Io("vault load task failed".to_string()));
            }
        }
    } else {
        None
    };

    let test_req = soma_core::TestGatewayRequest {
        provider_id,
        endpoint_url: payload
            .endpoint_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        default_model: payload
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        api_format: payload.api_format,
        api_key: effective_key,
        api_key_env: payload
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        timeout_ms: payload.timeout_ms,
    };

    match &state.backend {
        DesktopBackend::Embedded(bridge) => match bridge.test_gateway_connection(test_req).await {
            Ok(res) => json_response(StatusCode::OK, &res),
            Err(err) => error_response(DesktopError::from(err)),
        },
        DesktopBackend::Attached { bridge_url } => {
            let upstream_payload = match serde_json::to_value(&test_req) {
                Ok(v) => v,
                Err(err) => return error_response(DesktopError::InvalidRequest(err.to_string())),
            };
            match post_upstream_json(bridge_url, "/v1/gateway/test", &upstream_payload, 16_000)
                .await
            {
                Ok((status, bytes)) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                    Ok(val) => json_response(status, &val),
                    Err(_) => error_response(DesktopError::Upstream(format!(
                        "invalid JSON from upstream gateway test (HTTP {})",
                        status.as_u16()
                    ))),
                },
                Err(err) => error_response(err),
            }
        }
    }
}

async fn handle_diagnostics(state: Arc<DesktopState>) -> Response<DesktopBody> {
    let state_meta = Arc::clone(&state);
    let meta = match tokio::task::spawn_blocking(move || state_meta.meta()).await {
        Ok(m) => m,
        Err(_) => {
            return error_response(DesktopError::Io(
                "diagnostics metadata task failed".to_string(),
            ));
        }
    };

    let core_diag = match &state.backend {
        DesktopBackend::Embedded(bridge) => {
            let snap = bridge.diagnostics_snapshot().await;
            serde_json::to_value(snap).unwrap_or_else(|_| serde_json::json!({}))
        }
        DesktopBackend::Attached { bridge_url } => {
            fetch_upstream_json(bridge_url, "/v1/diagnostics")
                .await
                .unwrap_or_else(|| {
                    serde_json::json!({
                        "os": std::env::consts::OS,
                        "arch": std::env::consts::ARCH,
                        "engine": {
                            "mode": "standalone",
                            "available": false,
                            "configured": state.engine_url.is_some(),
                        },
                        "gateway": { "configured": false },
                        "config": { "mode": "attached" },
                        "active_sessions": 0,
                        "extensions": [],
                    })
                })
        }
    };

    let diagnostics = serde_json::json!({
        "app": meta.app,
        "version": meta.version,
        "license": meta.license,
        "os": core_diag["os"].as_str().unwrap_or(std::env::consts::OS),
        "arch": core_diag["arch"].as_str().unwrap_or(std::env::consts::ARCH),
        "desktop_mode": meta.mode,
        "shell_kind": meta.shell_kind,
        "tui_binary_detected": meta.tui_binary_detected,
        "engine": core_diag["engine"],
        "gateway": core_diag["gateway"],
        "config": core_diag["config"],
        "active_sessions": core_diag["active_sessions"].as_u64().unwrap_or(0),
        "extensions": core_diag["extensions"],
    });

    let raw_md = format!(
        "### Axon Soma 诊断信息（已自动脱敏）\n- 版本：`{}` ({})\n- 系统：`{} / {}`\n- 模式：`{}` · Shell：`{}` · TUI 可用：`{}`\n- 算力池：`{}` (configured={})\n- 模型网关：configured=`{}` provider=`{}` format=`{}` model=`{}` endpoint=`{}` has_auth=`{}`\n- 活跃会话数：`{}`\n\n```json\n{}\n```",
        meta.version,
        meta.license,
        diagnostics["os"].as_str().unwrap_or("unknown"),
        diagnostics["arch"].as_str().unwrap_or("unknown"),
        meta.mode,
        meta.shell_kind,
        meta.tui_binary_detected,
        diagnostics["engine"]["mode"]
            .as_str()
            .unwrap_or("standalone"),
        diagnostics["engine"]["configured"],
        diagnostics["gateway"]["configured"],
        diagnostics["gateway"]["provider_id"]
            .as_str()
            .unwrap_or("none"),
        diagnostics["gateway"]["api_format"]
            .as_str()
            .unwrap_or("none"),
        diagnostics["gateway"]["default_model"]
            .as_str()
            .unwrap_or("none"),
        diagnostics["gateway"]["endpoint"]
            .as_str()
            .unwrap_or("none"),
        diagnostics["gateway"]["has_auth"],
        diagnostics["active_sessions"],
        serde_json::to_string_pretty(&diagnostics).unwrap_or_else(|_| "{}".to_string()),
    );

    let report_markdown = redact_diagnostics_text(&raw_md);
    let sanitized_json_str = redact_diagnostics_text(
        &serde_json::to_string(&diagnostics).unwrap_or_else(|_| "{}".to_string()),
    );
    let sanitized_diagnostics = serde_json::from_str(&sanitized_json_str).unwrap_or(diagnostics);

    json_response(
        StatusCode::OK,
        &DiagnosticsResponse {
            ok: true,
            report_markdown,
            diagnostics: sanitized_diagnostics,
        },
    )
}

fn parse_simple_files_query(query: &str) -> (String, usize) {
    let mut q = String::new();
    let mut limit: usize = 24;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "q" => {
                q = url::form_urlencoded::parse(format!("q={v}").as_bytes())
                    .find(|(key, _)| key == "q")
                    .map(|(_, val)| val.trim().to_string())
                    .unwrap_or_default()
            }
            "limit" => {
                if let Ok(parsed) = v.trim().parse::<usize>() {
                    limit = parsed.clamp(1, 50);
                }
            }
            _ => {}
        }
    }
    (q, limit)
}

pub(super) async fn read_body_with_limit(
    mut body: Incoming,
    max_bytes: usize,
) -> Result<Bytes, DesktopError> {
    if body.size_hint().lower() > max_bytes as u64 {
        return Err(DesktopError::PayloadTooLarge(format!(
            "request body exceeds limit of {max_bytes} bytes"
        )));
    }
    let mut buf = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|err| {
            DesktopError::InvalidRequest(format!("failed reading request body: {err}"))
        })?;
        if let Ok(data) = frame.into_data() {
            if buf.len().saturating_add(data.len()) > max_bytes {
                return Err(DesktopError::PayloadTooLarge(format!(
                    "request body exceeds limit of {max_bytes} bytes"
                )));
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(Bytes::from(buf))
}

async fn handle_window_event(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
    closed: bool,
) -> Response<DesktopBody> {
    let bytes = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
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

async fn handle_open_tui(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    let bytes = match read_body_with_limit(req.into_body(), DEFAULT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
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
    let spawner = Arc::clone(&state.spawner);
    let session_id = parsed.session_id;
    match tokio::task::spawn_blocking(move || spawner.spawn_tui(&bridge_url, &session_id)).await {
        Ok(Ok(res)) => json_response(StatusCode::OK, &res),
        Ok(Err(err)) => error_response(err),
        Err(_) => error_response(DesktopError::Launcher(
            "spawn TUI task failed unexpectedly".to_string(),
        )),
    }
}

pub(super) fn fallback_internal_error() -> Response<DesktopBody> {
    let mut resp = Response::new(DesktopBody::single_body(Bytes::from_static(
        br#"{"ok":false,"error":"internal response build error"}"#,
    )));
    *resp.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    apply_security_headers(resp.headers_mut(), None);
    resp
}

fn json_response<T: Serialize>(status: StatusCode, payload: &T) -> Response<DesktopBody> {
    let bytes = match serde_json::to_vec(payload) {
        Ok(b) => b,
        Err(_) => return fallback_internal_error(),
    };
    match Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .header(CACHE_CONTROL, "no-store")
        .body(DesktopBody::single_body(Bytes::from(bytes)))
    {
        Ok(mut resp) => {
            apply_security_headers(resp.headers_mut(), None);
            resp
        }
        Err(_) => fallback_internal_error(),
    }
}

fn security_error_response(rej: SecurityRejection) -> Response<DesktopBody> {
    let mut resp = json_response(
        rej.status,
        &serde_json::json!({
            "ok": false,
            "error": rej.message,
        }),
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

pub(super) fn error_response(err: DesktopError) -> Response<DesktopBody> {
    let status = match &err {
        DesktopError::NonLoopbackForbidden(_) => StatusCode::FORBIDDEN,
        DesktopError::InvalidRequest(_) | DesktopError::InvalidUrl(_) => StatusCode::BAD_REQUEST,
        DesktopError::PayloadTooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        DesktopError::Upstream(_) => StatusCode::BAD_GATEWAY,
        DesktopError::Launcher(_) => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let mut resp = json_response(
        status,
        &serde_json::json!({
            "ok": false,
            "error": err.to_string(),
        }),
    );
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        resp.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }
    resp
}
