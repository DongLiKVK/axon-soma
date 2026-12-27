//! HTTP route delegation for `/v1/schedules` and `/v1/goals` (populated by W3-A).

use std::sync::Arc;

use http::{Method, Request, Response};
use hyper::body::Incoming;

use crate::{BridgeBody, SessionBridge};

/// Returns `true` when `segments` belongs to automation HTTP routes.
#[must_use]
pub(crate) fn handles_path(segments: &[&str]) -> bool {
    matches!(segments, ["v1", "schedules", ..] | ["v1", "goals", ..])
}

/// Dispatches `/v1/schedules` and `/v1/goals` HTTP routes.
pub(crate) async fn try_route(
    _bridge: &Arc<SessionBridge>,
    _method: &Method,
    _segments: &[&str],
    _query: &str,
    _req: Request<Incoming>,
) -> Option<Response<BridgeBody>> {
    None
}
