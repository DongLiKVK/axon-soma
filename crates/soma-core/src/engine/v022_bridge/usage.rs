#![forbid(unsafe_code)]

//! Typed client wrappers for `GET /api/usage/calls` and `GET /api/usage/summary`.

use std::collections::BTreeMap;

use http::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::form_urlencoded;

use crate::SomaError;
use crate::engine::AxonEngineClient;

use super::{
    DEFAULT_MAX_RESPONSE_BYTES, bounded_http_request, decode_ok_json, validate_time_range,
};

const USAGE_CALLS_PATH: &str = "/api/usage/calls";
const USAGE_SUMMARY_PATH: &str = "/api/usage/summary";

fn append_opt_trimmed(
    ser: &mut form_urlencoded::Serializer<'_, String>,
    key: &str,
    val: Option<&str>,
) {
    if let Some(trimmed) = val.map(str::trim).filter(|s| !s.is_empty()) {
        ser.append_pair(key, trimmed);
    }
}

/// Query filter for `GET /api/usage/calls`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageCallsFilter {
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub cursor: Option<String>,
    pub slot_id: Option<String>,
    pub model: Option<String>,
    pub status: Option<String>,
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
}

impl UsageCallsFilter {
    fn to_path(&self) -> Result<String, SomaError> {
        if self.limit == Some(0) {
            return Err(SomaError::InvalidRequest(
                "usage calls limit must be >= 1".into(),
            ));
        }
        validate_time_range(self.since_ms, self.until_ms)?;
        let mut ser = form_urlencoded::Serializer::new(String::new());
        if let Some(v) = self.limit {
            ser.append_pair("limit", &v.to_string());
        }
        if let Some(v) = self.offset {
            ser.append_pair("offset", &v.to_string());
        }
        append_opt_trimmed(&mut ser, "cursor", self.cursor.as_deref());
        append_opt_trimmed(&mut ser, "slotId", self.slot_id.as_deref());
        append_opt_trimmed(&mut ser, "model", self.model.as_deref());
        append_opt_trimmed(&mut ser, "status", self.status.as_deref());
        if let Some(v) = self.since_ms {
            ser.append_pair("sinceMs", &v.to_string());
        }
        if let Some(v) = self.until_ms {
            ser.append_pair("untilMs", &v.to_string());
        }
        let qs = ser.finish();
        Ok(if qs.is_empty() {
            USAGE_CALLS_PATH.into()
        } else {
            format!("{USAGE_CALLS_PATH}?{qs}")
        })
    }
}

/// One redacted per-call row returned by `GET /api/usage/calls`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCallRow {
    pub request_id: String,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub logical_task_id: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub attempt_id: Option<String>,
    pub slot_id: String,
    #[serde(default)]
    pub backend_kind: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
    pub model: String,
    #[serde(default)]
    pub cost_tier: Option<String>,
    pub status: String,
    #[serde(default)]
    pub raw_status: Option<String>,
    pub created_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: Option<u64>,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub uncached_prompt_tokens: Option<u64>,
    #[serde(default)]
    pub cached_prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub total_tokens: Option<u64>,
    #[serde(default)]
    pub cache_hit_rate: Option<f64>,
    #[serde(default)]
    pub cache_hit_rate_pct: Option<f64>,
    #[serde(default)]
    pub cost_known: bool,
    #[serde(default)]
    pub cost_unit: Option<String>,
    #[serde(default)]
    pub cost_amount: Option<u64>,
    #[serde(default)]
    pub routing_reason: Option<String>,
    #[serde(default)]
    pub finish_reason: Option<String>,
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub failure_class: Option<String>,
    #[serde(default)]
    pub failure_reason: Option<String>,
    #[serde(default)]
    pub failure_signature: Option<String>,
    #[serde(default)]
    pub verification_outcome: Option<String>,
    #[serde(default)]
    pub empty_output: bool,
    #[serde(default)]
    pub redaction_hits: u64,
    #[serde(default)]
    pub timings: Option<Value>,
}

/// Paginated response from `GET /api/usage/calls`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCallsPage {
    pub ok: bool,
    pub total: usize,
    pub limit: usize,
    pub offset: usize,
    pub has_more: bool,
    #[serde(default)]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub filters: Option<Value>,
    pub calls: Vec<UsageCallRow>,
}

/// Query filter for `GET /api/usage/summary`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageSummaryQuery {
    pub slot_id: Option<String>,
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
}

impl UsageSummaryQuery {
    fn to_path(&self) -> Result<String, SomaError> {
        validate_time_range(self.since_ms, self.until_ms)?;
        let mut ser = form_urlencoded::Serializer::new(String::new());
        append_opt_trimmed(&mut ser, "slotId", self.slot_id.as_deref());
        if let Some(v) = self.since_ms {
            ser.append_pair("sinceMs", &v.to_string());
        }
        if let Some(v) = self.until_ms {
            ser.append_pair("untilMs", &v.to_string());
        }
        let qs = ser.finish();
        Ok(if qs.is_empty() {
            USAGE_SUMMARY_PATH.into()
        } else {
            format!("{USAGE_SUMMARY_PATH}?{qs}")
        })
    }
}

/// Aggregate usage bucket matching `axon-rs` `UsageAggregateBucket`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageAggregateBucket {
    pub calls: u64,
    pub completed: u64,
    pub failed: u64,
    pub running: u64,
    pub cancelled: u64,
    pub success_rate: f64,
    pub prompt_tokens: u64,
    pub uncached_prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub token_known_calls: u64,
    pub cache_known_calls: u64,
    pub cache_hit_rate: Option<f64>,
    pub cache_hit_rate_pct: Option<f64>,
    pub cost_known_calls: u64,
    pub cost_unknown_calls: u64,
    #[serde(default)]
    pub known_cost_by_unit: BTreeMap<String, u64>,
    pub avg_latency_ms: Option<u64>,
    pub p50_latency_ms: Option<u64>,
    pub p95_latency_ms: Option<u64>,
}

/// Response from `GET /api/usage/summary`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummaryResponse {
    pub ok: bool,
    #[serde(default)]
    pub filters: Option<Value>,
    pub global: UsageAggregateBucket,
    #[serde(default)]
    pub by_slot: BTreeMap<String, UsageAggregateBucket>,
    #[serde(default)]
    pub by_model: BTreeMap<String, UsageAggregateBucket>,
}

/// Calls `GET /api/usage/calls` with an explicit response byte ceiling.
pub async fn fetch_usage_calls_bounded(
    client: &AxonEngineClient,
    filter: &UsageCallsFilter,
    max_response_bytes: usize,
) -> Result<UsageCallsPage, SomaError> {
    let path = filter.to_path()?;
    let (status, bytes) = bounded_http_request(
        client.config(),
        Method::GET,
        &path,
        None,
        max_response_bytes,
    )
    .await?;
    let page: UsageCallsPage = decode_ok_json(status, &bytes, "axon-rs /api/usage/calls")?;
    if !page.ok {
        return Err(SomaError::Io(
            "axon-rs /api/usage/calls reported ok=false".into(),
        ));
    }
    Ok(page)
}

/// Calls `GET /api/usage/calls` with [`DEFAULT_MAX_RESPONSE_BYTES`].
pub async fn fetch_usage_calls(
    client: &AxonEngineClient,
    filter: &UsageCallsFilter,
) -> Result<UsageCallsPage, SomaError> {
    fetch_usage_calls_bounded(client, filter, DEFAULT_MAX_RESPONSE_BYTES).await
}

/// Calls `GET /api/usage/summary` with [`DEFAULT_MAX_RESPONSE_BYTES`].
pub async fn fetch_usage_summary(
    client: &AxonEngineClient,
    query: &UsageSummaryQuery,
) -> Result<UsageSummaryResponse, SomaError> {
    let path = query.to_path()?;
    let (status, bytes) = bounded_http_request(
        client.config(),
        Method::GET,
        &path,
        None,
        DEFAULT_MAX_RESPONSE_BYTES,
    )
    .await?;
    let resp: UsageSummaryResponse = decode_ok_json(status, &bytes, "axon-rs /api/usage/summary")?;
    if !resp.ok {
        return Err(SomaError::Io(
            "axon-rs /api/usage/summary reported ok=false".into(),
        ));
    }
    Ok(resp)
}
