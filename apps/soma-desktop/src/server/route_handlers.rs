use std::path::PathBuf;
use std::sync::Arc;

use http::header::{CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Incoming};
use serde::Serialize;

use crate::security::apply_security_headers;
use crate::{
    DEFAULT_MAX_BODY_BYTES, DesktopBackend, DesktopError, DiagnosticsResponse,
    EngineOverviewResponse, OpenTuiRequest, STANDALONE_POOL_LABEL, WINDOW_EVENT_MAX_BODY_BYTES,
    redact_diagnostics_text, validate_desktop_session_id,
};

use super::lifecycle::WindowLifecyclePayload;
use super::proxy::{fetch_upstream_json, proxy_to_bridge};
use super::{DesktopBody, DesktopState};

pub(super) async fn handle_workspace_files(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
) -> Response<DesktopBody> {
    match &state.backend {
        #[cfg(feature = "embedded-bridge")]
        DesktopBackend::Embedded(bridge) => {
            let query = req.uri().query().unwrap_or("");
            let (q, limit) = parse_simple_files_query(query);
            let bridge_bg = Arc::clone(bridge);
            match tokio::task::spawn_blocking(move || bridge_bg.workspace_files(&q, limit)).await {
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
    }
}

pub(super) async fn resolve_active_workspace_root(
    state: &DesktopState,
) -> Result<PathBuf, DesktopError> {
    match &state.backend {
        #[cfg(feature = "embedded-bridge")]
        DesktopBackend::Embedded(bridge) => Ok(PathBuf::from(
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
            Ok(PathBuf::from(root))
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

pub(super) async fn handle_engine_overview(state: Arc<DesktopState>) -> Response<DesktopBody> {
    let overview = match &state.backend {
        #[cfg(feature = "embedded-bridge")]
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

pub(super) async fn handle_diagnostics(state: Arc<DesktopState>) -> Response<DesktopBody> {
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
        #[cfg(feature = "embedded-bridge")]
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

#[cfg(feature = "embedded-bridge")]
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

pub(super) async fn handle_window_event(
    state: Arc<DesktopState>,
    req: Request<Incoming>,
    closed: bool,
) -> Response<DesktopBody> {
    let bytes = match read_body_with_limit(req.into_body(), WINDOW_EVENT_MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let window_id = if bytes.trim_ascii().is_empty() {
        "default".to_string()
    } else {
        match serde_json::from_slice::<WindowLifecyclePayload>(&bytes) {
            Ok(p) => {
                let id = p.window_id.trim();
                if id.is_empty() || id.len() > 128 {
                    "default".to_string()
                } else {
                    id.to_string()
                }
            }
            Err(err) => {
                return error_response(DesktopError::InvalidRequest(format!(
                    "invalid JSON body: {err}"
                )));
            }
        }
    };
    if closed {
        state.lifecycle.record_closed(&window_id);
    } else {
        state.lifecycle.record_heartbeat(&window_id);
    }
    json_response(StatusCode::OK, &serde_json::json!({ "ok": true }))
}

pub(super) async fn handle_open_tui(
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
        let frame = frame_res
            .map_err(|err| DesktopError::InvalidRequest(format!("body read error: {err}")))?;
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

pub(super) fn json_response<T: Serialize>(
    status: StatusCode,
    payload: &T,
) -> Response<DesktopBody> {
    let Ok(bytes) = serde_json::to_vec(payload) else {
        return fallback_internal_error();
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
        &serde_json::json!({ "ok": false, "error": err.to_string() }),
    );
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        resp.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
    }
    resp
}
