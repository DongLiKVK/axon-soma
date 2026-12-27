#![forbid(unsafe_code)]

//! Desktop backend commands and loopback HTTP handlers bridging `soma-desktop`
//! to `soma_core`'s v0.2.2 `:4771` APIs.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Duration;

use http::StatusCode;
use serde::{Deserialize, Serialize};
use soma_core::{
    AxonEngineClient, AxonEngineConfig, CommandOutput, EmergencyStopReceipt, EmergencyStopRequest,
    EmergencyStopTarget, ResourceProfileMode, ResourceProfileSnapshot, SomaError,
    UsageSummaryQuery, UsageSummaryResponse, fetch_usage_summary, get_resource_profile,
    invoke_emergency_stop, invoke_emergency_stop_with, redact_sensitive_text, set_resource_profile,
};

/// Relative path under `data_dir` where sanitized failure-lineage events are exported.
pub const DEFAULT_FAILURE_LINEAGE_REL_PATH: &str = "evolution/failure_lineage.jsonl";
/// Default timeout for `:4771` v0.2.2 desktop requests and emergency-stop CLI runs.
pub const V022_DEFAULT_TIMEOUT_MS: u64 = 5_000;

const MAX_LINEAGE_COUNT_BYTES: u64 = 8 * 1024 * 1024;

/// Structured error returned by all `v022_commands` entry points.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V022CommandError {
    pub ok: bool,
    pub error_code: String,
    pub error: String,
    pub message: String,
}

impl V022CommandError {
    #[must_use]
    pub fn new(error_code: impl Into<String>, raw_message: impl AsRef<str>) -> Self {
        let message = redact_sensitive_text(raw_message.as_ref());
        Self {
            ok: false,
            error_code: error_code.into(),
            error: message.clone(),
            message,
        }
    }

    #[must_use]
    pub fn confirmation_required(msg: &str) -> Self {
        Self::new("confirmation_required", msg)
    }

    #[must_use]
    pub fn invalid_profile(raw: &str) -> Self {
        Self::new(
            "invalid_resource_profile",
            format!(
                "invalid resource profile '{}'; allowed values: light, balanced, full",
                raw.trim()
            ),
        )
    }

    #[must_use]
    pub fn engine_not_configured() -> Self {
        Self::new(
            "engine_not_configured",
            "local :4771 engine URL is not configured (standalone mode)",
        )
    }

    #[must_use]
    pub fn http_status(&self) -> StatusCode {
        match self.error_code.as_str() {
            "confirmation_required" | "invalid_resource_profile" | "invalid_request" => {
                StatusCode::BAD_REQUEST
            }
            "engine_not_configured" => StatusCode::SERVICE_UNAVAILABLE,
            "not_found" => StatusCode::NOT_FOUND,
            _ => StatusCode::BAD_GATEWAY,
        }
    }
}

/// Compact usage summary view returned to the desktop UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct V022UsageSummaryView {
    pub ok: bool,
    pub calls: u64,
    pub completed: u64,
    pub failed: u64,
    pub running: u64,
    pub cancelled: u64,
    pub prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub cache_hit_rate_pct: Option<f64>,
    pub avg_latency_ms: Option<u64>,
    pub p95_latency_ms: Option<u64>,
    pub raw: UsageSummaryResponse,
}

impl From<UsageSummaryResponse> for V022UsageSummaryView {
    fn from(raw: UsageSummaryResponse) -> Self {
        let g = &raw.global;
        let cache_hit_rate_pct = g.cache_hit_rate_pct.or_else(|| {
            g.cache_hit_rate
                .map(|r| if r <= 1.0 { r * 100.0 } else { r })
        });
        Self {
            ok: raw.ok,
            calls: g.calls,
            completed: g.completed,
            failed: g.failed,
            running: g.running,
            cancelled: g.cancelled,
            prompt_tokens: g.prompt_tokens,
            cached_prompt_tokens: g.cached_prompt_tokens,
            completion_tokens: g.completion_tokens,
            total_tokens: g.total_tokens,
            cache_hit_rate_pct,
            avg_latency_ms: g.avg_latency_ms,
            p95_latency_ms: g.p95_latency_ms,
            raw,
        }
    }
}

/// Payload for `POST /desktop/v022/resource-profile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetResourceProfileRequest {
    pub profile: String,
}

/// Payload for `POST /desktop/v022/emergency-stop` (`confirmed` defaults to `false`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EmergencyStopCommandRequest {
    #[serde(default)]
    pub confirmed: bool,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub bin_path: Option<String>,
    #[serde(default)]
    pub db_path: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// Status and redaction metadata for the sanitized failure-lineage JSONL file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureLineageStatusView {
    pub ok: bool,
    pub jsonl_path: String,
    pub exists: bool,
    pub record_count: usize,
    pub redaction_enabled: bool,
    pub redaction_note: String,
    pub schema_compatible_with: String,
}

/// Constructs a loopback-validated [`AxonEngineClient`] for v0.2.2 endpoints.
pub fn build_v022_engine_client(
    engine_url: Option<&str>,
    mcp_token: Option<String>,
    timeout_ms: u64,
) -> Result<AxonEngineClient, V022CommandError> {
    let base_url = engine_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(V022CommandError::engine_not_configured)?;
    AxonEngineClient::new(AxonEngineConfig {
        base_url: base_url.to_string(),
        mcp_token,
        timeout_ms: if timeout_ms == 0 {
            V022_DEFAULT_TIMEOUT_MS
        } else {
            timeout_ms
        },
    })
    .map_err(|e| V022CommandError::new("invalid_request", e.to_string()))
}

fn env_mcp_token() -> Option<String> {
    std::env::var("AXON_MCP_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn default_client(engine_url: Option<&str>) -> Result<AxonEngineClient, V022CommandError> {
    build_v022_engine_client(engine_url, env_mcp_token(), V022_DEFAULT_TIMEOUT_MS)
}

/// Fetches global usage summary from `GET /api/usage/summary`.
pub async fn get_v022_usage_summary(
    engine_url: Option<&str>,
    query: &UsageSummaryQuery,
) -> Result<V022UsageSummaryView, V022CommandError> {
    let client = default_client(engine_url)?;
    let resp = fetch_usage_summary(&client, query)
        .await
        .map_err(|e| V022CommandError::new("upstream_error", e.to_string()))?;
    Ok(V022UsageSummaryView::from(resp))
}

/// Fetches the current host resource profile from `GET /api/resource-profile`.
pub async fn get_v022_resource_profile(
    engine_url: Option<&str>,
) -> Result<ResourceProfileSnapshot, V022CommandError> {
    let client = default_client(engine_url)?;
    get_resource_profile(&client)
        .await
        .map_err(|e| V022CommandError::new("upstream_error", e.to_string()))
}

/// Validates and hot-switches the resource profile (fails closed before network I/O).
pub async fn set_v022_resource_profile(
    engine_url: Option<&str>,
    raw_profile: &str,
) -> Result<ResourceProfileSnapshot, V022CommandError> {
    let mode = ResourceProfileMode::parse(raw_profile)
        .map_err(|_| V022CommandError::invalid_profile(raw_profile))?;
    let client = default_client(engine_url)?;
    set_resource_profile(&client, mode)
        .await
        .map_err(|e| V022CommandError::new("upstream_error", e.to_string()))
}

fn build_estop_request(
    req: &EmergencyStopCommandRequest,
) -> Result<EmergencyStopRequest, V022CommandError> {
    if !req.confirmed {
        return Err(V022CommandError::confirmation_required(
            "emergency-stop refused: explicit confirmed=true is required",
        ));
    }
    let (bin_path, db_path) = (
        req.bin_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(|| PathBuf::from("axon"), PathBuf::from),
        req.db_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
    );
    let target = req
        .run_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or(EmergencyStopTarget::All, |id| {
            EmergencyStopTarget::RunId(id.to_string())
        });
    Ok(EmergencyStopRequest {
        bin_path,
        target,
        db_path,
        timeout_ms: req.timeout_ms.unwrap_or(V022_DEFAULT_TIMEOUT_MS),
    })
}

/// Runs daemon-independent `axon emergency-stop --json` via an injected runner (fail-closed).
pub fn trigger_v022_emergency_stop_with<F>(
    req: &EmergencyStopCommandRequest,
    runner: F,
) -> Result<EmergencyStopReceipt, V022CommandError>
where
    F: FnOnce(&Path, &[String], Duration) -> Result<CommandOutput, SomaError>,
{
    let estop_req = build_estop_request(req)?;
    invoke_emergency_stop_with(&estop_req, runner)
        .map_err(|e| V022CommandError::new("emergency_stop_failed", e.to_string()))
}

/// Runs daemon-independent `axon emergency-stop --json` after checking `req.confirmed == true`.
pub fn trigger_v022_emergency_stop(
    req: &EmergencyStopCommandRequest,
) -> Result<EmergencyStopReceipt, V022CommandError> {
    let estop_req = build_estop_request(req)?;
    invoke_emergency_stop(&estop_req)
        .map_err(|e| V022CommandError::new("emergency_stop_failed", e.to_string()))
}

/// Returns the failure-lineage JSONL path, existence, line count, and redaction policy status.
#[must_use]
pub fn get_v022_failure_lineage_status(data_dir: &Path) -> FailureLineageStatusView {
    let path = data_dir.join(DEFAULT_FAILURE_LINEAGE_REL_PATH);
    let exists = path.is_file();
    let record_count = if exists {
        count_non_empty_jsonl_lines(&path)
    } else {
        0
    };
    FailureLineageStatusView {
        ok: true,
        jsonl_path: path.display().to_string(),
        exists,
        record_count,
        redaction_enabled: true,
        redaction_note: "写入前自动剥离密钥、Bearer Token、PEM 块与控制换行符（UTF-8 安全脱敏）"
            .to_string(),
        schema_compatible_with: "axon-rs/scripts/evolution/archive.mjs#loadFailuresFromJsonl"
            .to_string(),
    }
}

fn count_non_empty_jsonl_lines(path: &Path) -> usize {
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    if meta.len() > MAX_LINEAGE_COUNT_BYTES {
        return 0;
    }
    let Ok(file) = File::open(path) else { return 0 };
    BufReader::new(file)
        .lines()
        .take_while(Result::is_ok)
        .filter_map(Result::ok)
        .filter(|t| !t.trim().is_empty())
        .count()
}
