use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axon_memory::MemoryQuery;
use axon_protocol::PROTOCOL_VERSION;
use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Bytes, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::{
    AddDiffAnnotationRequest, ApplyWorktreeRequest, AttachClientRequest, AxonDispatchParams,
    CompactSessionRequest, ConfigureGatewayRequest, CreateSessionRequest, FeedAnnotationsRequest,
    GitCommitRequest, InstallExtensionRequest, InvokeToolRequest, PrDraftRequest,
    ResolveApprovalRequest, SOMA_CORE_VERSION, SessionBridge, SomaError, SubmitTurnRequest,
    SwitchPermissionModeRequest, SwitchViewModeRequest, ToggleExtensionRequest,
    WorkspaceConfigRequest, WriteMemoryRequest,
};

/// Configuration for the loopback-only HTTP/1.1 + SSE bridge server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeServerConfig {
    pub host: String,
    pub port: u16,
}

impl BridgeServerConfig {
    /// Rejects any non-loopback bind host (`0.0.0.0`, external IPs, etc.).
    pub fn validate_loopback(&self) -> Result<(), SomaError> {
        let host = self.host.trim();
        match host {
            "127.0.0.1" | "::1" | "localhost" => Ok(()),
            _ => Err(SomaError::NonLoopbackBindForbidden(host.to_string())),
        }
    }
}

/// Running handle to a loopback [`SessionBridge`] HTTP/1.1 + SSE server.
#[derive(Debug)]
pub struct BridgeServerHandle {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl BridgeServerHandle {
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

    /// Immediately aborts the background server accept loop.
    pub fn shutdown(self) {
        self.task.abort();
    }
}

impl Drop for BridgeServerHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts the loopback-only HTTP/1.1 + SSE server exposing `bridge`.
pub async fn start_bridge_server(
    bridge: Arc<SessionBridge>,
    config: BridgeServerConfig,
) -> Result<BridgeServerHandle, SomaError> {
    config.validate_loopback()?;
    let bind_host = if config.host.trim() == "localhost" {
        "127.0.0.1"
    } else {
        config.host.trim()
    };
    let listener = TcpListener::bind((bind_host, config.port))
        .await
        .map_err(|err| SomaError::Io(err.to_string()))?;
    let addr = listener
        .local_addr()
        .map_err(|err| SomaError::Io(err.to_string()))?;

    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let conn_bridge = Arc::clone(&bridge);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let req_bridge = Arc::clone(&conn_bridge);
                    async move { Ok::<_, Infallible>(route_bridge_request(req_bridge, req).await) }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            });
        }
    });

    Ok(BridgeServerHandle { addr, task })
}

/// Response body supporting both single-shot payloads and chunked SSE streams.
#[derive(Debug)]
pub enum BridgeBody {
    Single(Option<Bytes>),
    Sse(mpsc::UnboundedReceiver<Bytes>),
}

impl BridgeBody {
    /// Builds a single-chunk response body.
    #[must_use]
    pub fn single_body(bytes: Bytes) -> Self {
        Self::Single(Some(bytes))
    }

    /// Builds a streaming SSE response body backed by an unbounded channel.
    #[must_use]
    pub fn sse_body(rx: mpsc::UnboundedReceiver<Bytes>) -> Self {
        Self::Sse(rx)
    }
}

impl Body for BridgeBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            Self::Single(slot) => Poll::Ready(slot.take().map(|bytes| Ok(Frame::data(bytes)))),
            Self::Sse(rx) => match rx.poll_recv(cx) {
                Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

fn spawn_sse_body(
    session_id: String,
    cursor: Option<u64>,
    outcome: crate::stream_replay::ReplayOutcome,
    mut rx: broadcast::Receiver<(u64, crate::BridgeEvent)>,
    replay: Arc<crate::stream_replay::SessionEventReplay>,
) -> BridgeBody {
    let (tx, mpsc_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut last_sent_id = cursor.unwrap_or(0);
        if outcome.truncated {
            let frame = crate::stream_replay::format_resync_sse_frame(
                &session_id,
                outcome.oldest_event_id,
                outcome.latest_event_id,
            );
            if tx.send(Bytes::from(frame)).is_err() {
                return;
            }
        }
        for (eid, event) in outcome.events {
            if eid <= last_sent_id {
                continue;
            }
            if let Some(frame) = crate::stream_replay::format_sse_frame(eid, &event) {
                if tx.send(Bytes::from(frame)).is_err() {
                    return;
                }
                last_sent_id = eid;
            }
        }
        loop {
            match rx.recv().await {
                Ok((eid, event)) => {
                    if eid <= last_sent_id {
                        continue;
                    }
                    if event.session_id() != session_id.as_str() && event.session_id() != "*" {
                        continue;
                    }
                    if let Some(frame) = crate::stream_replay::format_sse_frame(eid, &event) {
                        if tx.send(Bytes::from(frame)).is_err() {
                            break;
                        }
                        last_sent_id = eid;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let (oldest, latest) = replay.session_bounds(&session_id);
                    let frame =
                        crate::stream_replay::format_resync_sse_frame(&session_id, oldest, latest);
                    if tx.send(Bytes::from(frame)).is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    BridgeBody::Sse(mpsc_rx)
}

/// Routes a single loopback HTTP/1.1 or SSE request against `bridge`.
pub async fn route_bridge_request(
    bridge: Arc<SessionBridge>,
    req: Request<Incoming>,
) -> Response<BridgeBody> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query_str = req.uri().query().unwrap_or("").to_string();
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    if crate::server_automation::handles_path(&parts) {
        if let Some(resp) =
            crate::server_automation::try_route(&bridge, &method, &parts, &query_str, req).await
        {
            return resp;
        }
        return error_response(SomaError::SessionNotFound(format!(
            "route not found: {path}"
        )));
    }

    match (method, parts.as_slice()) {
        (Method::GET, ["health"]) => {
            let sbx = bridge.sandbox_health_summary_offline();
            json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "ok": true,
                    "name": "axon-soma",
                    "version": SOMA_CORE_VERSION,
                    "protocol_version": PROTOCOL_VERSION,
                    "license": "LicenseRef-MITNC-1.1",
                    "active_sessions": bridge.active_session_count(),
                    "engine_configured": bridge.has_engine(),
                    "sandbox_badge": sbx.badge,
                    "sandbox_fail_closed": sbx.fail_closed,
                }),
            )
        }
        (Method::GET, ["v1", "sandbox", "health"]) => {
            let snap = bridge.health_snapshot().await;
            json_response(StatusCode::OK, &snap.sandbox)
        }
        (Method::GET, ["v1", "sessions"]) => match bridge.list_sessions() {
            Ok(list) => json_response(StatusCode::OK, &list),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions"]) => match read_json::<CreateSessionRequest>(req).await {
            Ok(body) => match bridge.create_session(body) {
                Ok(summary) => json_response(StatusCode::CREATED, &summary),
                Err(err) => error_response(err),
            },
            Err(err) => error_response(err),
        },
        (Method::GET, ["v1", "sessions", id]) => match bridge.resume_session(id) {
            Ok(detail) => json_response(StatusCode::OK, &detail),
            Err(err) => error_response(err),
        },
        (Method::DELETE, ["v1", "sessions", id]) => match bridge.delete_empty_session(id) {
            Ok(deleted) => json_response(
                StatusCode::OK,
                &serde_json::json!({ "ok": true, "deleted": deleted }),
            ),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "attach"]) => {
            let id = (*id).to_string();
            match read_json::<AttachClientRequest>(req).await {
                Ok(body) => match bridge.attach_client(&id, body) {
                    Ok(detail) => json_response(StatusCode::OK, &detail),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "view-mode"]) => {
            let id = (*id).to_string();
            match read_json::<SwitchViewModeRequest>(req).await {
                Ok(body) => match bridge.switch_view_mode(&id, body.view_mode) {
                    Ok(summary) => json_response(StatusCode::OK, &summary),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "permission-mode"]) => {
            let id = (*id).to_string();
            match read_json::<SwitchPermissionModeRequest>(req).await {
                Ok(body) => match bridge.set_permission_mode(&id, body.permission_mode) {
                    Ok(summary) => json_response(StatusCode::OK, &summary),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "plan"]) => match bridge.plan_state(id) {
            Ok(state) => json_response(StatusCode::OK, &state),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "plan", "decision"]) => {
            let id = (*id).to_string();
            match read_json::<crate::PlanDecisionRequest>(req).await {
                Ok(body) => match bridge.decide_plan(&id, body).await {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "todos"]) => match bridge.list_todos(id) {
            Ok(todos) => json_response(StatusCode::OK, &todos),
            Err(err) => error_response(err),
        },
        (Method::GET, ["v1", "sessions", id, "context-meter"]) => match bridge.context_meter(id) {
            Ok(meter) => json_response(StatusCode::OK, &meter),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "terminal", "write"]) => {
            let id = (*id).to_string();
            match read_json::<crate::TerminalWriteRequest>(req).await {
                Ok(body) => match bridge.terminal_write(&id, body) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "terminal", "poll"]) => {
            let offset = query_str
                .split('&')
                .find_map(|p| p.strip_prefix("offset="))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            match bridge.terminal_poll(id, offset) {
                Ok(chunk) => json_response(StatusCode::OK, &chunk),
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "terminal", "resize"]) => {
            let id = (*id).to_string();
            match read_json::<crate::TerminalResizeRequest>(req).await {
                Ok(body) => match bridge.terminal_resize(&id, body) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "terminal", "close"]) => {
            match bridge.terminal_close(id) {
                Ok(res) => json_response(StatusCode::OK, &res),
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "ask-user"]) => {
            match bridge.pending_user_question(id) {
                Ok(question) => json_response(StatusCode::OK, &question),
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "ask-user", "answer"]) => {
            let id = (*id).to_string();
            match read_json::<crate::AnswerUserQuestionRequest>(req).await {
                Ok(body) => match bridge.answer_user_question(&id, body).await {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "turns"]) => {
            let id = (*id).to_string();
            match read_json::<SubmitTurnRequest>(req).await {
                Ok(body) => match bridge.submit_turn(&id, body).await {
                    Ok(outcome) => json_response(StatusCode::OK, &outcome),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "cancel"]) => match bridge.cancel_turn(id) {
            Ok(cancelled) => json_response(
                StatusCode::OK,
                &serde_json::json!({ "ok": true, "cancelled": cancelled }),
            ),
            Err(err) => error_response(err),
        },
        (Method::GET, ["v1", "sessions", id, "events"]) => {
            let header_val = req
                .headers()
                .get("last-event-id")
                .and_then(|v| v.to_str().ok());
            let cursor = crate::stream_replay::parse_last_event_id(header_val, &query_str);
            let (outcome, rx) = bridge.subscribe_with_replay(id, cursor);
            let replay = bridge.event_replay();
            Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "text/event-stream")
                .body(spawn_sse_body(
                    (*id).to_string(),
                    cursor,
                    outcome,
                    rx,
                    replay,
                ))
                .expect("build SSE response")
        }
        (Method::GET, ["v1", "sessions", id, "records"]) => {
            let (before_seq, limit) = parse_records_query(&query_str);
            match bridge.list_records_page(id, before_seq, limit) {
                Ok(page) => json_response(StatusCode::OK, &page),
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "audit"]) => match bridge.export_audit(id) {
            Ok(audit) => json_response(StatusCode::OK, &audit),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "compact"]) => {
            let id = (*id).to_string();
            match read_json::<CompactSessionRequest>(req).await {
                Ok(body) => match bridge.compact_session_with_gateway(&id, body).await {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "config"]) => json_response(StatusCode::OK, &bridge.config_view()),
        (Method::POST, ["v1", "config"]) => match read_json::<crate::SomaConfigV1>(req).await {
            Ok(body) => match bridge.save_config(body) {
                Ok(view) => json_response(StatusCode::OK, &view),
                Err(err) => error_response(err),
            },
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "config", "user"]) => {
            match read_json::<crate::SomaConfigV1>(req).await {
                Ok(body) => match bridge.save_user_config(body) {
                    Ok(view) => json_response(StatusCode::OK, &view),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "permissions", "rules"]) => {
            json_response(StatusCode::OK, &bridge.permission_rules())
        }
        (Method::POST, ["v1", "permissions", "rules"]) => {
            match read_json::<crate::WorkspacePermissionRules>(req).await {
                Ok(body) => match bridge.save_permission_rules(body) {
                    Ok(rules) => json_response(StatusCode::OK, &rules),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "skills"]) => json_response(StatusCode::OK, &bridge.list_skills()),
        (Method::GET, ["v1", "commands"]) => json_response(StatusCode::OK, &bridge.list_commands()),
        (Method::GET, ["v1", "commands", "catalog"]) => {
            json_response(StatusCode::OK, &bridge.commands_catalog())
        }
        (Method::GET, ["v1", "diagnostics"]) => {
            let snap = bridge.diagnostics_snapshot().await;
            json_response(StatusCode::OK, &snap)
        }
        (Method::GET, ["v1", "attachments"]) => {
            json_response(StatusCode::OK, &bridge.list_attachments())
        }
        (Method::POST, ["v1", "attachments"]) => {
            match read_json::<crate::UploadAttachmentRequest>(req).await {
                Ok(body) => match bridge.upload_attachment(body) {
                    Ok(meta) => json_response(StatusCode::CREATED, &meta),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "attachments", id]) => match bridge.get_attachment(id) {
            Ok(detail) => json_response(StatusCode::OK, &detail),
            Err(err) => error_response(err),
        },
        (Method::GET, ["v1", "sessions", id, "usage-calls"]) => match bridge.usage_calls(id) {
            Ok(res) => json_response(StatusCode::OK, &res),
            Err(err) => error_response(err),
        },
        (Method::GET, ["v1", "sessions", id, "checkpoints"]) => match bridge.list_checkpoints(id) {
            Ok(list) => json_response(StatusCode::OK, &list),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "rewind"]) => {
            let id = (*id).to_string();
            match read_json::<crate::RewindSessionRequest>(req).await {
                Ok(body) => match bridge.rewind_session(&id, body) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "fork"]) => {
            let id = (*id).to_string();
            match read_json::<crate::ForkSessionRequest>(req).await {
                Ok(body) => match bridge.fork_session(&id, body) {
                    Ok(summary) => json_response(StatusCode::CREATED, &summary),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "bg-processes"]) => {
            json_response(StatusCode::OK, &bridge.list_bg_processes(id))
        }
        (Method::POST, ["v1", "sessions", id, "bg-processes", proc_id, "stop"]) => {
            match bridge.stop_bg_process(id, proc_id) {
                Ok(info) => json_response(StatusCode::OK, &info),
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "cache-economics"]) => {
            match bridge.cache_economics(id) {
                Ok(summary) => json_response(StatusCode::OK, &summary),
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "tools"]) => match bridge.tools_overview() {
            Ok(overview) => json_response(StatusCode::OK, &overview),
            Err(err) => error_response(err),
        },
        (Method::GET, ["v1", "workspace"]) => {
            json_response(StatusCode::OK, &bridge.workspace_view())
        }
        (Method::POST, ["v1", "workspace"]) => {
            match read_json::<WorkspaceConfigRequest>(req).await {
                Ok(body) => match bridge.set_workspace_root(body.workspace_root.into()) {
                    Ok(view) => json_response(StatusCode::OK, &view),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "tools", "invoke"]) => {
            let id = (*id).to_string();
            match read_json::<InvokeToolRequest>(req).await {
                Ok(body) => match bridge.invoke_tool_async(&id, body).await {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "approvals"]) => match bridge.list_approvals(id) {
            Ok(list) => json_response(StatusCode::OK, &list),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "approvals", approval_id]) => {
            let id = (*id).to_string();
            let approval_id = (*approval_id).to_string();
            match read_json::<ResolveApprovalRequest>(req).await {
                Ok(body) => match bridge.resolve_approval(&id, &approval_id, body).await {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "extensions"]) => {
            json_response(StatusCode::OK, &bridge.extensions_overview())
        }
        (Method::POST, ["v1", "extensions", "install"]) => {
            match read_json::<InstallExtensionRequest>(req).await {
                Ok(body) => {
                    let b = Arc::clone(&bridge);
                    match tokio::task::spawn_blocking(move || b.install_extension(body)).await {
                        Ok(Ok(view)) => json_response(StatusCode::CREATED, &view),
                        Ok(Err(err)) => error_response(err),
                        Err(err) => {
                            error_response(SomaError::Io(format!("extension task failed: {err}")))
                        }
                    }
                }
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "extensions", "reload"]) => {
            let b = Arc::clone(&bridge);
            match tokio::task::spawn_blocking(move || b.reload_extensions()).await {
                Ok(overview) => json_response(StatusCode::OK, &overview),
                Err(err) => {
                    error_response(SomaError::Io(format!("extension reload failed: {err}")))
                }
            }
        }
        (Method::POST, ["v1", "extensions", id, "toggle"]) => {
            let id = (*id).to_string();
            match read_json::<ToggleExtensionRequest>(req).await {
                Ok(body) => {
                    let b = Arc::clone(&bridge);
                    match tokio::task::spawn_blocking(move || b.toggle_extension(&id, body)).await {
                        Ok(Ok(view)) => json_response(StatusCode::OK, &view),
                        Ok(Err(err)) => error_response(err),
                        Err(err) => {
                            error_response(SomaError::Io(format!("extension toggle failed: {err}")))
                        }
                    }
                }
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "extensions", id, "restart"]) => {
            let id = (*id).to_string();
            let b = Arc::clone(&bridge);
            let ts = now_ms();
            match tokio::task::spawn_blocking(move || b.restart_extension(&id, ts)).await {
                Ok(Ok(view)) => json_response(StatusCode::OK, &view),
                Ok(Err(err)) => error_response(err),
                Err(err) => {
                    error_response(SomaError::Io(format!("extension restart failed: {err}")))
                }
            }
        }
        (Method::DELETE, ["v1", "extensions", id]) => {
            let id = (*id).to_string();
            let b = Arc::clone(&bridge);
            match tokio::task::spawn_blocking(move || b.remove_extension(&id)).await {
                Ok(Ok(view)) => json_response(StatusCode::OK, &view),
                Ok(Err(err)) => error_response(err),
                Err(err) => {
                    error_response(SomaError::Io(format!("extension remove failed: {err}")))
                }
            }
        }
        (Method::GET, ["v1", "gateway"]) => json_response(StatusCode::OK, &bridge.gateway_status()),
        (Method::POST, ["v1", "gateway"]) => {
            match read_json::<ConfigureGatewayRequest>(req).await {
                Ok(body) => match bridge.configure_gateway(body) {
                    Ok(status) => json_response(StatusCode::OK, &status),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "gateway", "test"]) => {
            match read_json::<crate::TestGatewayRequest>(req).await {
                Ok(body) => match bridge.test_gateway_connection(body).await {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "memory"]) => match read_json::<WriteMemoryRequest>(req).await {
            Ok(body) => match bridge.write_memory(body) {
                Ok(entry) => json_response(StatusCode::CREATED, &entry),
                Err(err) => error_response(err),
            },
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "memory", "recall"]) => match read_json::<MemoryQuery>(req).await {
            Ok(body) => match bridge.recall_memory(&body) {
                Ok(hits) => json_response(StatusCode::OK, &hits),
                Err(err) => error_response(err),
            },
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "reflect"]) => {
            let id = (*id).to_string();
            let bytes = req
                .into_body()
                .collect()
                .await
                .map(|c| c.to_bytes())
                .map_err(|err| SomaError::InvalidRequest(format!("failed reading body: {err}")));
            let parsed_req = match bytes {
                Ok(b) if b.is_empty() => Ok(crate::SessionReflectionRequest {
                    additional_events: Vec::new(),
                    timestamp_ms: now_ms(),
                }),
                Ok(b) => serde_json::from_slice::<crate::SessionReflectionRequest>(&b)
                    .map_err(|err| SomaError::InvalidRequest(format!("invalid JSON body: {err}"))),
                Err(err) => Err(err),
            };
            match parsed_req {
                Ok(mut body) => {
                    if body.timestamp_ms == 0 {
                        body.timestamp_ms = now_ms();
                    }
                    match bridge.reflect_session_trajectory(&id, body) {
                        Ok(report) => json_response(StatusCode::OK, &report),
                        Err(err) => error_response(err),
                    }
                }
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "memory", "candidates"]) => {
            json_response(StatusCode::OK, &bridge.list_evolved_candidates())
        }
        (Method::POST, ["v1", "memory", "candidates", cid, "gate"]) => {
            let cid = (*cid).to_string();
            match read_json::<serde_json::Value>(req).await {
                Ok(body) => {
                    let target = body
                        .get("target_trust_tier")
                        .and_then(|v| {
                            serde_json::from_value::<axon_protocol::TrustTier>(v.clone()).ok()
                        })
                        .or_else(|| {
                            bridge
                                .get_evolved_candidate(&cid)
                                .map(|c| c.source_trust_tier.min(c.max_allowed_trust_tier))
                        });
                    let cases: Vec<axon_memory::RegressionGateCase> = body
                        .get("regression_cases")
                        .and_then(|v| serde_json::from_value(v.clone()).ok())
                        .unwrap_or_default();
                    let Some(target_tier) = target else {
                        return error_response(SomaError::SessionNotFound(format!(
                            "candidate not found: {cid}"
                        )));
                    };
                    match bridge.evaluate_evolved_candidate_gate(&cid, target_tier, &cases) {
                        Ok(verdict) => json_response(StatusCode::OK, &verdict),
                        Err(err) => error_response(err),
                    }
                }
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "memory", "candidates", cid, "promote"]) => {
            let cid = (*cid).to_string();
            let bytes = req
                .into_body()
                .collect()
                .await
                .map(|c| c.to_bytes())
                .map_err(|err| SomaError::InvalidRequest(format!("failed reading body: {err}")));
            let parsed = match bytes {
                Ok(b) if b.is_empty() => Ok(crate::PromoteCandidateRequest {
                    candidate_id: cid,
                    target_trust_tier: None,
                    regression_cases: Vec::new(),
                    timestamp_ms: now_ms(),
                }),
                Ok(b) => serde_json::from_slice::<serde_json::Value>(&b)
                    .map_err(|err| SomaError::InvalidRequest(format!("invalid JSON body: {err}")))
                    .map(|v| crate::PromoteCandidateRequest {
                        candidate_id: cid,
                        target_trust_tier: v
                            .get("target_trust_tier")
                            .and_then(|t| serde_json::from_value(t.clone()).ok()),
                        regression_cases: v
                            .get("regression_cases")
                            .and_then(|c| serde_json::from_value(c.clone()).ok())
                            .unwrap_or_default(),
                        timestamp_ms: v
                            .get("timestamp_ms")
                            .and_then(serde_json::Value::as_u64)
                            .filter(|ts| *ts > 0)
                            .unwrap_or_else(now_ms),
                    }),
                Err(err) => Err(err),
            };
            match parsed {
                Ok(body) => match bridge.promote_evolved_candidate(body) {
                    Ok(report) => json_response(StatusCode::OK, &report),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "memory", "candidates", cid, "rollback"]) => {
            let cid = (*cid).to_string();
            let bytes = req
                .into_body()
                .collect()
                .await
                .map(|c| c.to_bytes())
                .map_err(|err| SomaError::InvalidRequest(format!("failed reading body: {err}")));
            let parsed = match bytes {
                Ok(b) if b.is_empty() => Ok(crate::RollbackCandidateRequest {
                    candidate_id: cid,
                    reason: "rolled back via API".to_string(),
                    timestamp_ms: now_ms(),
                }),
                Ok(b) => serde_json::from_slice::<serde_json::Value>(&b)
                    .map_err(|err| SomaError::InvalidRequest(format!("invalid JSON body: {err}")))
                    .map(|v| crate::RollbackCandidateRequest {
                        candidate_id: cid,
                        reason: v
                            .get("reason")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("rolled back via API")
                            .to_string(),
                        timestamp_ms: v
                            .get("timestamp_ms")
                            .and_then(serde_json::Value::as_u64)
                            .filter(|ts| *ts > 0)
                            .unwrap_or_else(now_ms),
                    }),
                Err(err) => Err(err),
            };
            match parsed {
                Ok(body) => match bridge.rollback_evolved_candidate(body) {
                    Ok(report) => json_response(StatusCode::OK, &report),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "subagents"]) => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "jobs": bridge.list_subagent_jobs(),
                "budget_guard": bridge.subagent_budget_snapshot(),
            }),
        ),
        (Method::GET, ["v1", "lsp", "status"]) => {
            json_response(StatusCode::OK, &bridge.lsp_status())
        }
        (Method::GET, ["v1", "sessions", id, "plan-review"]) => match bridge.get_plan_review(id) {
            Ok(plan) => json_response(StatusCode::OK, &plan),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "plan-review"]) => {
            let id = (*id).to_string();
            match read_json::<crate::CreatePlanReviewRequest>(req).await {
                Ok(mut body) => {
                    if body.timestamp_ms == 0 {
                        body.timestamp_ms = now_ms();
                    }
                    match bridge.create_plan_review(&id, body) {
                        Ok(plan) => json_response(StatusCode::CREATED, &plan),
                        Err(err) => error_response(err),
                    }
                }
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "plan-review", "resolve"]) => {
            let id = (*id).to_string();
            match read_json::<crate::ResolvePlanReviewRequest>(req).await {
                Ok(mut body) => {
                    if body.timestamp_ms == 0 {
                        body.timestamp_ms = now_ms();
                    }
                    match bridge.resolve_plan_review(&id, body) {
                        Ok(plan) => json_response(StatusCode::OK, &plan),
                        Err(err) => error_response(err),
                    }
                }
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "model-tier"]) => match bridge.get_model_tier(id) {
            Ok(view) => json_response(StatusCode::OK, &view),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "model-tier"]) => {
            let id = (*id).to_string();
            match read_json::<crate::SetModelTierRequest>(req).await {
                Ok(body) => match bridge.set_model_tier(&id, body.tier) {
                    Ok(view) => json_response(StatusCode::OK, &view),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "engine", "health"]) => match bridge.engine_health().await {
            Ok(health) => json_response(StatusCode::OK, &health),
            Err(err) => error_response(err),
        },
        (Method::GET, ["v1", "engine", "overview"]) => {
            let ov = bridge.engine_overview().await;
            json_response(StatusCode::OK, &ov)
        }
        (Method::GET, ["v1", "engine", "status"]) => match bridge.engine_status().await {
            Ok(status) => json_response(StatusCode::OK, &status),
            Err(err) => error_response(err),
        },
        (Method::GET, ["v1", "engine", "jobs"]) => match bridge.engine_jobs().await {
            Ok(jobs) => json_response(StatusCode::OK, &jobs),
            Err(err) => error_response(err),
        },
        (Method::GET, ["v1", "engine", "jobs", job_id]) => {
            match bridge.engine_job_status(job_id).await {
                Ok(status) => json_response(StatusCode::OK, &status),
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "engine", "swarm"]) => match bridge.swarm_projection().await {
            Ok(projection) => json_response(StatusCode::OK, &projection),
            Err(err) => error_response(err),
        },
        (Method::GET, ["v1", "engine", "missions"]) => {
            json_response(StatusCode::OK, &bridge.list_tracked_missions())
        }
        (Method::POST, ["v1", "engine", "mission"]) => {
            match read_json::<serde_json::Value>(req).await {
                Ok(body) => match bridge.engine_mission_http(&body).await {
                    Ok(snap) => json_response(StatusCode::OK, &snap),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "engine", "mission", mission_id]) => {
            match bridge
                .engine_mission_watch_http(mission_id, &query_str)
                .await
            {
                Ok(snap) => json_response(StatusCode::OK, &snap),
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "engine", "healthy-slots"]) => {
            let (role, task_profile) = parse_healthy_slots_query(&query_str);
            let resp = bridge
                .healthy_slots(role.as_deref(), task_profile.as_deref())
                .await;
            json_response(StatusCode::OK, &resp)
        }
        (Method::POST, ["v1", "sessions", id, "plan", "validate-dag"]) => {
            let id = (*id).to_string();
            match read_json::<crate::ValidatePlanDagRequest>(req).await {
                Ok(body) => match bridge.validate_session_plan_dag(&id, body) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "race"]) => match bridge.latest_race_report(id) {
            Ok(report) => json_response(StatusCode::OK, &report),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "race"]) => {
            let id = (*id).to_string();
            match read_json::<crate::RaceWorktreeRequest>(req).await {
                Ok(body) => match bridge.race_worktree_candidates(&id, body).await {
                    Ok(report) => json_response(StatusCode::OK, &report),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "workspace", "diff"]) => {
            let bridge_bg = Arc::clone(&bridge);
            match tokio::task::spawn_blocking(move || bridge_bg.workspace_diff()).await {
                Ok(Ok(diff)) => json_response(StatusCode::OK, &diff),
                Ok(Err(err)) => error_response(err),
                Err(_) => error_response(SomaError::Io("workspace diff task failed".to_string())),
            }
        }
        (Method::GET, ["v1", "workspace", "files"]) => {
            let (q, limit) = parse_workspace_files_query(&query_str);
            let bridge_bg = Arc::clone(&bridge);
            match tokio::task::spawn_blocking(move || bridge_bg.workspace_files(&q, limit)).await {
                Ok(Ok(payload)) => json_response(StatusCode::OK, &payload),
                Ok(Err(err)) => error_response(err),
                Err(_) => error_response(SomaError::Io(
                    "workspace file indexing task failed".to_string(),
                )),
            }
        }
        (Method::POST, ["v1", "workspace", "apply"]) => {
            match read_json::<ApplyWorktreeRequest>(req).await {
                Ok(body) => match bridge.workspace_apply(&body) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "workspace", "commit"]) => {
            match read_json::<GitCommitRequest>(req).await {
                Ok(body) => match bridge.workspace_commit(&body) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "workspace", "pr-draft"]) => {
            match read_json::<PrDraftRequest>(req).await {
                Ok(body) => match bridge.workspace_pr_draft(&body) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::GET, ["v1", "sessions", id, "annotations"]) => match bridge.list_annotations(id) {
            Ok(list) => json_response(StatusCode::OK, &list),
            Err(err) => error_response(err),
        },
        (Method::POST, ["v1", "sessions", id, "annotations"]) => {
            let id = (*id).to_string();
            match read_json::<AddDiffAnnotationRequest>(req).await {
                Ok(body) => match bridge.add_annotation(&id, body) {
                    Ok(ann) => json_response(StatusCode::CREATED, &ann),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::DELETE, ["v1", "sessions", id, "annotations"]) => {
            match bridge.clear_annotations(id) {
                Ok(cleared) => json_response(
                    StatusCode::OK,
                    &serde_json::json!({ "ok": true, "cleared": cleared }),
                ),
                Err(err) => error_response(err),
            }
        }
        (Method::DELETE, ["v1", "sessions", id, "annotations", ann_id]) => {
            match bridge.delete_annotation(id, ann_id) {
                Ok(removed) => json_response(
                    StatusCode::OK,
                    &serde_json::json!({ "ok": true, "removed": removed }),
                ),
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "annotations", "feed"]) => {
            let id = (*id).to_string();
            match read_json::<FeedAnnotationsRequest>(req).await {
                Ok(body) => match bridge.feed_annotations(&id, body).await {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        (Method::POST, ["v1", "sessions", id, "dispatch"]) => {
            let id = (*id).to_string();
            match read_json::<AxonDispatchParams>(req).await {
                Ok(body) => match bridge.dispatch_to_engine(&id, body).await {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => error_response(err),
                },
                Err(err) => error_response(err),
            }
        }
        _ => error_response(SomaError::SessionNotFound(format!(
            "route not found: {path}"
        ))),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn parse_records_query(query: &str) -> (Option<u64>, usize) {
    let mut before_seq = None;
    let mut limit = 50usize;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "before_seq" => before_seq = v.parse::<u64>().ok(),
                "limit" => {
                    if let Ok(parsed) = v.parse::<usize>() {
                        limit = parsed;
                    }
                }
                _ => {}
            }
        }
    }
    (before_seq, limit)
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
    for pair in query.split('&').filter(|p| !p.is_empty()) {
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

fn parse_healthy_slots_query(query: &str) -> (Option<String>, Option<String>) {
    let mut role = None;
    let mut task_profile = None;
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        if let Some((k, v)) = pair.split_once('=') {
            let val = v.trim();
            if val.is_empty() {
                continue;
            }
            match k {
                "role" => role = Some(val.to_string()),
                "task_profile" => task_profile = Some(val.to_string()),
                _ => {}
            }
        }
    }
    (role, task_profile)
}

async fn read_json<T: DeserializeOwned>(req: Request<Incoming>) -> Result<T, SomaError> {
    let bytes = req
        .into_body()
        .collect()
        .await
        .map_err(|err| SomaError::InvalidRequest(format!("failed reading body: {err}")))?
        .to_bytes();
    serde_json::from_slice(&bytes)
        .map_err(|err| SomaError::InvalidRequest(format!("invalid JSON body: {err}")))
}

fn json_response<T: Serialize>(status: StatusCode, payload: &T) -> Response<BridgeBody> {
    let bytes = serde_json::to_vec(payload).expect("serialize JSON response");
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(BridgeBody::Single(Some(Bytes::from(bytes))))
        .expect("build JSON response")
}

fn error_response(err: SomaError) -> Response<BridgeBody> {
    let status = match &err {
        SomaError::SessionNotFound(_) => StatusCode::NOT_FOUND,
        SomaError::SessionAlreadyExists(_) => StatusCode::CONFLICT,
        SomaError::NonLoopbackBindForbidden(_) => StatusCode::FORBIDDEN,
        SomaError::InvalidRequest(_)
        | SomaError::Protocol(_)
        | SomaError::Memory(_)
        | SomaError::Context(_) => StatusCode::BAD_REQUEST,
        SomaError::SandboxKernelRequired { .. } => StatusCode::FORBIDDEN,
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
