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
    DesktopBackend, DesktopError, DesktopMeta, DesktopServerConfig, DiagnosticsResponse,
    EngineOverviewResponse, OpenTuiRequest, SOMA_DESKTOP_VERSION, STANDALONE_POOL_LABEL,
    TuiSpawner, assets, detect_app_shell, parse_loopback_http_url, redact_diagnostics_text,
    redact_endpoint_url, validate_desktop_session_id,
};

const UPSTREAM_CONNECT_TIMEOUT_MS: u64 = 10_000;
const UPSTREAM_BODY_TIMEOUT_MS: u64 = 90_000;
const ENGINE_PROBE_TIMEOUT_MS: u64 = 1_200;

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

    if method == Method::GET && path == "/desktop/engine-overview" {
        return handle_engine_overview(state).await;
    }

    if method == Method::GET && path == "/desktop/diagnostics" {
        return handle_diagnostics(state).await;
    }

    if method == Method::GET && path == "/desktop/workspace-files" {
        let query = req.uri().query().unwrap_or("");
        return handle_workspace_files(state, query).await;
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

    if method == Method::GET && path == "/v1/workspace/git/diff" {
        return match &state.backend {
            DesktopBackend::Embedded(bridge) => match bridge.workspace_diff() {
                Ok(diff) => json_response(StatusCode::OK, &diff),
                Err(err) => error_response(DesktopError::from(err)),
            },
            DesktopBackend::Attached { bridge_url } => {
                proxy_to_bridge_with_path(bridge_url, req, Some("/v1/workspace/diff")).await
            }
        };
    }

    match &state.backend {
        DesktopBackend::Embedded(bridge) => route_bridge_request(Arc::clone(bridge), req).await,
        DesktopBackend::Attached { bridge_url } => proxy_to_bridge(bridge_url, req).await,
    }
}

async fn handle_engine_overview(state: Arc<DesktopState>) -> Response<BridgeBody> {
    let overview = collect_engine_overview(&state).await;
    json_response(StatusCode::OK, &overview)
}

async fn collect_engine_overview(state: &DesktopState) -> EngineOverviewResponse {
    let standalone = |engine_configured: bool| EngineOverviewResponse {
        available: false,
        mode: "standalone".to_string(),
        label: STANDALONE_POOL_LABEL.to_string(),
        engine_configured,
        status: None,
        jobs: None,
        swarm: None,
    };

    match &state.backend {
        DesktopBackend::Embedded(bridge) => {
            if !bridge.has_engine() {
                return standalone(false);
            }
            let status_res = timeout(
                Duration::from_millis(ENGINE_PROBE_TIMEOUT_MS),
                bridge.engine_status(),
            )
            .await;
            let Ok(Ok(status)) = status_res else {
                return standalone(true);
            };
            let jobs = timeout(
                Duration::from_millis(ENGINE_PROBE_TIMEOUT_MS),
                bridge.engine_jobs(),
            )
            .await
            .ok()
            .and_then(Result::ok);
            let swarm = timeout(
                Duration::from_millis(ENGINE_PROBE_TIMEOUT_MS),
                bridge.swarm_projection(),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|s| serde_json::to_value(s).ok());
            EngineOverviewResponse {
                available: status.ok,
                mode: if status.ok {
                    "pool_connected".to_string()
                } else {
                    "standalone".to_string()
                },
                label: if status.ok {
                    format!("Axon 算力池在线 · {} 空闲", status.free_readonly_idle)
                } else {
                    STANDALONE_POOL_LABEL.to_string()
                },
                engine_configured: true,
                status: serde_json::to_value(status).ok(),
                jobs,
                swarm,
            }
        }
        DesktopBackend::Attached { bridge_url } => {
            if state.engine_url.is_none() {
                return standalone(false);
            }
            let Some(status) = fetch_upstream_json(bridge_url, "/v1/engine/status").await else {
                return standalone(true);
            };
            let ok = status
                .get("ok")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if !ok {
                return standalone(true);
            }
            let jobs = fetch_upstream_json(bridge_url, "/v1/engine/jobs").await;
            let swarm = fetch_upstream_json(bridge_url, "/v1/engine/swarm").await;
            let free_ro = status
                .get("freeReadonlyIdle")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            EngineOverviewResponse {
                available: true,
                mode: "pool_connected".to_string(),
                label: format!("Axon 算力池在线 · {free_ro} 空闲"),
                engine_configured: true,
                status: Some(status),
                jobs,
                swarm,
            }
        }
    }
}

async fn fetch_upstream_json(base_url: &Url, path: &str) -> Option<serde_json::Value> {
    let host = base_url.host_str()?.trim_matches(['[', ']']);
    let port = base_url.port_or_known_default().unwrap_or(80);
    let host_header = format!("{host}:{port}");
    let stream = timeout(
        Duration::from_millis(ENGINE_PROBE_TIMEOUT_MS),
        TcpStream::connect((host, port)),
    )
    .await
    .ok()?
    .ok()?;
    let io = TokioIo::new(stream);
    let (mut sender, conn) = client_http1::handshake(io).await.ok()?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header(HOST, &host_header)
        .header(ACCEPT, "application/json")
        .body(Full::new(Bytes::new()))
        .ok()?;
    let resp = timeout(
        Duration::from_millis(ENGINE_PROBE_TIMEOUT_MS),
        sender.send_request(req),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = timeout(
        Duration::from_millis(ENGINE_PROBE_TIMEOUT_MS),
        resp.into_body().collect(),
    )
    .await
    .ok()?
    .ok()?
    .to_bytes();
    serde_json::from_slice(&bytes).ok()
}

async fn handle_diagnostics(state: Arc<DesktopState>) -> Response<BridgeBody> {
    let meta = state.meta();
    let engine_ov = collect_engine_overview(&state).await;

    let (gateway_json, config_json, session_count, extensions_json) = match &state.backend {
        DesktopBackend::Embedded(bridge) => {
            let gw = bridge.gateway_status();
            let cfg = bridge.config_view();
            let ext_ov = bridge.extensions_overview();
            let ext_summary: Vec<serde_json::Value> = ext_ov
                .extensions
                .iter()
                .map(|e| {
                    serde_json::json!({
                        "id": e.id,
                        "version": e.version,
                        "enabled": e.enabled,
                        "health": e.health,
                    })
                })
                .collect();
            let gw_redacted = serde_json::json!({
                "configured": gw.configured,
                "provider_id": gw.provider_id,
                "api_format": gw.api_format,
                "default_model": gw.default_model,
                "endpoint": gw.endpoint_url.as_deref().map(redact_endpoint_url),
                "has_auth": gw.has_auth,
            });
            let loaded_files_redacted: Vec<String> = cfg
                .source_report
                .loaded_files
                .iter()
                .map(|f| redact_diagnostics_text(f))
                .collect();
            let cfg_redacted = serde_json::json!({
                "sandbox_profile": cfg.config.sandbox_profile,
                "sandbox_probe": {
                    "requested": cfg.sandbox_probe.requested,
                    "active": cfg.sandbox_probe.active,
                    "backend": cfg.sandbox_probe.backend,
                    "degraded_reason": cfg.sandbox_probe.degraded_reason.as_deref().map(redact_diagnostics_text),
                },
                "source_report": {
                    "loaded_files": loaded_files_redacted,
                    "env_overrides_applied": cfg.source_report.env_overrides_applied,
                    "auto_detected_provider": cfg.source_report.auto_detected_provider,
                    "has_resolved_auth": cfg.source_report.has_resolved_auth,
                },
            });
            (
                gw_redacted,
                cfg_redacted,
                bridge.active_session_count(),
                serde_json::Value::Array(ext_summary),
            )
        }
        DesktopBackend::Attached { bridge_url } => {
            let gw_raw = fetch_upstream_json(bridge_url, "/v1/gateway").await;
            let gw_redacted = match gw_raw {
                Some(v) => serde_json::json!({
                    "configured": v.get("configured").and_then(serde_json::Value::as_bool).unwrap_or(false),
                    "provider_id": v.get("provider_id"),
                    "api_format": v.get("api_format"),
                    "default_model": v.get("default_model"),
                    "endpoint": v.get("endpoint_url").and_then(serde_json::Value::as_str).map(redact_endpoint_url),
                    "has_auth": v.get("has_auth").and_then(serde_json::Value::as_bool).unwrap_or(false),
                }),
                None => serde_json::json!({ "configured": false }),
            };
            let sessions = fetch_upstream_json(bridge_url, "/v1/sessions")
                .await
                .and_then(|v| v.as_array().map(Vec::len))
                .unwrap_or(0);
            (
                gw_redacted,
                serde_json::json!({ "mode": "attached" }),
                sessions,
                serde_json::json!([]),
            )
        }
    };

    let diagnostics = serde_json::json!({
        "app": meta.app,
        "version": meta.version,
        "license": meta.license,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "desktop_mode": meta.mode,
        "shell_kind": meta.shell_kind,
        "tui_binary_detected": meta.tui_binary_detected,
        "engine": {
            "mode": engine_ov.mode,
            "available": engine_ov.available,
            "configured": engine_ov.engine_configured,
        },
        "gateway": gateway_json,
        "config": config_json,
        "active_sessions": session_count,
        "extensions": extensions_json,
    });

    let raw_md = format!(
        "### Axon Soma 诊断信息（已自动脱敏）\n- 版本：`{}` ({})\n- 系统：`{} / {}`\n- 模式：`{}` · Shell：`{}` · TUI 可用：`{}`\n- 算力池：`{}` (configured={})\n- 模型网关：configured=`{}` provider=`{}` format=`{}` model=`{}` endpoint=`{}` has_auth=`{}`\n- 活跃会话数：`{}`\n\n```json\n{}\n```",
        meta.version,
        meta.license,
        std::env::consts::OS,
        std::env::consts::ARCH,
        meta.mode,
        meta.shell_kind,
        meta.tui_binary_detected,
        engine_ov.mode,
        engine_ov.engine_configured,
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
        session_count,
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
    proxy_to_bridge_with_path(base_url, req, None).await
}

async fn proxy_to_bridge_with_path(
    base_url: &Url,
    req: Request<Incoming>,
    path_override: Option<&str>,
) -> Response<BridgeBody> {
    let method = req.method().clone();
    let path_and_query = match path_override {
        Some(override_path) => match req.uri().query() {
            Some(q) => format!("{override_path}?{q}"),
            None => override_path.to_string(),
        },
        None => req
            .uri()
            .path_and_query()
            .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string()),
    };
    let req_content_type = req.headers().get(CONTENT_TYPE).cloned();
    let req_accept = req.headers().get(ACCEPT).cloned();
    let is_sse_path = path_override
        .unwrap_or_else(|| req.uri().path())
        .ends_with("/events");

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

#[derive(Debug, Serialize)]
struct WorkspaceFileItem {
    path: String,
    is_dir: bool,
}

#[derive(Debug, Serialize)]
struct WorkspaceFilesResponse {
    workspace_root: String,
    files: Vec<WorkspaceFileItem>,
    truncated: bool,
}

fn decode_query_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    #[allow(clippy::cast_possible_truncation)]
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_workspace_files_query(query: &str) -> (String, usize) {
    let mut q = String::new();
    let mut limit: usize = 24;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "q" => q = decode_query_component(v).trim().to_string(),
            "limit" => {
                if let Ok(parsed) = decode_query_component(v).trim().parse::<usize>() {
                    limit = parsed.clamp(1, 50);
                }
            }
            _ => {}
        }
    }
    (q, limit)
}

fn is_ignored_dir_name(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "target"
            | "node_modules"
            | ".soma"
            | ".local"
            | "dist"
            | "build"
            | "__pycache__"
            | ".venv"
            | ".next"
            | ".turbo"
    )
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = needle.chars();
    let Some(mut target) = chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == target {
            if let Some(next) = chars.next() {
                target = next;
            } else {
                return true;
            }
        }
    }
    false
}

fn score_workspace_entry(item: &WorkspaceFileItem, q_lower: &str) -> Option<(u8, usize, String)> {
    if q_lower.is_empty() {
        let dir_rank = u8::from(item.is_dir);
        return Some((dir_rank, item.path.len(), item.path.clone()));
    }
    let path_lower = item.path.to_lowercase();
    let base_lower = path_lower.rsplit('/').next().unwrap_or(&path_lower);
    let rank = if base_lower == q_lower {
        0
    } else if base_lower.starts_with(q_lower) {
        1
    } else if base_lower.contains(q_lower) {
        2
    } else if path_lower.contains(q_lower) {
        3
    } else if is_subsequence(q_lower, &path_lower) {
        4
    } else {
        return None;
    };
    Some((rank, item.path.len(), item.path.clone()))
}

fn collect_workspace_files(
    root: &std::path::Path,
    query: &str,
    limit: usize,
) -> (Vec<WorkspaceFileItem>, bool) {
    const MAX_DEPTH: usize = 6;
    const MAX_SCANNED: usize = 2_500;

    let mut queue = std::collections::VecDeque::new();
    queue.push_back((root.to_path_buf(), 0usize));
    let mut scanned: usize = 0;
    let mut truncated = false;
    let mut collected = Vec::new();

    while let Some((dir, depth)) = queue.pop_front() {
        if depth > MAX_DEPTH {
            continue;
        }
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry_res in read_dir {
            let Ok(entry) = entry_res else {
                continue;
            };
            scanned += 1;
            if scanned > MAX_SCANNED {
                truncated = true;
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let is_dir = ft.is_dir();
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_dir && is_ignored_dir_name(&name) {
                continue;
            }
            let entry_path = entry.path();
            let Ok(rel) = entry_path.strip_prefix(root) else {
                continue;
            };
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if rel_str.is_empty() {
                continue;
            }
            collected.push(WorkspaceFileItem {
                path: rel_str,
                is_dir,
            });
            if is_dir && depth < MAX_DEPTH {
                queue.push_back((entry_path, depth + 1));
            }
        }
        if truncated {
            break;
        }
    }

    let q_lower = query.to_lowercase();
    let mut scored: Vec<((u8, usize, String), WorkspaceFileItem)> = collected
        .into_iter()
        .filter_map(|item| score_workspace_entry(&item, &q_lower).map(|key| (key, item)))
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0));
    let files = scored
        .into_iter()
        .take(limit)
        .map(|(_, item)| item)
        .collect();
    (files, truncated)
}

async fn handle_workspace_files(state: Arc<DesktopState>, query: &str) -> Response<BridgeBody> {
    let (q, limit) = parse_workspace_files_query(query);
    let workspace_root = match &state.backend {
        DesktopBackend::Embedded(bridge) => match bridge.tools_overview() {
            Ok(ov) => ov.workspace_root,
            Err(err) => return error_response(DesktopError::from(err)),
        },
        DesktopBackend::Attached { bridge_url } => {
            let Some(ov) = fetch_upstream_json(bridge_url, "/v1/tools").await else {
                return error_response(DesktopError::Upstream(
                    "failed to query upstream workspace root".to_string(),
                ));
            };
            let Some(root) = ov.get("workspace_root").and_then(serde_json::Value::as_str) else {
                return error_response(DesktopError::Upstream(
                    "upstream workspace root missing".to_string(),
                ));
            };
            root.to_string()
        }
    };

    let root_path = std::path::PathBuf::from(&workspace_root);
    let q_owned = q;
    let Ok((files, truncated)) =
        tokio::task::spawn_blocking(move || collect_workspace_files(&root_path, &q_owned, limit))
            .await
    else {
        return error_response(DesktopError::Io(
            "workspace file indexing task failed".to_string(),
        ));
    };

    json_response(
        StatusCode::OK,
        &WorkspaceFilesResponse {
            workspace_root,
            files,
            truncated,
        },
    )
}
