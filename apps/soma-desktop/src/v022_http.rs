#![forbid(unsafe_code)]

//! Loopback HTTP handlers bridging `/desktop/v022/*` routes to `v022_commands`.

use std::path::Path;

use http::header::{CACHE_CONTROL, CONTENT_TYPE};
use http::{Method, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Bytes, Incoming};
use serde::{Deserialize, Serialize};
use soma_core::{BridgeBody, UsageSummaryQuery};
use url::form_urlencoded;

use crate::v022_commands::{
    EmergencyStopCommandRequest, SetResourceProfileRequest, V022CommandError,
    get_v022_failure_lineage_status, get_v022_resource_profile, get_v022_usage_summary,
    set_v022_resource_profile, trigger_v022_emergency_stop,
};

const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;

fn parse_usage_query(query_str: Option<&str>) -> Result<UsageSummaryQuery, V022CommandError> {
    let mut out = UsageSummaryQuery::default();
    let Some(qs) = query_str else { return Ok(out) };
    for (key, val) in form_urlencoded::parse(qs.as_bytes()) {
        let t = val.trim();
        match key.as_ref() {
            "slotId" if !t.is_empty() => out.slot_id = Some(t.to_string()),
            "sinceMs" => {
                out.since_ms = Some(
                    t.parse::<u64>()
                        .map_err(|_| V022CommandError::new("invalid_request", "invalid sinceMs"))?,
                )
            }
            "untilMs" => {
                out.until_ms = Some(
                    t.parse::<u64>()
                        .map_err(|_| V022CommandError::new("invalid_request", "invalid untilMs"))?,
                )
            }
            _ => {}
        }
    }
    Ok(out)
}

async fn read_json_body<T: for<'de> Deserialize<'de>>(
    req: Request<Incoming>,
) -> Result<T, V022CommandError> {
    let bytes = req
        .into_body()
        .collect()
        .await
        .map_err(|e| V022CommandError::new("invalid_request", format!("read body failed: {e}")))?
        .to_bytes();
    if bytes.len() > MAX_REQUEST_BODY_BYTES {
        return Err(V022CommandError::new(
            "invalid_request",
            "request body exceeds 64 KiB limit",
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| V022CommandError::new("invalid_request", format!("invalid JSON body: {e}")))
}

fn v022_json<T: Serialize>(status: StatusCode, payload: &T) -> Response<BridgeBody> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .header(CACHE_CONTROL, "no-store")
        .body(BridgeBody::single_body(Bytes::from(body)))
        .unwrap_or_else(|_| Response::new(BridgeBody::single_body(Bytes::new())))
}

fn v022_err(err: V022CommandError) -> Response<BridgeBody> {
    v022_json(err.http_status(), &err)
}

/// Routes all `/desktop/v022/*` loopback HTTP requests.
pub(crate) async fn handle_v022_http(
    req: Request<Incoming>,
    engine_url: Option<&str>,
    data_dir: &Path,
) -> Response<BridgeBody> {
    let (method, path, query_str) = (
        req.method().clone(),
        req.uri().path().to_string(),
        req.uri().query().map(str::to_string),
    );
    match (method, path.as_str()) {
        (Method::GET, "/desktop/v022/usage-summary") => {
            let q = match parse_usage_query(query_str.as_deref()) {
                Ok(v) => v,
                Err(e) => return v022_err(e),
            };
            get_v022_usage_summary(engine_url, &q)
                .await
                .map_or_else(v022_err, |v| v022_json(StatusCode::OK, &v))
        }
        (Method::GET, "/desktop/v022/resource-profile") => get_v022_resource_profile(engine_url)
            .await
            .map_or_else(v022_err, |s| v022_json(StatusCode::OK, &s)),
        (Method::POST, "/desktop/v022/resource-profile") => {
            let payload: SetResourceProfileRequest = match read_json_body(req).await {
                Ok(v) => v,
                Err(e) => return v022_err(e),
            };
            set_v022_resource_profile(engine_url, &payload.profile)
                .await
                .map_or_else(v022_err, |s| v022_json(StatusCode::OK, &s))
        }
        (Method::POST, "/desktop/v022/emergency-stop") => {
            let payload: EmergencyStopCommandRequest = match read_json_body(req).await {
                Ok(v) => v,
                Err(e) => return v022_err(e),
            };
            if !payload.confirmed {
                return v022_err(V022CommandError::confirmation_required(
                    "emergency-stop refused: explicit confirmed=true is required",
                ));
            }
            let res = tokio::task::spawn_blocking(move || trigger_v022_emergency_stop(&payload))
                .await
                .unwrap_or_else(|e| {
                    Err(V022CommandError::new(
                        "emergency_stop_failed",
                        format!("emergency-stop task failed: {e}"),
                    ))
                });
            res.map_or_else(v022_err, |r| v022_json(StatusCode::OK, &r))
        }
        (Method::GET, "/desktop/v022/failure-lineage") => {
            v022_json(StatusCode::OK, &get_v022_failure_lineage_status(data_dir))
        }
        _ => v022_err(V022CommandError::new(
            "not_found",
            format!("unknown v022 endpoint: {path}"),
        )),
    }
}
