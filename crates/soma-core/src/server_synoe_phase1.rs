//! HTTP route delegation for `/v1/synoe/*` Phase 1 orchestration, event catch-up,
//! task control, recovery confirmation, and read-only acceptance summary routes.
//!
//! # Module Card (§20.3)
//! - **Responsibility**: Expose `/v1/synoe/overview`, `/v1/synoe/events?since_seq=N`,
//!   `/v1/synoe/tasks/{id}/control`, `/v1/synoe/recovery/confirm`, and
//!   `/v1/synoe/acceptance`. Never exposes `/v1/synoe/edits/*` (reserved externally for
//!   S02/S03) and never emits `merged` / `已合入`.
//! - **Single Owner**: `soma-core::server_synoe_phase1`.
//! - **Allowed Callers**: `soma-core::server::route_bridge_request`.
//! - **Failure Modes**: `400 Bad Request` (invalid JSON, empty `command_id`/`confirmed_by`),
//!   `404 Not Found` (unknown task or route), `409 Conflict` (stale generation or
//!   conflicting duplicate `command_id`).
//! - **Recovery Command**: `cargo test -p soma-core --locked --offline --test synoe_phase1_e2e`
//! - **Tests**: `crates/soma-core/tests/synoe_phase1_e2e.rs`

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use hyper::body::{Bytes, Incoming};
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::synoe_phase1_orchestrator::{
    ConfirmRecoveryRequest, Phase1Error, SynoePhase1Orchestrator, TaskControlRequest,
};
use crate::{BridgeBody, SessionBridge, SomaError};

const MAX_PHASE1_BODY_BYTES: usize = 1024 * 1024;

static ORCHESTRATORS: LazyLock<Mutex<BTreeMap<PathBuf, Arc<SynoePhase1Orchestrator>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn orchestrator_for(bridge: &SessionBridge) -> Arc<SynoePhase1Orchestrator> {
    let key = bridge.config.data_dir.clone();
    let mut map = ORCHESTRATORS.lock();
    Arc::clone(
        map.entry(key.clone())
            .or_insert_with(|| Arc::new(SynoePhase1Orchestrator::open_for_bridge(key))),
    )
}

/// Returns `true` when `segments` belongs to `/v1/synoe/*` HTTP routes.
#[must_use]
pub(crate) fn handles_path(segments: &[&str]) -> bool {
    matches!(segments, ["v1", "synoe", ..])
}

/// Dispatches `/v1/synoe/*` HTTP routes.
pub(crate) async fn try_route(
    bridge: &Arc<SessionBridge>,
    method: &Method,
    segments: &[&str],
    query: &str,
    req: Request<Incoming>,
) -> Option<Response<BridgeBody>> {
    if matches!(segments, ["v1", "synoe", "master", ..]) {
        return crate::server_synoe_master::try_route(bridge, method, segments, query, req).await;
    }
    match (method, segments) {
        (&Method::GET, ["v1", "synoe", "overview"]) => {
            let orch = orchestrator_for(bridge);
            Some(json_response(StatusCode::OK, &orch.overview()))
        }
        (&Method::GET, ["v1", "synoe", "events"]) => {
            let since_seq = parse_since_seq(query);
            let orch = orchestrator_for(bridge);
            Some(json_response(StatusCode::OK, &orch.events_since(since_seq)))
        }
        (&Method::POST, ["v1", "synoe", "tasks", task_id, "control"]) => {
            let body = match read_json::<TaskControlRequest>(req).await {
                Ok(v) => v,
                Err((status, msg)) => return Some(error_response(status, &msg)),
            };
            let orch = orchestrator_for(bridge);
            match orch.control_task(task_id, body, now_ms()) {
                Ok(resp) => Some(json_response(StatusCode::OK, &resp)),
                Err(err) => Some(phase1_error_response(err)),
            }
        }
        (&Method::POST, ["v1", "synoe", "recovery", "confirm"]) => {
            let body = match read_json::<ConfirmRecoveryRequest>(req).await {
                Ok(v) => v,
                Err((status, msg)) => return Some(error_response(status, &msg)),
            };
            let orch = orchestrator_for(bridge);
            match orch.confirm_recovery(body, now_ms()) {
                Ok((recovery, event_seq)) => Some(json_response(
                    StatusCode::OK,
                    &json!({
                        "ok": true,
                        "recovery": recovery,
                        "event_seq": event_seq,
                    }),
                )),
                Err(err) => Some(phase1_error_response(err)),
            }
        }
        (&Method::GET, ["v1", "synoe", "acceptance"]) => {
            let orch = orchestrator_for(bridge);
            Some(json_response(StatusCode::OK, &orch.acceptance()))
        }
        _ => None,
    }
}

fn parse_since_seq(query: &str) -> u64 {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == "since_seq")
        .and_then(|(_, v)| v.parse::<u64>().ok())
        .unwrap_or(0)
}

fn phase1_error_response(err: Phase1Error) -> Response<BridgeBody> {
    let status = match &err {
        Phase1Error::TaskNotFound(_) => StatusCode::NOT_FOUND,
        Phase1Error::StaleGeneration { .. } | Phase1Error::ConflictingCommand { .. } => {
            StatusCode::CONFLICT
        }
        Phase1Error::InvalidRequest(_)
        | Phase1Error::VerifierRejected { .. }
        | Phase1Error::Worktree(_) => StatusCode::BAD_REQUEST,
    };
    error_response(status, &err.to_string())
}

fn error_response(status: StatusCode, message: &str) -> Response<BridgeBody> {
    json_response(status, &json!({ "ok": false, "error": message }))
}

fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response<BridgeBody> {
    let encoded = serde_json::to_vec(body)
        .unwrap_or_else(|_| b"{\"ok\":false,\"error\":\"serialization failure\"}".to_vec());
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(BridgeBody::single_body(Bytes::from(encoded)))
        .expect("static response builder")
}

async fn read_json<T: DeserializeOwned>(req: Request<Incoming>) -> Result<T, (StatusCode, String)> {
    let bytes = crate::server::read_body_with_limit(req.into_body(), MAX_PHASE1_BODY_BYTES)
        .await
        .map_err(|err| (err.status_code(), err.into_soma_error().to_string()))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            SomaError::InvalidRequest(e.to_string()).to_string(),
        )
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn phase1_body_cap_rejects_oversized_payload_with_413() {
        let oversized =
            http_body_util::Full::new(Bytes::from(vec![b'x'; MAX_PHASE1_BODY_BYTES + 1]));
        let err = crate::server::read_body_with_limit(oversized, MAX_PHASE1_BODY_BYTES)
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::PAYLOAD_TOO_LARGE);
        let resp = error_response(err.status_code(), &err.into_soma_error().to_string());
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}
