//! HTTP route delegation for `/v1/synoe/master/*` Synoe Master Host endpoints.
//!
//! Enforces 1 MiB body size cap (HTTP 413), strict JSON parsing (rejecting duplicate keys
//! and non-finite numbers), and never exposes merge actions or emits forbidden merge terms.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use http::header::CONTENT_TYPE;
use http::{Method, Request, Response, StatusCode};
use hyper::body::{Bytes, Incoming};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::synoe_master::{
    IndependentVerdict, IntakeGoalRequest, MasterError, PlanPreviewRequest, PreacceptRequest,
    SubmitAndDispatchRequest, SynoeMasterHost, TrustedServiceRegistry, parse_strict_json,
};
use crate::{BridgeBody, SessionBridge};

const MAX_MASTER_BODY_BYTES: usize = 1024 * 1024;
const TRUSTED_REGISTRY_REL: &str = "synoe_master/trusted_registry.json";

static HOSTS: LazyLock<Mutex<BTreeMap<PathBuf, Arc<SynoeMasterHost>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn host_for(bridge: &SessionBridge) -> Result<Arc<SynoeMasterHost>, MasterError> {
    let key = bridge.config.data_dir.clone();
    let mut map = HOSTS.lock();
    if let Some(existing) = map.get(&key) {
        return Ok(Arc::clone(existing));
    }
    let reg_path = key.join(TRUSTED_REGISTRY_REL);
    let registry = if reg_path.exists() {
        TrustedServiceRegistry::load_from_host_json_file(&reg_path)?
    } else {
        TrustedServiceRegistry::default()
    };
    let host = Arc::new(SynoeMasterHost::open(&key, registry)?);
    map.insert(key, Arc::clone(&host));
    Ok(host)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InboxPollBody {
    #[serde(default = "default_inbox_limit")]
    limit: u64,
    #[serde(default)]
    project: Option<String>,
}

const fn default_inbox_limit() -> u64 {
    20
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeBody {
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmReopenBody {
    confirmed_by: String,
    #[serde(default)]
    note: Option<String>,
}

/// Dispatches `/v1/synoe/master/*` HTTP routes.
pub(crate) async fn try_route(
    bridge: &Arc<SessionBridge>,
    method: &Method,
    segments: &[&str],
    query: &str,
    req: Request<Incoming>,
) -> Option<Response<BridgeBody>> {
    let host = match host_for(bridge) {
        Ok(h) => h,
        Err(err) => return Some(master_error_response(err)),
    };
    match (method, segments) {
        (&Method::GET, ["v1", "synoe", "master", "status"]) => {
            Some(json_response(StatusCode::OK, &host.status()))
        }
        (&Method::GET, ["v1", "synoe", "master", "runs"]) => Some(json_response(
            StatusCode::OK,
            &json!({ "runs": host.list_runs() }),
        )),
        (&Method::POST, ["v1", "synoe", "master", "runs", "intake"]) => {
            let body = match read_strict_json::<IntakeGoalRequest>(req).await {
                Ok(v) => v,
                Err((st, msg)) => return Some(error_response(st, &msg)),
            };
            Some(match host.intake_goal(body, now_sec()) {
                Ok(run) => json_response(StatusCode::OK, &run),
                Err(err) => master_error_response(err),
            })
        }
        (&Method::GET, ["v1", "synoe", "master", "runs", run_id]) => {
            Some(match host.get_run(run_id) {
                Ok(run) => json_response(StatusCode::OK, &run),
                Err(err) => master_error_response(err),
            })
        }
        (&Method::POST, ["v1", "synoe", "master", "runs", run_id, "plan-preview"]) => {
            let body = match read_strict_json::<PlanPreviewRequest>(req).await {
                Ok(v) => v,
                Err((st, msg)) => return Some(error_response(st, &msg)),
            };
            Some(match host.preview_plan(run_id, body, now_sec()) {
                Ok(run) => json_response(StatusCode::OK, &run),
                Err(err) => master_error_response(err),
            })
        }
        (&Method::POST, ["v1", "synoe", "master", "runs", run_id, "submit"]) => {
            let body = match read_strict_json::<SubmitAndDispatchRequest>(req).await {
                Ok(v) => v,
                Err((st, msg)) => return Some(error_response(st, &msg)),
            };
            Some(match host.commit_and_dispatch(run_id, body, now_sec()) {
                Ok(run) => json_response(StatusCode::OK, &run),
                Err(err) => master_error_response(err),
            })
        }
        (&Method::POST, ["v1", "synoe", "master", "runs", run_id, "poll"]) => {
            Some(match host.poll_run(run_id, now_sec()) {
                Ok(run) => json_response(StatusCode::OK, &run),
                Err(err) => master_error_response(err),
            })
        }
        (&Method::POST, ["v1", "synoe", "master", "runs", run_id, "preaccept"]) => {
            let body = match read_strict_json::<PreacceptRequest>(req).await {
                Ok(v) => v,
                Err((st, msg)) => return Some(error_response(st, &msg)),
            };
            Some(
                match host.run_preaccept_and_remediate(run_id, body, now_sec()) {
                    Ok(res) => json_response(StatusCode::OK, &res),
                    Err(err) => master_error_response(err),
                },
            )
        }
        (&Method::POST, ["v1", "synoe", "master", "runs", run_id, "verdict"]) => {
            let body = match read_strict_json::<IndependentVerdict>(req).await {
                Ok(v) => v,
                Err((st, msg)) => return Some(error_response(st, &msg)),
            };
            Some(
                match host.record_independent_verdict(run_id, body, now_sec()) {
                    Ok(run) => json_response(StatusCode::OK, &run),
                    Err(err) => master_error_response(err),
                },
            )
        }
        (&Method::POST, ["v1", "synoe", "master", "runs", run_id, "revoke"]) => {
            let body = match read_strict_json::<RevokeBody>(req).await {
                Ok(v) => v,
                Err((st, msg)) => return Some(error_response(st, &msg)),
            };
            Some(
                match host.revoke_authorization(run_id, &body.reason, now_sec()) {
                    Ok(run) => json_response(StatusCode::OK, &run),
                    Err(err) => master_error_response(err),
                },
            )
        }
        (&Method::POST, ["v1", "synoe", "master", "inbox", "poll"]) => {
            let body = match read_strict_json::<InboxPollBody>(req).await {
                Ok(v) => v,
                Err((st, msg)) => return Some(error_response(st, &msg)),
            };
            let res = match body.project.as_deref() {
                Some(proj) => host.poll_inbox_for_project(proj, body.limit, now_sec()),
                None => host.poll_inbox(body.limit, now_sec()),
            };
            Some(match res {
                Ok(r) => json_response(StatusCode::OK, &r),
                Err(err) => master_error_response(err),
            })
        }
        (&Method::GET, ["v1", "synoe", "master", "review"]) => {
            let project = parse_query_param(query, "project").unwrap_or_default();
            let sha = parse_query_param(query, "candidate_sha256").unwrap_or_default();
            if project.is_empty() || sha.is_empty() {
                return Some(error_response(
                    StatusCode::BAD_REQUEST,
                    "missing required query parameters 'project' and 'candidate_sha256'",
                ));
            }
            Some(match host.inspect_review_evidence(&project, &sha) {
                Ok(v) => json_response(StatusCode::OK, &v),
                Err(err) => master_error_response(err),
            })
        }
        (&Method::GET, ["v1", "synoe", "master", "notifications"]) => Some(json_response(
            StatusCode::OK,
            &json!({ "notifications": host.list_notifications() }),
        )),
        (&Method::POST, ["v1", "synoe", "master", "recovery", "confirm"]) => {
            let body = match read_strict_json::<ConfirmReopenBody>(req).await {
                Ok(v) => v,
                Err((st, msg)) => return Some(error_response(st, &msg)),
            };
            Some(
                match host.confirm_reopen(&body.confirmed_by, body.note, now_sec()) {
                    Ok(status) => json_response(StatusCode::OK, &status),
                    Err(err) => master_error_response(err),
                },
            )
        }
        (&Method::GET, ["v1", "synoe", "master", "events"]) => {
            let run_id = parse_query_param(query, "run_id").unwrap_or_default();
            if run_id.is_empty() {
                return Some(error_response(
                    StatusCode::BAD_REQUEST,
                    "missing required query parameter 'run_id'",
                ));
            }
            let since_seq = parse_query_param(query, "since_seq")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            Some(match host.events_since(&run_id, since_seq) {
                Ok(events) => json_response(StatusCode::OK, &json!({ "events": events })),
                Err(err) => master_error_response(err),
            })
        }
        _ => None,
    }
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
}

fn master_error_response(err: MasterError) -> Response<BridgeBody> {
    let status = match &err {
        MasterError::InvalidInput(_) | MasterError::Serialization(_) => StatusCode::BAD_REQUEST,
        MasterError::Unauthorized(_) => StatusCode::FORBIDDEN,
        MasterError::NotFound(_) => StatusCode::NOT_FOUND,
        MasterError::Conflict(_) | MasterError::ReopenReadonly(_) => StatusCode::CONFLICT,
        MasterError::Blocked(_) | MasterError::Budget(_) | MasterError::Expired(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        MasterError::Transport(_) | MasterError::Io(_) => StatusCode::BAD_GATEWAY,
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

async fn read_strict_json<T: DeserializeOwned>(
    req: Request<Incoming>,
) -> Result<T, (StatusCode, String)> {
    let bytes = crate::server::read_body_with_limit(req.into_body(), MAX_MASTER_BODY_BYTES)
        .await
        .map_err(|err| (err.status_code(), err.into_soma_error().to_string()))?;
    let raw = std::str::from_utf8(&bytes)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid UTF-8 body: {e}")))?;
    let val = parse_strict_json(raw).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    serde_json::from_value(val).map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
}

fn now_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn master_body_cap_rejects_oversized_payload_with_413() {
        let oversized =
            http_body_util::Full::new(Bytes::from(vec![b'x'; MAX_MASTER_BODY_BYTES + 1]));
        let err = crate::server::read_body_with_limit(oversized, MAX_MASTER_BODY_BYTES)
            .await
            .unwrap_err();
        assert_eq!(err.status_code(), StatusCode::PAYLOAD_TOO_LARGE);
        let resp = error_response(err.status_code(), &err.into_soma_error().to_string());
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}
