//! HTTP route delegation for `/v1/tasks`.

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
    BridgeBody, CreateTaskRequest, FinishAttemptRequest, RecordVerificationRequest, SessionBridge,
    SomaError, StartAttemptRequest, TaskState, TransitionTaskRequest, redact_diagnostics_text,
};

/// Returns `true` when `segments` belongs to `/v1/tasks` HTTP routes.
#[must_use]
pub(crate) fn handles_path(segments: &[&str]) -> bool {
    matches!(segments, ["v1", "tasks", ..])
}

/// Dispatches `/v1/tasks` HTTP routes.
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
