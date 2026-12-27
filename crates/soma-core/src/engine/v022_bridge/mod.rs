#![forbid(unsafe_code)]

//! Loopback v0.2.1/v0.2.2 bridge client for `:4771`: usage APIs, resource profile hot-switch,
//! daemon-independent `emergency-stop` CLI runner, and sanitized failure-lineage JSONL export.

mod emergency_stop;
mod failure_lineage;
mod failure_lineage_job;
mod resource_profile;
mod usage;

pub use emergency_stop::*;
pub use failure_lineage::*;
pub use failure_lineage_job::*;
pub use resource_profile::*;
pub use usage::*;

use std::time::Duration;

use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderValue};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::de::DeserializeOwned;
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::SomaError;
use crate::engine::{AxonEngineClient, AxonEngineConfig};

/// Default upper bound for HTTP response bodies read by v0.2.2 bridge endpoints (4 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

pub(crate) async fn bounded_http_request(
    config: &AxonEngineConfig,
    method: Method,
    path: &str,
    json_body: Option<Vec<u8>>,
    max_bytes: usize,
) -> Result<(StatusCode, Vec<u8>), SomaError> {
    if max_bytes == 0 {
        return Err(SomaError::InvalidRequest(
            "max_response_bytes must be > 0".into(),
        ));
    }
    let base_url = config.validate()?;
    let host = base_url
        .host_str()
        .ok_or_else(|| SomaError::InvalidRequest("missing engine host".into()))?
        .to_string();
    let port = base_url.port_or_known_default().unwrap_or(4771);
    let connect_host = host.trim_matches(['[', ']']).to_string();
    let deadline = Duration::from_millis(config.timeout_ms);

    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(HOST, format!("{host}:{port}"));
    if json_body.is_some() {
        builder = builder.header(CONTENT_TYPE, "application/json");
    }
    if let Some(tok) = config
        .mcp_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let value = HeaderValue::from_str(&format!("Bearer {tok}")).map_err(|_| {
            SomaError::InvalidRequest("invalid engine auth header (token redacted)".into())
        })?;
        builder = builder.header(AUTHORIZATION, value);
    }
    let req = builder
        .body(Full::new(json_body.map(Bytes::from).unwrap_or_default()))
        .map_err(|e| SomaError::Io(format!("failed building engine request: {e}")))?;

    timeout(deadline, async move {
        let tcp = TcpStream::connect((connect_host.as_str(), port))
            .await
            .map_err(|e| {
                SomaError::Io(format!("failed connecting to {connect_host}:{port}: {e}"))
            })?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(tcp))
            .await
            .map_err(|e| SomaError::Io(format!("engine HTTP/1.1 handshake failed: {e}")))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| SomaError::Io(format!("engine HTTP/1.1 request failed: {e}")))?;
        let status = resp.status();
        if let Some(len) = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<usize>().ok())
            && len > max_bytes
        {
            return Err(SomaError::Io(format!(
                "engine response Content-Length {len} exceeds limit {max_bytes}"
            )));
        }
        let mut body = resp.into_body();
        let mut out = Vec::new();
        while let Some(frame_res) = body.frame().await {
            let frame = frame_res
                .map_err(|e| SomaError::Io(format!("failed reading response frame: {e}")))?;
            if let Ok(chunk) = frame.into_data() {
                if out.len().saturating_add(chunk.len()) > max_bytes {
                    return Err(SomaError::Io(format!(
                        "engine response body exceeds limit {max_bytes} bytes"
                    )));
                }
                out.extend_from_slice(&chunk);
            }
        }
        Ok((status, out))
    })
    .await
    .map_err(|_| {
        SomaError::Io(format!(
            "engine request timed out after {}ms",
            config.timeout_ms
        ))
    })?
}

pub(crate) fn decode_ok_json<T: DeserializeOwned>(
    status: StatusCode,
    bytes: &[u8],
    label: &str,
) -> Result<T, SomaError> {
    if !status.is_success() {
        let snippet = redact_sensitive_text(&String::from_utf8_lossy(bytes));
        return Err(SomaError::Io(format!(
            "{label} returned HTTP {}: {snippet}",
            status.as_u16()
        )));
    }
    serde_json::from_slice(bytes)
        .map_err(|e| SomaError::Serialization(format!("failed decoding {label} response: {e}")))
}

pub(crate) fn validate_time_range(
    since_ms: Option<u64>,
    until_ms: Option<u64>,
) -> Result<(), SomaError> {
    if let (Some(since), Some(until)) = (since_ms, until_ms)
        && since > until
    {
        return Err(SomaError::InvalidRequest(
            "sinceMs must be <= untilMs".into(),
        ));
    }
    Ok(())
}

impl AxonEngineClient {
    /// Calls `GET /api/usage/calls` with [`DEFAULT_MAX_RESPONSE_BYTES`].
    pub async fn fetch_usage_calls(
        &self,
        filter: &UsageCallsFilter,
    ) -> Result<UsageCallsPage, SomaError> {
        fetch_usage_calls(self, filter).await
    }

    /// Calls `GET /api/usage/calls` with an explicit response byte limit.
    pub async fn fetch_usage_calls_bounded(
        &self,
        filter: &UsageCallsFilter,
        max_bytes: usize,
    ) -> Result<UsageCallsPage, SomaError> {
        fetch_usage_calls_bounded(self, filter, max_bytes).await
    }

    /// Calls `GET /api/usage/summary`.
    pub async fn fetch_usage_summary(
        &self,
        query: &UsageSummaryQuery,
    ) -> Result<UsageSummaryResponse, SomaError> {
        fetch_usage_summary(self, query).await
    }

    /// Calls `GET /api/resource-profile`.
    pub async fn get_resource_profile(&self) -> Result<ResourceProfileSnapshot, SomaError> {
        get_resource_profile(self).await
    }

    /// Calls `POST /api/resource-profile`.
    pub async fn set_resource_profile(
        &self,
        mode: ResourceProfileMode,
    ) -> Result<ResourceProfileSnapshot, SomaError> {
        set_resource_profile(self, mode).await
    }
}
