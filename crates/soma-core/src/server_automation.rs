//! HTTP route delegation for `/v1/schedules` and `/v1/goals`.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Bytes, Incoming};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    BridgeBody, CreateGoalRequest, CreateScheduleRequest, SessionBridge, SomaError,
    ToggleScheduleRequest, redact_diagnostics_text,
};

#[derive(Debug, Default, Deserialize)]
struct StartAutomationRequest {
    #[serde(default)]
    tick_interval_ms: Option<u64>,
}

const DEFAULT_AUTOMATION_TICK_MS: u64 = 5_000;

/// Returns `true` when `segments` belongs to automation HTTP routes.
#[must_use]
pub(crate) fn handles_path(segments: &[&str]) -> bool {
    matches!(
        segments,
        ["v1", "schedules", ..] | ["v1", "goals", ..] | ["v1", "automation", ..]
    )
}

/// Dispatches `/v1/schedules`, `/v1/goals`, and `/v1/automation` HTTP routes.
pub(crate) async fn try_route(
    bridge: &Arc<SessionBridge>,
    method: &Method,
    segments: &[&str],
    _query: &str,
    req: Request<Incoming>,
) -> Option<Response<BridgeBody>> {
    match (method, segments) {
        (&Method::GET, ["v1", "automation", "status"]) => Some(json_response(
            StatusCode::OK,
            &json!({ "ok": true, "runner": bridge.automation_runner().status() }),
        )),
        (&Method::POST, ["v1", "automation", "start"]) => {
            let tick_ms = match read_optional_json::<StartAutomationRequest>(req).await {
                Ok(Some(v)) => v.tick_interval_ms.unwrap_or(DEFAULT_AUTOMATION_TICK_MS),
                Ok(None) => DEFAULT_AUTOMATION_TICK_MS,
                Err(err) => return Some(error_response(err)),
            };
            let weak = Arc::downgrade(bridge);
            Some(
                match bridge
                    .automation_runner()
                    .start(weak, Duration::from_millis(tick_ms))
                {
                    Ok(()) => json_response(
                        StatusCode::OK,
                        &json!({ "ok": true, "runner": bridge.automation_runner().status() }),
                    ),
                    Err(err) => error_response(err),
                },
            )
        }
        (&Method::POST, ["v1", "automation", "stop"]) => {
            bridge.automation_runner().stop();
            Some(json_response(
                StatusCode::OK,
                &json!({ "ok": true, "runner": bridge.automation_runner().status() }),
            ))
        }
        (&Method::GET, ["v1", "schedules"]) => {
            let schedules = bridge.schedules().list();
            Some(json_response(
                StatusCode::OK,
                &json!({ "ok": true, "schedules": schedules }),
            ))
        }
        (&Method::POST, ["v1", "schedules"]) => {
            let body = match read_json::<CreateScheduleRequest>(req).await {
                Ok(v) => v,
                Err(err) => return Some(error_response(err)),
            };
            Some(match bridge.schedules().create(body, now_ms()) {
                Ok(schedule) => json_response(
                    StatusCode::CREATED,
                    &json!({ "ok": true, "schedule": schedule }),
                ),
                Err(err) => error_response(err),
            })
        }
        (&Method::POST, ["v1", "schedules", id, "toggle"]) => {
            let id = (*id).to_string();
            let body = match read_json::<ToggleScheduleRequest>(req).await {
                Ok(v) => v,
                Err(err) => return Some(error_response(err)),
            };
            Some(
                match bridge.schedules().toggle(&id, body.enabled, now_ms()) {
                    Ok(schedule) => {
                        json_response(StatusCode::OK, &json!({ "ok": true, "schedule": schedule }))
                    }
                    Err(err) => error_response(err),
                },
            )
        }
        (&Method::POST, ["v1", "schedules", id, "run"]) => {
            let id = (*id).to_string();
            Some(match bridge.schedules().trigger_run(&id, now_ms()) {
                Ok(schedule) => {
                    json_response(StatusCode::OK, &json!({ "ok": true, "schedule": schedule }))
                }
                Err(err) => error_response(err),
            })
        }
        (&Method::DELETE, ["v1", "schedules", id]) => {
            let id = (*id).to_string();
            Some(match bridge.schedules().delete(&id) {
                Ok(deleted_id) => json_response(
                    StatusCode::OK,
                    &json!({ "ok": true, "deleted_id": deleted_id }),
                ),
                Err(err) => error_response(err),
            })
        }
        (&Method::GET, ["v1", "goals"]) => {
            let goals = bridge.goals().list();
            Some(json_response(
                StatusCode::OK,
                &json!({ "ok": true, "goals": goals }),
            ))
        }
        (&Method::POST, ["v1", "goals"]) => {
            let body = match read_json::<CreateGoalRequest>(req).await {
                Ok(v) => v,
                Err(err) => return Some(error_response(err)),
            };
            Some(match bridge.goals().create(body, now_ms()) {
                Ok(goal) => {
                    json_response(StatusCode::CREATED, &json!({ "ok": true, "goal": goal }))
                }
                Err(err) => error_response(err),
            })
        }
        (&Method::POST, ["v1", "goals", id, "pause"]) => {
            let id = (*id).to_string();
            Some(match bridge.goals().pause(&id, now_ms()) {
                Ok(goal) => json_response(StatusCode::OK, &json!({ "ok": true, "goal": goal })),
                Err(err) => error_response(err),
            })
        }
        (&Method::POST, ["v1", "goals", id, "resume"]) => {
            let id = (*id).to_string();
            Some(match bridge.goals().resume(&id, now_ms()) {
                Ok(goal) => json_response(StatusCode::OK, &json!({ "ok": true, "goal": goal })),
                Err(err) => error_response(err),
            })
        }
        (&Method::POST, ["v1", "goals", id, "stop"]) => {
            let id = (*id).to_string();
            let reason = match read_optional_json::<Value>(req).await {
                Ok(Some(v)) => v
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("stopped by user")
                    .to_string(),
                Ok(None) => "stopped by user".to_string(),
                Err(err) => return Some(error_response(err)),
            };
            Some(match bridge.goals().stop(&id, &reason, now_ms()) {
                Ok(goal) => json_response(StatusCode::OK, &json!({ "ok": true, "goal": goal })),
                Err(err) => error_response(err),
            })
        }
        _ => None,
    }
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
