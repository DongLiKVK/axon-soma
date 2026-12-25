use std::fmt;
use std::time::Duration;

use http::header::{AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue};
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::timeout;
use url::Url;

use crate::SomaError;

/// Default loopback endpoint of the `axon-rs` native compute pool daemon.
pub const DEFAULT_AXON_ENGINE_URL: &str = "http://127.0.0.1:4771";

/// Default request timeout for `axon-rs` engine RPC calls (ms).
pub const DEFAULT_AXON_ENGINE_TIMEOUT_MS: u64 = 30_000;

/// Loopback-only connection configuration for the `axon-rs` compute engine daemon.
#[derive(Clone, PartialEq, Eq)]
pub struct AxonEngineConfig {
    pub base_url: String,
    pub mcp_token: Option<String>,
    pub timeout_ms: u64,
}

impl Default for AxonEngineConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_AXON_ENGINE_URL.to_string(),
            mcp_token: None,
            timeout_ms: DEFAULT_AXON_ENGINE_TIMEOUT_MS,
        }
    }
}

impl fmt::Debug for AxonEngineConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token_repr = if self.mcp_token.is_some() {
            Some("[REDACTED]")
        } else {
            None
        };
        f.debug_struct("AxonEngineConfig")
            .field("base_url", &self.base_url)
            .field("mcp_token", &token_repr)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl AxonEngineConfig {
    /// Validates that `base_url` uses `http` over a loopback host and `timeout_ms > 0`.
    pub fn validate(&self) -> Result<Url, SomaError> {
        if self.timeout_ms == 0 {
            return Err(SomaError::InvalidRequest(
                "axon engine timeout_ms must be greater than zero".to_string(),
            ));
        }
        let parsed = Url::parse(self.base_url.trim()).map_err(|err| {
            SomaError::InvalidRequest(format!("invalid axon engine base_url: {err}"))
        })?;
        if parsed.scheme() != "http" {
            return Err(SomaError::InvalidRequest(format!(
                "unsupported axon engine scheme '{}'; loopback http is required",
                parsed.scheme()
            )));
        }
        match parsed.host_str() {
            Some("127.0.0.1" | "::1" | "[::1]" | "localhost") => Ok(parsed),
            Some(host) => Err(SomaError::NonLoopbackBindForbidden(host.to_string())),
            None => Err(SomaError::InvalidRequest(
                "axon engine base_url missing host".to_string(),
            )),
        }
    }
}

/// Response from `GET /health` on `axon-rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonEngineHealth {
    pub ok: bool,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub pid: u64,
    #[serde(default)]
    pub writer_enabled: bool,
}

/// Response from `GET /api/status` on `axon-rs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonEngineStatus {
    pub ok: bool,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub pid: u64,
    #[serde(default)]
    pub writer_enabled: bool,
    #[serde(default)]
    pub active_jobs: usize,
    #[serde(default)]
    pub running_jobs: usize,
    #[serde(default)]
    pub queued_jobs: usize,
    #[serde(default)]
    pub active_missions: usize,
    #[serde(default)]
    pub free_readonly_idle: usize,
    #[serde(default)]
    pub free_writer_idle: usize,
    #[serde(default)]
    pub healthy_free_writer_idle: usize,
    #[serde(default)]
    pub pool: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmWorkerState {
    Running,
    Queued,
    Completed,
    NeedsHuman,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmSlotProjection {
    pub slot_id: String,
    pub tier: String,
    pub busy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_job_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmWorkerProjection {
    pub job_id: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
    pub state: SwarmWorkerState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owned_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmProjection {
    pub online: bool,
    pub captured_at_ms: u64,
    pub effective_writer_concurrency: usize,
    pub effective_global_concurrency: usize,
    pub running_jobs: usize,
    pub queued_jobs: usize,
    pub free_writer_idle: usize,
    pub free_readonly_idle: usize,
    pub needs_human_count: usize,
    pub stopped_count: usize,
    #[serde(default)]
    pub slots: Vec<SwarmSlotProjection>,
    #[serde(default)]
    pub workers: Vec<SwarmWorkerProjection>,
}

/// Human intervention takes precedence over cancellation and generic failure.
pub fn classify_swarm_worker_state(
    status: &str,
    block_reason: Option<&str>,
    error: Option<&str>,
) -> (SwarmWorkerState, Option<String>) {
    use SwarmWorkerState::*;

    let reason = [block_reason, error]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty());
    let state = status.trim().to_ascii_lowercase();
    let details = format!(
        "{} {}",
        block_reason.unwrap_or_default(),
        error.unwrap_or_default()
    )
    .to_ascii_lowercase();
    let contains = |text: &str, words: &[&str]| words.iter().any(|word| text.contains(word));
    let human_states = ["needs_human", "blocked", "awaiting_human", "approval"];
    let human_reasons = [
        "needs_human",
        "blocked",
        "approval",
        "conflict",
        "permission",
        "paid_tier",
        "manual",
    ];
    if contains(&state, &human_states) || contains(&details, &human_reasons) {
        return (NeedsHuman, Some(reason.unwrap_or(status.trim()).to_owned()));
    }
    let stops = [
        "stopped",
        "cancelled",
        "canceled",
        "aborted",
        "terminated",
        "paused",
        "killed",
    ];
    if contains(&state, &stops)
        || contains(&details, &["cancel", "user stop", "user_stop", "user-stop"])
        || (details.contains("user") && contains(&details, &stops))
    {
        return (Stopped, reason.map(str::to_owned));
    }
    match state.as_str() {
        "running" | "active" | "in_progress" => (Running, None),
        "queued" | "pending" => (Queued, None),
        "completed" | "succeeded" | "done" => (Completed, None),
        _ => (Failed, reason.map(str::to_owned)),
    }
}

fn swarm_text<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value[*key].as_str().filter(|s| !s.is_empty()))
}

fn swarm_job_id(job: &Value) -> Option<&str> {
    swarm_text(job, &["jobId", "job_id", "id"])
}

fn swarm_diff_summary(job: &Value) -> Option<String> {
    let tree = &job["worktree"];
    let brief = &tree["diffBrief"];
    if brief.is_object() {
        let added = brief["totalAdded"].as_u64().unwrap_or_default();
        let removed = brief["totalRemoved"].as_u64().unwrap_or_default();
        let files = brief["files"].as_array().map_or(0, Vec::len);
        return Some(format!("+{added} -{removed} ({files} files)"));
    }
    tree["changedFiles"]
        .as_array()
        .map(|files| format!("{} files", files.len()))
        .or_else(|| swarm_text(job, &["diffSummary", "diff_summary"]).map(str::to_owned))
}

fn project_worker(job: &Value, id: &str, active: bool) -> SwarmWorkerProjection {
    let status =
        swarm_text(job, &["status", "state"]).unwrap_or(if active { "running" } else { "" });
    let (state, block_reason) = classify_swarm_worker_state(
        status,
        swarm_text(job, &["blockReason", "block_reason", "reason"]),
        job["error"].as_str(),
    );
    let owned_files = job["ownedFiles"]
        .as_array()
        .or_else(|| job["owned_files"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    SwarmWorkerProjection {
        job_id: id.to_owned(),
        role: job["role"].as_str().unwrap_or("unknown").to_owned(),
        slot_id: swarm_text(job, &["slotId", "slot_id"]).map(str::to_owned),
        state,
        block_reason,
        worktree_path: job["worktree"]["worktreePath"]
            .as_str()
            .or_else(|| swarm_text(job, &["worktreePath", "worktree_path"]))
            .map(str::to_owned),
        owned_files,
        diff_summary: swarm_diff_summary(job),
        elapsed_ms: job["elapsedMs"]
            .as_u64()
            .or_else(|| job["elapsed_ms"].as_u64()),
    }
}

/// Combine pool capacity and occupancy with the more detailed job records.
pub fn project_swarm_state(
    status: &AxonEngineStatus,
    jobs_payload: &Value,
    captured_at_ms: u64,
) -> SwarmProjection {
    let pool = &status.pool;
    let metric = |key: &str, fallback| {
        pool["summary"][key]
            .as_u64()
            .or_else(|| pool[key].as_u64())
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(fallback)
    };
    let active = &pool["activeJobs"];
    let occupied: std::collections::HashMap<_, _> = active
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|job| Some((swarm_text(job, &["slotId", "slot_id"])?, swarm_job_id(job)?)))
        .collect();
    let ready = &pool["readySlots"];
    let mut slots = Vec::new();
    let mut seen_slots = std::collections::HashSet::new();
    for (tier, list) in [
        ("free_writer", &ready["writer"]),
        ("free_readonly", &ready["readonly"]),
        ("paid", &ready["paid"]),
        ("degraded", &pool["degradedSlots"]),
    ] {
        for slot in list.as_array().into_iter().flatten() {
            let id = slot
                .as_str()
                .or_else(|| swarm_text(slot, &["slotId", "slot_id", "id"]));
            let Some(id) = id else { continue };
            let active_job_id = occupied.get(id).copied().map(str::to_owned);
            seen_slots.insert(id.to_owned());
            slots.push(SwarmSlotProjection {
                slot_id: id.to_owned(),
                tier: tier.to_owned(),
                busy: active_job_id.is_some(),
                active_job_id,
            });
        }
    }
    if slots.is_empty() {
        for acct in pool["cliAccounts"].as_array().into_iter().flatten() {
            let Some(account) = acct["account"].as_str() else {
                continue;
            };
            let id = format!("cli:{account}");
            if seen_slots.insert(id.clone()) {
                let in_flight = acct["inFlight"].as_u64().unwrap_or(0);
                let tier = if acct["writerCapable"].as_bool() == Some(true) {
                    "free_writer"
                } else {
                    "free_readonly"
                };
                slots.push(SwarmSlotProjection {
                    slot_id: id,
                    tier: tier.to_owned(),
                    busy: in_flight > 0,
                    active_job_id: None,
                });
            }
        }
        for ranked in pool["onlineRouting"]["ranked"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let Some(id) = ranked["slotId"].as_str() else {
                continue;
            };
            if seen_slots.insert(id.to_owned()) {
                let tier = if ranked["action"].as_str() == Some("demoted") {
                    "degraded"
                } else {
                    ranked["costTier"].as_str().unwrap_or("free_pool")
                };
                let active_job_id = occupied.get(id).copied().map(str::to_owned);
                slots.push(SwarmSlotProjection {
                    slot_id: id.to_owned(),
                    tier: tier.to_owned(),
                    busy: active_job_id.is_some(),
                    active_job_id,
                });
            }
        }
    }

    let mut seen = std::collections::HashSet::new();
    let mut workers = Vec::new();
    for (list, is_active) in [
        (jobs_payload, false),
        (&jobs_payload["active"], true),
        (&jobs_payload["recent"], false),
        (&jobs_payload["jobs"], false),
        (active, true),
    ] {
        for job in list.as_array().into_iter().flatten() {
            let Some(id) = swarm_job_id(job) else {
                continue;
            };
            if seen.insert(id) {
                workers.push(project_worker(job, id, is_active));
            }
        }
    }
    let count = |state| {
        workers
            .iter()
            .filter(|worker| worker.state == state)
            .count()
    };
    SwarmProjection {
        online: status.ok,
        captured_at_ms,
        effective_writer_concurrency: metric(
            "effectiveWriterConcurrency",
            pool["maxWriterConcurrency"]
                .as_u64()
                .or_else(|| pool["maxGlobalConcurrency"].as_u64().map(|g| g / 2))
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(status.free_writer_idle),
        ),
        effective_global_concurrency: metric(
            "effectiveGlobalConcurrency",
            pool["maxGlobalConcurrency"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
        ),
        running_jobs: metric("runningJobs", status.running_jobs),
        queued_jobs: metric("queuedJobs", status.queued_jobs),
        free_writer_idle: metric("freeWriterIdle", status.free_writer_idle),
        free_readonly_idle: metric("freeReadonlyIdle", status.free_readonly_idle),
        needs_human_count: count(SwarmWorkerState::NeedsHuman),
        stopped_count: count(SwarmWorkerState::Stopped),
        slots,
        workers,
    }
}

fn default_role() -> String {
    "readonly".to_string()
}

fn default_max_cost_tier() -> String {
    "free_pool".to_string()
}

fn default_true() -> bool {
    true
}

/// Stage-2 mission lifecycle action supported by the `axon-rs` daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxonMissionAction {
    Run,
    Steer,
    Pause,
    Resume,
    Rework,
    Undo,
    Cancel,
}

/// Steering mode applied when updating an active Stage-2 mission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxonSteerMode {
    Amend,
    Restart,
}

/// Optional compute-pool racing, hedging, and verification hints for Stage-2 dispatches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonPoolRaceHints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub race: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hedge_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_symbols: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<String>,
}

/// Strongly typed Stage-2 mission control request for `POST /api/mission`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonMissionRequest {
    pub action: AxonMissionAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steer_mode: Option<AxonSteerMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_hints: Option<AxonPoolRaceHints>,
}

impl AxonMissionRequest {
    /// Validates required fields for the requested [`AxonMissionAction`].
    pub fn validate(&self) -> Result<(), SomaError> {
        let non_empty = |opt: &Option<String>| opt.as_deref().is_some_and(|s| !s.trim().is_empty());
        match self.action {
            AxonMissionAction::Run => {
                if !non_empty(&self.goal) {
                    return Err(SomaError::InvalidRequest(
                        "mission action 'run' requires a non-empty goal".to_string(),
                    ));
                }
            }
            AxonMissionAction::Steer => {
                if !non_empty(&self.mission_id) {
                    return Err(SomaError::InvalidRequest(
                        "mission action 'steer' requires a non-empty mission_id".to_string(),
                    ));
                }
                if !non_empty(&self.instruction) {
                    return Err(SomaError::InvalidRequest(
                        "mission action 'steer' requires a non-empty instruction".to_string(),
                    ));
                }
            }
            AxonMissionAction::Pause
            | AxonMissionAction::Resume
            | AxonMissionAction::Rework
            | AxonMissionAction::Undo
            | AxonMissionAction::Cancel => {
                if !non_empty(&self.mission_id) {
                    return Err(SomaError::InvalidRequest(format!(
                        "mission action '{:?}' requires a non-empty mission_id",
                        self.action
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Parameters forwarded to `axon_dispatch` over `POST /mcp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxonDispatchParams {
    pub prompt: String,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default = "default_max_cost_tier")]
    pub max_cost_tier: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_key: Option<String>,
    #[serde(default)]
    pub owned_files: Vec<String>,
    #[serde(default = "default_true")]
    pub async_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_worktree: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub race: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hedge_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_symbols: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<String>,
}

impl Default for AxonDispatchParams {
    fn default() -> Self {
        Self {
            prompt: String::new(),
            role: default_role(),
            max_cost_tier: default_max_cost_tier(),
            workspace_key: None,
            owned_files: Vec::new(),
            async_mode: true,
            isolation: None,
            keep_worktree: None,
            race: None,
            hedge_after_ms: None,
            context_symbols: Vec::new(),
            verify_command: None,
        }
    }
}

/// Pure-Rust HTTP/1.1 + MCP client connecting `soma-core` directly to `axon-rs` (4771).
#[derive(Debug, Clone)]
pub struct AxonEngineClient {
    config: AxonEngineConfig,
    base_url: Url,
}

impl AxonEngineClient {
    /// Fetch a snapshot, retaining pool data if the job listing is unavailable.
    pub async fn swarm_projection(&self) -> Result<SwarmProjection, SomaError> {
        let status = self.status().await?;
        let jobs = self
            .list_jobs()
            .await
            .unwrap_or_else(|_| serde_json::json!([]));
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Ok(project_swarm_state(&status, &jobs, now_ms))
    }
    /// Validates `config` and constructs a loopback engine client.
    pub fn new(config: AxonEngineConfig) -> Result<Self, SomaError> {
        let base_url = config.validate()?;
        Ok(Self { config, base_url })
    }

    /// Returns the validated [`AxonEngineConfig`].
    #[must_use]
    pub fn config(&self) -> &AxonEngineConfig {
        &self.config
    }

    /// Calls `GET /health`.
    pub async fn health(&self) -> Result<AxonEngineHealth, SomaError> {
        let (status, bytes) = self.http_request(Method::GET, "/health", None).await?;
        decode_json_response(status, &bytes, "axon-rs /health")
    }

    /// Calls `GET /api/status`.
    pub async fn status(&self) -> Result<AxonEngineStatus, SomaError> {
        let (status, bytes) = self.http_request(Method::GET, "/api/status", None).await?;
        decode_json_response(status, &bytes, "axon-rs /api/status")
    }

    /// Calls `GET /api/jobs`.
    pub async fn list_jobs(&self) -> Result<serde_json::Value, SomaError> {
        let (status, bytes) = self.http_request(Method::GET, "/api/jobs", None).await?;
        decode_json_response(status, &bytes, "axon-rs /api/jobs")
    }

    /// Invokes an MCP tool via `POST /mcp` JSON-RPC 2.0 `tools/call`.
    pub async fn call_mcp_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, SomaError> {
        let rpc_req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool_name,
                "arguments": arguments,
            }
        });
        let body = serde_json::to_vec(&rpc_req)
            .map_err(|err| SomaError::Serialization(err.to_string()))?;
        let (status, bytes) = self.http_request(Method::POST, "/mcp", Some(body)).await?;
        let rpc: serde_json::Value = decode_json_response(status, &bytes, "axon-rs /mcp")?;

        if let Some(err) = rpc.get("error") {
            let msg = err
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown JSON-RPC error");
            return Err(SomaError::Io(format!("axon-rs MCP error: {msg}")));
        }
        let result = rpc
            .get("result")
            .ok_or_else(|| SomaError::Serialization("axon-rs /mcp missing result".to_string()))?;
        if result.get("isError").and_then(serde_json::Value::as_bool) == Some(true) {
            let detail = extract_content_text(result).unwrap_or_else(|| result.to_string());
            return Err(SomaError::InvalidRequest(format!(
                "axon-rs tool '{tool_name}' failed: {detail}"
            )));
        }
        if let Some(structured) = result.get("structuredContent") {
            return Ok(structured.clone());
        }
        if let Some(text) = extract_content_text(result) {
            return serde_json::from_str(&text).or(Ok(serde_json::Value::String(text)));
        }
        Ok(result.clone())
    }

    /// Dispatches a task to `axon-rs` via `axon_dispatch` (defaults to `free_pool`).
    pub async fn dispatch(
        &self,
        params: AxonDispatchParams,
    ) -> Result<serde_json::Value, SomaError> {
        if params.prompt.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "dispatch prompt must not be empty".to_string(),
            ));
        }
        let is_writer = params.role == "writer";
        if is_writer {
            if params.owned_files.is_empty() || params.owned_files.len() > 32 {
                return Err(SomaError::InvalidRequest(
                    "writer dispatch requires 1..=32 owned_files".to_string(),
                ));
            }
            if params.owned_files.iter().any(|path| path.trim().is_empty()) {
                return Err(SomaError::InvalidRequest(
                    "writer dispatch owned_files must not contain blank entries".to_string(),
                ));
            }
        }
        let mut args = serde_json::json!({
            "prompt": params.prompt,
            "role": params.role,
            "maxCostTier": params.max_cost_tier,
            "async": params.async_mode,
        });
        if let Some(ws) = params.workspace_key {
            args["workspaceKey"] = serde_json::Value::String(ws);
        }
        if !params.owned_files.is_empty() {
            args["ownedFiles"] = serde_json::json!(params.owned_files);
        }
        if is_writer {
            args["isolation"] = serde_json::json!("worktree");
            args["keepWorktree"] = serde_json::json!(true);
        } else {
            if let Some(isolation) = params.isolation {
                args["isolation"] = serde_json::Value::String(isolation);
            }
            if let Some(keep_worktree) = params.keep_worktree {
                args["keepWorktree"] = serde_json::Value::Bool(keep_worktree);
            }
        }
        if let Some(race) = params.race {
            args["race"] = serde_json::json!(race);
        }
        if let Some(hedge_after_ms) = params.hedge_after_ms {
            args["hedgeAfterMs"] = serde_json::json!(hedge_after_ms);
        }
        if !params.context_symbols.is_empty() {
            args["contextSymbols"] = serde_json::json!(params.context_symbols);
        }
        if let Some(verify_command) = params.verify_command.filter(|s| !s.trim().is_empty()) {
            args["verifyCommand"] = serde_json::Value::String(verify_command);
        }
        self.call_mcp_tool("axon_dispatch", args).await
    }

    /// Queries a single job receipt via `axon_job_status`.
    pub async fn job_status(&self, job_id: &str) -> Result<serde_json::Value, SomaError> {
        if job_id.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "job_id must not be empty".to_string(),
            ));
        }
        self.call_mcp_tool("axon_job_status", serde_json::json!({ "jobId": job_id }))
            .await
    }

    /// Waits for tracked jobs via `axon_wait`.
    pub async fn wait_jobs(
        &self,
        job_ids: &[String],
        mode: &str,
        timeout_ms: u64,
    ) -> Result<serde_json::Value, SomaError> {
        self.call_mcp_tool(
            "axon_wait",
            serde_json::json!({
                "jobIds": job_ids,
                "mode": mode,
                "timeoutMs": timeout_ms,
            }),
        )
        .await
    }

    /// Submits an end-to-end mission via `axon_mission`.
    pub async fn dispatch_mission(
        &self,
        goal: &str,
        workspace_key: &str,
        max_cost_tier: &str,
    ) -> Result<serde_json::Value, SomaError> {
        self.call_mcp_tool(
            "axon_mission",
            serde_json::json!({
                "goal": goal,
                "workspaceKey": workspace_key,
                "maxCostTier": max_cost_tier,
            }),
        )
        .await
    }

    /// Sends a strongly typed Stage-2 mission control request to `POST /api/mission`.
    pub async fn mission(
        &self,
        req: &AxonMissionRequest,
    ) -> Result<serde_json::Value, SomaError> {
        req.validate()?;
        let body = serde_json::to_vec(req)
            .map_err(|err| SomaError::Serialization(err.to_string()))?;
        let (status, bytes) = self
            .http_request(Method::POST, "/api/mission", Some(body))
            .await?;
        decode_json_response(status, &bytes, "axon-rs /api/mission")
    }

    /// Watches a Stage-2 mission snapshot via `GET /api/mission/{mission_id}`.
    pub async fn mission_watch(&self, mission_id: &str) -> Result<serde_json::Value, SomaError> {
        let trimmed = mission_id.trim();
        if trimmed.is_empty() {
            return Err(SomaError::InvalidRequest(
                "mission_id must not be empty".to_string(),
            ));
        }
        if trimmed.contains(['/', '\\', '?', '#', '\0']) || trimmed.contains("..") {
            return Err(SomaError::InvalidRequest(
                "mission_id contains invalid path characters".to_string(),
            ));
        }
        let path = format!("/api/mission/{trimmed}");
        let (status, bytes) = self.http_request(Method::GET, &path, None).await?;
        decode_json_response(status, &bytes, "axon-rs /api/mission/{id}")
    }

    async fn http_request(
        &self,
        method: Method,
        path: &str,
        json_body: Option<Vec<u8>>,
    ) -> Result<(StatusCode, Bytes), SomaError> {
        let host = self
            .base_url
            .host_str()
            .ok_or_else(|| SomaError::InvalidRequest("missing engine host".to_string()))?
            .to_string();
        let port = self.base_url.port_or_known_default().unwrap_or(4771);
        let connect_host = host.trim_matches(['[', ']']).to_string();
        let host_header = format!("{host}:{port}");
        let deadline = Duration::from_millis(self.config.timeout_ms);

        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, host_header);
        if json_body.is_some() {
            builder = builder.header(CONTENT_TYPE, "application/json");
        }
        if let Some(tok) = self.config.mcp_token.as_deref() {
            let trimmed = tok.trim();
            if !trimmed.is_empty() {
                let value = HeaderValue::from_str(&format!("Bearer {trimmed}")).map_err(|err| {
                    SomaError::InvalidRequest(format!("invalid engine auth header: {err}"))
                })?;
                builder = builder.header(AUTHORIZATION, value);
            }
        }
        let payload = json_body.map(Bytes::from).unwrap_or_default();
        let request = builder
            .body(Full::new(payload))
            .map_err(|err| SomaError::Io(format!("failed to build engine request: {err}")))?;

        timeout(deadline, async move {
            let tcp = TcpStream::connect((connect_host.as_str(), port))
                .await
                .map_err(|err| {
                    SomaError::Io(format!(
                        "failed connecting to axon-rs engine at {connect_host}:{port}: {err}"
                    ))
                })?;
            let (mut sender, conn) = http1::handshake(TokioIo::new(tcp))
                .await
                .map_err(|err| SomaError::Io(format!("engine HTTP/1.1 handshake failed: {err}")))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            let resp = sender
                .send_request(request)
                .await
                .map_err(|err| SomaError::Io(format!("engine HTTP/1.1 request failed: {err}")))?;
            let status = resp.status();
            let body = resp
                .into_body()
                .collect()
                .await
                .map_err(|err| SomaError::Io(format!("failed reading engine response: {err}")))?
                .to_bytes();
            Ok((status, body))
        })
        .await
        .map_err(|_| {
            SomaError::Io(format!(
                "axon-rs engine request timed out after {}ms",
                self.config.timeout_ms
            ))
        })?
    }
}

fn decode_json_response<T: serde::de::DeserializeOwned>(
    status: StatusCode,
    bytes: &[u8],
    label: &str,
) -> Result<T, SomaError> {
    if !status.is_success() {
        let body = String::from_utf8_lossy(bytes);
        return Err(SomaError::Io(format!(
            "{label} returned HTTP {}: {body}",
            status.as_u16()
        )));
    }
    serde_json::from_slice(bytes)
        .map_err(|err| SomaError::Serialization(format!("failed decoding {label} response: {err}")))
}

fn extract_content_text(result: &serde_json::Value) -> Option<String> {
    result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn human_intervention_is_distinct_from_stopping() {
        use SwarmWorkerState::*;
        for reason in [
            "Merge Conflict",
            "approval required",
            "paid_tier",
            "blocked",
        ] {
            assert_eq!(
                classify_swarm_worker_state("failed", None, Some(reason)),
                (NeedsHuman, Some(reason.to_owned()))
            );
        }
        for status in ["Cancelled", "stopped", "aborted", "killed"] {
            assert_eq!(
                classify_swarm_worker_state(status, None, None),
                (Stopped, None)
            );
        }
        assert_eq!(
            classify_swarm_worker_state("error", Some("stopped by user"), None).0,
            Stopped
        );
        assert_eq!(
            classify_swarm_worker_state("blocked", None, None).0,
            NeedsHuman
        );
        assert_eq!(classify_swarm_worker_state("timeout", None, None).0, Failed);
    }

    #[test]
    fn swarm_snapshot_combines_status_and_jobs_by_id() {
        let status: AxonEngineStatus = serde_json::from_value(json!({
            "ok": true, "port": 4771, "queuedJobs": 1, "freeReadonlyIdle": 1,
            "pool": {
                "summary": {"effectiveWriterConcurrency": 2, "effectiveGlobalConcurrency": 4,
                            "runningJobs": 2, "freeWriterIdle": 1},
                "readySlots": {"writer": ["w1", "w2"], "readonly": [{"slotId": "r1"}], "paid": ["p1"]},
                "degradedSlots": [{"id": "d1"}],
                "activeJobs": [{"jobId": "a", "slotId": "w1"}, {"jobId": "b", "slotId": "p1"}]
            }
        }))
        .unwrap();
        let jobs = json!({
            "active": [{"jobId": "a", "role": "writer", "slotId": "w1", "status": "running",
                        "ownedFiles": ["src/lib.rs"], "elapsedMs": 345,
                        "worktree": {"worktreePath": "/tmp/a", "diffBrief": {
                            "totalAdded": 7, "totalRemoved": 2, "files": ["src/lib.rs"]}}}],
            "recent": [{"job_id": "c", "state": "failed", "error": "merge conflict"},
                       {"id": "d", "status": "canceled"}],
            "jobs": [{"id": "e", "status": "pending"}, {"id": "d", "status": "canceled"}]
        });
        let view = project_swarm_state(&status, &jobs, 42);
        assert!(view.online);
        assert_eq!(view.captured_at_ms, 42);
        assert_eq!(view.effective_writer_concurrency, 2);
        assert_eq!(view.effective_global_concurrency, 4);
        assert_eq!((view.running_jobs, view.queued_jobs), (2, 1));
        assert_eq!((view.free_writer_idle, view.free_readonly_idle), (1, 1));
        assert_eq!((view.needs_human_count, view.stopped_count), (1, 1));
        assert_eq!(view.slots.len(), 5);
        assert!(view.slots[0].busy);
        assert_eq!(view.slots[0].active_job_id.as_deref(), Some("a"));
        assert!(!view.slots[1].busy);
        assert_eq!(view.slots[4].tier, "degraded");
        assert_eq!(view.workers.len(), 5);
        let writer = &view.workers[0];
        assert_eq!(writer.worktree_path.as_deref(), Some("/tmp/a"));
        assert_eq!(writer.owned_files, ["src/lib.rs"]);
        assert_eq!(writer.diff_summary.as_deref(), Some("+7 -2 (1 files)"));
        assert_eq!(writer.elapsed_ms, Some(345));
        assert_eq!(view.workers[4].state, SwarmWorkerState::Running);
        let fallback = project_swarm_state(&status, &json!([]), 43);
        assert_eq!(fallback.workers.len(), 2);
    }

    #[test]
    fn stage2_mission_dtos_serde_and_validation() {
        let req = AxonMissionRequest {
            action: AxonMissionAction::Run,
            mission_id: None,
            goal: Some("ship harness v3".to_string()),
            instruction: None,
            steer_mode: Some(AxonSteerMode::Amend),
            workspace_key: Some("d:/repo".to_string()),
            max_cost_tier: Some("free_pool".to_string()),
            pool_hints: Some(AxonPoolRaceHints {
                race: Some(2),
                hedge_after_ms: Some(90_000),
                context_symbols: vec!["SessionBridge".to_string()],
                verify_command: Some("cargo test".to_string()),
            }),
        };
        req.validate().expect("valid run mission");
        let serialized = serde_json::to_string(&req).expect("serialize");
        let decoded: AxonMissionRequest = serde_json::from_str(&serialized).expect("deserialize");
        assert_eq!(decoded, req);

        // Missing goal on Run rejected.
        let bad_run = AxonMissionRequest {
            action: AxonMissionAction::Run,
            mission_id: None,
            goal: Some("  ".to_string()),
            instruction: None,
            steer_mode: None,
            workspace_key: None,
            max_cost_tier: None,
            pool_hints: None,
        };
        assert!(bad_run.validate().is_err());

        // Steer requires both mission_id and instruction.
        let bad_steer = AxonMissionRequest {
            action: AxonMissionAction::Steer,
            mission_id: Some("m-1".to_string()),
            goal: None,
            instruction: None,
            steer_mode: Some(AxonSteerMode::Restart),
            workspace_key: None,
            max_cost_tier: None,
            pool_hints: None,
        };
        assert!(bad_steer.validate().is_err());

        // Dispatch params omit empty optional Stage-2 hints.
        let minimal = AxonDispatchParams {
            prompt: "hi".to_string(),
            ..AxonDispatchParams::default()
        };
        let min_json = serde_json::to_value(&minimal).expect("min json");
        assert!(min_json.get("race").is_none());
        assert!(min_json.get("hedge_after_ms").is_none());
        assert!(min_json.get("context_symbols").is_none());
        assert!(min_json.get("verify_command").is_none());
    }

    #[tokio::test]
    async fn stage2_mission_and_dispatch_hints_loopback_mock() {
        use http::Response;
        use http_body_util::Full;
        use hyper::server::conn::http1;
        use hyper::service::service_fn;
        use std::convert::Infallible;
        use std::sync::{Arc, Mutex};
        use tokio::net::TcpListener;

        let captured: Arc<Mutex<Vec<(String, String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_srv = Arc::clone(&captured);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let task = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let cap = Arc::clone(&captured_srv);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req: Request<hyper::body::Incoming>| {
                        let cap = Arc::clone(&cap);
                        async move {
                            let method = req.method().to_string();
                            let path = req.uri().path().to_string();
                            let body = req
                                .into_body()
                                .collect()
                                .await
                                .expect("body")
                                .to_bytes();
                            let json_body: Value =
                                serde_json::from_slice(&body).unwrap_or(Value::Null);
                            cap.lock().expect("lock").push((method, path.clone(), json_body));
                            let resp = if path == "/mcp" {
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 1,
                                    "result": { "structuredContent": { "ok": true, "jobId": "job_stage2" } }
                                })
                            } else {
                                json!({ "ok": true, "missionId": "m-42", "state": "running" })
                            };
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(serde_json::to_vec(&resp).unwrap())))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        });

        let client = AxonEngineClient::new(AxonEngineConfig {
            base_url: format!("http://{addr}"),
            mcp_token: None,
            timeout_ms: 5_000,
        })
        .expect("client");

        let m_res = client
            .mission(&AxonMissionRequest {
                action: AxonMissionAction::Run,
                mission_id: None,
                goal: Some("verify seam".to_string()),
                instruction: None,
                steer_mode: None,
                workspace_key: Some("d:/repo".to_string()),
                max_cost_tier: Some("free_pool".to_string()),
                pool_hints: Some(AxonPoolRaceHints {
                    race: Some(2),
                    hedge_after_ms: Some(45_000),
                    context_symbols: vec!["BridgeEvent".to_string()],
                    verify_command: Some("cargo test".to_string()),
                }),
            })
            .await
            .expect("mission");
        assert_eq!(m_res["missionId"], "m-42");

        let w_res = client.mission_watch("m-42").await.expect("watch");
        assert_eq!(w_res["state"], "running");

        let d_res = client
            .dispatch(AxonDispatchParams {
                prompt: "check".to_string(),
                race: Some(2),
                hedge_after_ms: Some(90_000),
                context_symbols: vec!["Foo".to_string()],
                verify_command: Some("cargo check".to_string()),
                ..AxonDispatchParams::default()
            })
            .await
            .expect("dispatch");
        assert_eq!(d_res["jobId"], "job_stage2");

        let log = captured.lock().expect("log");
        assert_eq!(log.len(), 3);
        assert!(log.iter().any(|(m, p, b)| m == "POST"
            && p == "/api/mission"
            && b["action"] == "run"
            && b["poolHints"]["race"] == 2));
        assert!(log.iter().any(|(m, p, _)| m == "GET" && p == "/api/mission/m-42"));
        assert!(log.iter().any(|(m, p, b)| m == "POST"
            && p == "/mcp"
            && b["params"]["arguments"]["race"] == 2
            && b["params"]["arguments"]["hedgeAfterMs"] == 90_000));

        task.abort();
    }
}
