//! HTTP route delegation for `/v1/tasks` and `/v1/model-requests`.

use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Bytes, Incoming};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::{
    BridgeBody, CreateTaskRequest, FinishAttemptRequest, RecordVerificationRequest,
    RecoverTaskRequest, SessionBridge, SomaError, StartAttemptRequest, TaskState,
    TransitionTaskRequest, UpsertStepCheckpointRequest, redact_diagnostics_text,
};

/// Returns `true` when `segments` belongs to `/v1/tasks` or `/v1/model-requests` HTTP routes.
#[must_use]
pub(crate) fn handles_path(segments: &[&str]) -> bool {
    matches!(segments, ["v1", "tasks", ..] | ["v1", "model-requests", ..])
}

/// Dispatches `/v1/tasks` and `/v1/model-requests` HTTP routes.
pub(crate) async fn try_route(
    bridge: &Arc<SessionBridge>,
    method: &Method,
    segments: &[&str],
    query: &str,
    req: Request<Incoming>,
) -> Option<Response<BridgeBody>> {
    match (method, segments) {
        (&Method::GET, ["v1", "tasks"]) => Some(handle_list_tasks(bridge, query)),
        (&Method::POST, ["v1", "tasks"]) => Some(handle_create_task(bridge, req).await),
        (&Method::GET, ["v1", "tasks", id]) => Some(handle_get_task(bridge, id)),
        (&Method::POST, ["v1", "tasks", id, "transition"]) => {
            Some(handle_transition(bridge, id, req).await)
        }
        (&Method::POST, ["v1", "tasks", id, "attempts"]) => {
            Some(handle_start_attempt(bridge, id, req).await)
        }
        (&Method::POST, ["v1", "tasks", id, "attempts", attempt_id, "finish"]) => {
            Some(handle_finish_attempt(bridge, id, attempt_id, req).await)
        }
        (&Method::POST, ["v1", "tasks", id, "verifications"]) => {
            Some(handle_record_verification(bridge, id, req).await)
        }
        (&Method::GET, ["v1", "tasks", id, "transitions"]) => {
            Some(handle_list_transitions(bridge, id))
        }
        (&Method::GET, ["v1", "tasks", id, "checkpoint"]) => {
            Some(handle_get_checkpoint(bridge, id))
        }
        (&Method::POST, ["v1", "tasks", id, "checkpoint", "step"]) => {
            Some(handle_upsert_step_checkpoint(bridge, id, req).await)
        }
        (&Method::POST, ["v1", "tasks", id, "recover"]) => {
            Some(handle_recover_task(bridge, id, req).await)
        }
        (&Method::GET, ["v1", "tasks", id, "model-requests"]) => {
            Some(handle_task_model_requests(bridge, id))
        }
        (&Method::GET, ["v1", "model-requests"]) => Some(handle_list_model_requests(bridge, query)),
        _ => None,
    }
}

fn handle_list_tasks(bridge: &SessionBridge, query: &str) -> Response<BridgeBody> {
    let filters = match parse_list_tasks_query(query) {
        Ok(filters) => filters,
        Err(err) => return error_response(err),
    };
    let tasks = bridge.tasks().list_tasks(
        filters.state,
        filters.owner_id.as_deref(),
        filters.project_id.as_deref(),
    );
    json_response(StatusCode::OK, &json!({ "ok": true, "tasks": tasks }))
}

async fn handle_create_task(
    bridge: &SessionBridge,
    req: Request<Incoming>,
) -> Response<BridgeBody> {
    let body = match read_json::<CreateTaskRequest>(req).await {
        Ok(v) => v,
        Err(err) => return error_response(err),
    };
    match bridge.tasks().create_task(body, now_ms()) {
        Ok(res) => {
            let status = if res.applied {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            json_response(
                status,
                &json!({
                    "ok": true,
                    "applied": res.applied,
                    "deduplicated": res.deduplicated,
                    "task": res.record,
                }),
            )
        }
        Err(err) => error_response(err),
    }
}

fn handle_get_task(bridge: &SessionBridge, id: &str) -> Response<BridgeBody> {
    match bridge.tasks().get_task_detail(id) {
        Some(detail) => json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "task": detail.task,
                "attempts": detail.attempts,
                "verifications": detail.verifications,
                "transitions": detail.transitions,
            }),
        ),
        None => error_response(SomaError::SessionNotFound(format!("task not found: {id}"))),
    }
}

async fn handle_transition(
    bridge: &SessionBridge,
    id: &str,
    req: Request<Incoming>,
) -> Response<BridgeBody> {
    let body = match read_json::<TransitionTaskRequest>(req).await {
        Ok(v) => v,
        Err(err) => return error_response(err),
    };
    match bridge.tasks().transition(id, body, now_ms()) {
        Ok(res) => json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "applied": res.applied,
                "deduplicated": res.deduplicated,
                "task": res.record,
            }),
        ),
        Err(err) => error_response(err),
    }
}

async fn handle_start_attempt(
    bridge: &SessionBridge,
    id: &str,
    req: Request<Incoming>,
) -> Response<BridgeBody> {
    let body = match read_json::<StartAttemptRequest>(req).await {
        Ok(v) => v,
        Err(err) => return error_response(err),
    };
    match bridge.tasks().start_attempt(id, body, now_ms()) {
        Ok(res) => {
            let status = if res.applied {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            json_response(
                status,
                &json!({
                    "ok": true,
                    "applied": res.applied,
                    "deduplicated": res.deduplicated,
                    "attempt": res.record,
                }),
            )
        }
        Err(err) => error_response(err),
    }
}

async fn handle_finish_attempt(
    bridge: &SessionBridge,
    id: &str,
    attempt_id: &str,
    req: Request<Incoming>,
) -> Response<BridgeBody> {
    let body = match read_json::<FinishAttemptRequest>(req).await {
        Ok(v) => v,
        Err(err) => return error_response(err),
    };
    match bridge
        .tasks()
        .finish_attempt(id, attempt_id, body, now_ms())
    {
        Ok(res) => json_response(
            StatusCode::OK,
            &json!({
                "ok": true,
                "applied": res.applied,
                "deduplicated": res.deduplicated,
                "attempt": res.record,
            }),
        ),
        Err(err) => error_response(err),
    }
}

async fn handle_record_verification(
    bridge: &SessionBridge,
    id: &str,
    req: Request<Incoming>,
) -> Response<BridgeBody> {
    let body = match read_json::<RecordVerificationRequest>(req).await {
        Ok(v) => v,
        Err(err) => return error_response(err),
    };
    match bridge.tasks().record_verification(id, body, now_ms()) {
        Ok(res) => {
            let status = if res.applied {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            json_response(
                status,
                &json!({
                    "ok": true,
                    "applied": res.applied,
                    "deduplicated": res.deduplicated,
                    "verification": res.record,
                }),
            )
        }
        Err(err) => error_response(err),
    }
}

fn handle_list_transitions(bridge: &SessionBridge, id: &str) -> Response<BridgeBody> {
    if bridge.tasks().get_task(id).is_none() {
        return error_response(SomaError::SessionNotFound(format!("task not found: {id}")));
    }
    let transitions = bridge.tasks().list_transitions(id);
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "transitions": transitions }),
    )
}

fn handle_get_checkpoint(bridge: &SessionBridge, id: &str) -> Response<BridgeBody> {
    if bridge.tasks().get_task(id).is_none() {
        return error_response(SomaError::SessionNotFound(format!("task not found: {id}")));
    }
    let checkpoint = bridge.recovery().get_checkpoint(id);
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "checkpoint": checkpoint }),
    )
}

async fn handle_upsert_step_checkpoint(
    bridge: &SessionBridge,
    id: &str,
    req: Request<Incoming>,
) -> Response<BridgeBody> {
    let body = match read_json::<UpsertStepCheckpointRequest>(req).await {
        Ok(v) => v,
        Err(err) => return error_response(err),
    };
    if bridge.tasks().get_task(id).is_none() {
        return error_response(SomaError::SessionNotFound(format!("task not found: {id}")));
    }
    match bridge.recovery().upsert_step(id, body, now_ms()) {
        Ok(checkpoint) => json_response(
            StatusCode::OK,
            &json!({ "ok": true, "checkpoint": checkpoint }),
        ),
        Err(err) => error_response(err),
    }
}

async fn handle_recover_task(
    bridge: &SessionBridge,
    id: &str,
    req: Request<Incoming>,
) -> Response<BridgeBody> {
    let body = match read_optional_json::<RecoverTaskRequest>(req).await {
        Ok(Some(v)) => v,
        Ok(None) => RecoverTaskRequest::default(),
        Err(err) => return error_response(err),
    };
    if bridge.tasks().get_task(id).is_none() {
        return error_response(SomaError::SessionNotFound(format!("task not found: {id}")));
    }
    let now = now_ms();
    let report =
        match bridge
            .recovery()
            .recover_task(id, &bridge.workspace_root(), body.clone(), now)
        {
            Ok(report) => report,
            Err(err) => return error_response(err),
        };
    if report.ready_to_resume
        && body.resume_task
        && let Some(task) = bridge.tasks().get_task(id)
        && matches!(task.state, TaskState::Paused | TaskState::Failed)
    {
        let transition_req = TransitionTaskRequest {
            to_state: TaskState::Pending,
            event_id: format!("recover:{id}:att-{}", report.recovery_attempts),
            reason: body.reason,
            actor: Some("recovery_api".to_string()),
            attempt_id: None,
            verification_id: None,
        };
        if let Err(err) = bridge.tasks().transition(id, transition_req, now) {
            return error_response(err);
        }
    }
    json_response(
        StatusCode::OK,
        &json!({
            "ok": true,
            "report": report,
            "task": bridge.tasks().get_task(id),
        }),
    )
}

fn handle_task_model_requests(bridge: &SessionBridge, id: &str) -> Response<BridgeBody> {
    if bridge.tasks().get_task(id).is_none() {
        return error_response(SomaError::SessionNotFound(format!("task not found: {id}")));
    }
    let ledger = bridge.model_requests();
    let requests = ledger.list_requests(Some(id), None);
    let summary = ledger.audit_summary(Some(id), None);
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "requests": requests, "summary": summary }),
    )
}

fn handle_list_model_requests(bridge: &SessionBridge, query: &str) -> Response<BridgeBody> {
    let filters = parse_model_requests_query(query);
    let ledger = bridge.model_requests();
    let requests = ledger.list_requests(filters.task_id.as_deref(), filters.session_id.as_deref());
    let summary = ledger.audit_summary(filters.task_id.as_deref(), filters.session_id.as_deref());
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "requests": requests, "summary": summary }),
    )
}

struct ModelRequestListFilter {
    task_id: Option<String>,
    session_id: Option<String>,
}

fn parse_model_requests_query(query: &str) -> ModelRequestListFilter {
    let mut task_id = None;
    let mut session_id = None;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "task_id" if !v.trim().is_empty() => {
                task_id = Some(v.into_owned());
            }
            "session_id" if !v.trim().is_empty() => {
                session_id = Some(v.into_owned());
            }
            _ => {}
        }
    }
    ModelRequestListFilter {
        task_id,
        session_id,
    }
}

struct TaskListFilter {
    state: Option<TaskState>,
    owner_id: Option<String>,
    project_id: Option<String>,
}

fn parse_list_tasks_query(query: &str) -> Result<TaskListFilter, SomaError> {
    let mut state = None;
    let mut owner_id = None;
    let mut project_id = None;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "state" if !v.trim().is_empty() => {
                state = Some(TaskState::from_str(v.as_ref())?);
            }
            "owner_id" if !v.trim().is_empty() => {
                owner_id = Some(v.into_owned());
            }
            "project_id" if !v.trim().is_empty() => {
                project_id = Some(v.into_owned());
            }
            _ => {}
        }
    }
    Ok(TaskListFilter {
        state,
        owner_id,
        project_id,
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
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

async fn read_optional_json<T: DeserializeOwned>(
    req: Request<Incoming>,
) -> Result<Option<T>, SomaError> {
    let bytes = req
        .into_body()
        .collect()
        .await
        .map_err(|err| SomaError::InvalidRequest(format!("failed reading body: {err}")))?
        .to_bytes();
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|err| SomaError::InvalidRequest(format!("invalid JSON body: {err}")))
}

fn json_response<T: Serialize>(status: StatusCode, payload: &T) -> Response<BridgeBody> {
    let bytes = serde_json::to_vec(payload).expect("serialize JSON response");
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(BridgeBody::single_body(Bytes::from(bytes)))
        .expect("build JSON response")
}

fn error_response(err: SomaError) -> Response<BridgeBody> {
    let status = match &err {
        SomaError::InvalidRequest(_) => StatusCode::BAD_REQUEST,
        SomaError::SessionNotFound(_) => StatusCode::NOT_FOUND,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let safe_msg = redact_diagnostics_text(&err.to_string());
    json_response(status, &json!({ "ok": false, "error": safe_msg }))
}
