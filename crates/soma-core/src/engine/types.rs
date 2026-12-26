use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::SomaError;
use crate::engine::{
    BrakeReason, SwarmWorkerProjection, SwarmWorkerState, project_worker, swarm_job_id, swarm_text,
};

/// Default loopback endpoint of the `axon-rs` native compute pool daemon.
pub const DEFAULT_AXON_ENGINE_URL: &str = "http://127.0.0.1:4771";

/// Default request timeout for `axon-rs` engine RPC calls (ms).
pub const DEFAULT_AXON_ENGINE_TIMEOUT_MS: u64 = 30_000;

/// Free compute pool cost tier identifier (enforced by default across Stage-2).
pub const FREE_POOL_COST_TIER: &str = "free_pool";

/// Returns `true` when `tier` targets the zero-cost `free_pool` tier.
#[must_use]
pub fn is_free_pool_tier(tier: &str) -> bool {
    tier.trim() == FREE_POOL_COST_TIER
}

/// Validates an engine identifier used in URL paths (blocks traversal and delimiters).
pub(crate) fn validate_safe_engine_id(id: &str, label: &str) -> Result<String, SomaError> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Err(SomaError::InvalidRequest(format!(
            "{label} must not be empty"
        )));
    }
    if trimmed.contains(['/', '\\', '?', '#', '\0']) || trimmed.contains("..") {
        return Err(SomaError::InvalidRequest(format!(
            "{label} contains invalid path characters"
        )));
    }
    Ok(trimmed.to_string())
}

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
    /// Validates that `base_url` uses `http` over a strict loopback host with no credentials,
    /// query, or fragment, and that `timeout_ms > 0`.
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
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(SomaError::InvalidRequest(
                "axon engine base_url must not contain embedded credentials".to_string(),
            ));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(SomaError::InvalidRequest(
                "axon engine base_url must not contain query or fragment components".to_string(),
            ));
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

/// Response from `GET /api/status` or `GET /v1/status` on `axon-rs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "AxonEngineStatusWire")]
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AxonEngineStatusWire {
    ok: bool,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    port: u16,
    #[serde(default)]
    pid: u64,
    #[serde(default)]
    writer_enabled: bool,
    #[serde(default)]
    active_jobs: usize,
    #[serde(default)]
    running_jobs: usize,
    #[serde(default)]
    queued_jobs: usize,
    #[serde(default)]
    active_missions: usize,
    #[serde(default)]
    free_readonly_idle: usize,
    #[serde(default)]
    free_writer_idle: usize,
    #[serde(default)]
    healthy_free_writer_idle: usize,
    #[serde(default)]
    pool: serde_json::Value,
    #[serde(default, alias = "slot_profiles")]
    slot_profiles: Option<Value>,
    #[serde(default, alias = "degraded_slots")]
    degraded_slots: Option<Value>,
    #[serde(default, alias = "ready_slots")]
    ready_slots: Option<Value>,
}

impl From<AxonEngineStatusWire> for AxonEngineStatus {
    fn from(wire: AxonEngineStatusWire) -> Self {
        let mut pool = wire.pool;
        let has_extra = wire.slot_profiles.is_some()
            || wire.degraded_slots.is_some()
            || wire.ready_slots.is_some();
        if has_extra {
            if !pool.is_object() {
                pool = serde_json::json!({});
            }
            if let Some(obj) = pool.as_object_mut() {
                if let Some(val) = wire.slot_profiles {
                    obj.entry("slotProfiles".to_string()).or_insert(val);
                }
                if let Some(val) = wire.degraded_slots {
                    obj.entry("degradedSlots".to_string()).or_insert(val);
                }
                if let Some(val) = wire.ready_slots {
                    obj.entry("readySlots".to_string()).or_insert(val);
                }
            }
        }
        Self {
            ok: wire.ok,
            mode: wire.mode,
            port: wire.port,
            pid: wire.pid,
            writer_enabled: wire.writer_enabled,
            active_jobs: wire.active_jobs,
            running_jobs: wire.running_jobs,
            queued_jobs: wire.queued_jobs,
            active_missions: wire.active_missions,
            free_readonly_idle: wire.free_readonly_idle,
            free_writer_idle: wire.free_writer_idle,
            healthy_free_writer_idle: wire.healthy_free_writer_idle,
            pool,
        }
    }
}

/// Circuit breaker state reported for a compute-pool slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotCircuitState {
    Open,
    HalfOpen,
    Closed,
    Unknown,
}

impl SlotCircuitState {
    /// Parses a wire circuit state string into [`SlotCircuitState`].
    #[must_use]
    pub fn from_wire(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" | "tripped" => Self::Open,
            "half_open" | "half-open" | "halfopen" => Self::HalfOpen,
            "closed" | "healthy" | "ok" => Self::Closed,
            _ => Self::Unknown,
        }
    }

    /// Returns `true` when this circuit state marks the slot as degraded.
    #[must_use]
    pub const fn is_degraded(self) -> bool {
        !matches!(self, Self::Closed)
    }
}

/// Empirical slot health telemetry entry reported by `:4771` status payloads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlotHealthProfile {
    #[serde(alias = "slot_id", alias = "id")]
    pub slot_id: String,
    #[serde(default, alias = "task_profile")]
    pub task_profile: String,
    #[serde(default)]
    pub samples: u64,
    #[serde(default, alias = "success_rate")]
    pub success_rate: f64,
    #[serde(default, alias = "timeout_rate")]
    pub timeout_rate: f64,
    #[serde(default, alias = "p50_ms")]
    pub p50_ms: u64,
    #[serde(default, alias = "p95_ms")]
    pub p95_ms: u64,
}

/// Degraded slot entry parsed from `:4771` `degradedSlots`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DegradedSlotEntry {
    pub slot_id: String,
    pub state: SlotCircuitState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Scored candidate slot evaluated by [`crate::engine::select_healthy_slots`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScoredSlotCandidate {
    pub slot_id: String,
    pub role_tier: String,
    pub score: f64,
    pub degraded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub circuit_state: Option<SlotCircuitState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<SlotHealthProfile>,
    pub reason: String,
}

/// Explanation for excluding an unhealthy or degraded slot from routing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExcludedSlotRecommendation {
    pub slot_id: String,
    pub reason: String,
}

/// Deterministic health-aware routing decision for a compute-pool dispatch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlotHealthRoutingDecision {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_profile: Option<String>,
    #[serde(default)]
    pub healthy_slots: Vec<ScoredSlotCandidate>,
    #[serde(default)]
    pub exclude_slots: Vec<String>,
    #[serde(default)]
    pub exclusions: Vec<ExcludedSlotRecommendation>,
    pub all_degraded_fallback: bool,
    #[serde(default)]
    pub fallback_slots: Vec<ScoredSlotCandidate>,
    pub diagnostic: String,
}

/// Zero-cost local/LAN coprocessor slot selection for pre-summarization and search triage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalCoprocessorSelection {
    pub slot_id: String,
    pub is_lan_or_local: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p95_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub success_rate: Option<f64>,
    pub reason: String,
}

pub(crate) fn default_role() -> String {
    "readonly".to_string()
}

pub(crate) fn default_max_cost_tier() -> String {
    FREE_POOL_COST_TIER.to_string()
}

pub(crate) fn default_true() -> bool {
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

/// Validates Stage-2 racing/hedging hints and enforces the `free_pool` hard constraint.
pub fn validate_pool_race_hints(
    hints: &AxonPoolRaceHints,
    max_cost_tier: &str,
) -> Result<(), SomaError> {
    let tier = max_cost_tier.trim();
    if !is_free_pool_tier(tier) {
        return Err(SomaError::Budget(format!(
            "race/hedge hints are restricted to '{FREE_POOL_COST_TIER}'; refused tier '{tier}'"
        )));
    }
    if let Some(race) = hints.race
        && !(1..=3).contains(&race)
    {
        return Err(SomaError::InvalidRequest(format!(
            "pool race hint must be in 1..=3, got {race}"
        )));
    }
    if let Some(ms) = hints.hedge_after_ms
        && ms != 0
        && !(50..=300_000).contains(&ms)
    {
        return Err(SomaError::InvalidRequest(format!(
            "pool hedge_after_ms must be 0 (disabled) or in 50..=300000, got {ms}"
        )));
    }
    if hints.context_symbols.len() > 32 {
        return Err(SomaError::InvalidRequest(
            "pool context_symbols must contain at most 32 entries".to_string(),
        ));
    }
    if hints
        .context_symbols
        .iter()
        .any(|sym| sym.trim().is_empty())
    {
        return Err(SomaError::InvalidRequest(
            "pool context_symbols must not contain blank entries".to_string(),
        ));
    }
    Ok(())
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
    /// Validates required fields for the requested [`AxonMissionAction`] and pool hints.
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
                let id = self.mission_id.as_deref().unwrap_or("");
                validate_safe_engine_id(id, "mission_id")?;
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
                let id = self.mission_id.as_deref().unwrap_or("");
                validate_safe_engine_id(id, "mission_id")?;
            }
        }
        if let Some(hints) = &self.pool_hints {
            let tier = self
                .max_cost_tier
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(FREE_POOL_COST_TIER);
            let race_or_hedge =
                hints.race.is_some_and(|r| r > 1) || hints.hedge_after_ms.is_some_and(|ms| ms > 0);
            if race_or_hedge || is_free_pool_tier(tier) {
                validate_pool_race_hints(hints, tier)?;
            } else {
                // Still validate structural hint bounds even if race/hedge are off.
                validate_pool_race_hints(hints, FREE_POOL_COST_TIER)?;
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_slots: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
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
            exclude_slots: Vec::new(),
            slot_id: None,
        }
    }
}

/// Normalized lifecycle state of a Stage-2 `axon-rs` mission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxonMissionState {
    Queued,
    Running,
    Paused,
    NeedsAction,
    Completed,
    Cancelled,
    Failed,
    Unknown,
}

impl AxonMissionState {
    #[must_use]
    pub fn from_wire(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "queued" | "pending" => Self::Queued,
            "running" | "active" | "in_progress" | "steered" => Self::Running,
            "paused" => Self::Paused,
            "needs_action" | "needs_human" | "awaiting_approval" | "blocked" => Self::NeedsAction,
            "completed" | "succeeded" | "done" => Self::Completed,
            "cancelled" | "canceled" | "stopped" | "aborted" => Self::Cancelled,
            "failed" | "error" => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

/// Typed Stage-2 mission snapshot parsed from `POST /api/mission` or `GET /api/mission/{id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonMissionSnapshot {
    pub ok: bool,
    pub mission_id: String,
    pub state: AxonMissionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_instruction: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_tier: Option<String>,
    #[serde(default)]
    pub job_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_action_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub raw: Value,
}

/// Typed receipt returned from `axon_dispatch` or `dispatch_with_race_hints`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonDispatchReceipt {
    pub ok: bool,
    pub job_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_tier: Option<String>,
    #[serde(default)]
    pub raced_job_ids: Vec<String>,
    #[serde(default)]
    pub cancelled_job_ids: Vec<String>,
    #[serde(default)]
    pub hedged: bool,
    pub raw: Value,
}

/// Outcome returned by [`crate::engine::AxonEngineClient::dispatch_hedged_race`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonRaceOutcome {
    pub winner_job_id: String,
    pub winner_status: String,
    pub winner_result: Value,
    pub dispatched_job_ids: Vec<String>,
    pub cancelled_job_ids: Vec<String>,
    pub failed_cancel_job_ids: Vec<String>,
    pub hedged: bool,
    pub elapsed_ms: u64,
}

/// Wait mode accepted by `axon_wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxonWaitMode {
    Any,
    All,
}

impl AxonWaitMode {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::All => "all",
        }
    }
}

/// Typed result parsed from `axon_wait`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonWaitResult {
    pub ok: bool,
    pub mode: AxonWaitMode,
    pub timed_out: bool,
    #[serde(default)]
    pub completed: Vec<SwarmWorkerProjection>,
    #[serde(default)]
    pub pending_job_ids: Vec<String>,
    #[serde(default)]
    pub failed_job_ids: Vec<String>,
    pub raw: Value,
}

/// Single worktree slice item submitted to `axon_apply_batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonApplyBatchItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub worktree_path: String,
    pub owned_files: Vec<String>,
}

/// Request payload for `axon_apply_batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonApplyBatchRequest {
    pub workspace_key: String,
    pub items: Vec<AxonApplyBatchItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_merge_verify_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_repo_head: Option<String>,
    #[serde(default = "default_true")]
    pub cleanup_worktrees: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_timeout_ms: Option<u64>,
}

fn normalize_owned_file(path: &str) -> String {
    let mut normalized = path.trim().replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_string();
    }
    normalized
}

impl AxonApplyBatchRequest {
    /// Validates batch bounds, head SHA length, verify timeout, and disjoint `owned_files`.
    pub fn validate(&self) -> Result<(), SomaError> {
        if self.workspace_key.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "apply_batch workspace_key must not be empty".to_string(),
            ));
        }
        if self.items.is_empty() || self.items.len() > 32 {
            return Err(SomaError::InvalidRequest(
                "apply_batch requires 1..=32 items".to_string(),
            ));
        }
        if let Some(head) = self.expected_repo_head.as_deref()
            && head.trim().len() < 7
        {
            return Err(SomaError::InvalidRequest(
                "apply_batch expected_repo_head must be at least 7 characters".to_string(),
            ));
        }
        if let Some(ms) = self.verify_timeout_ms
            && !(100..=600_000).contains(&ms)
        {
            return Err(SomaError::InvalidRequest(format!(
                "apply_batch verify_timeout_ms must be in 100..=600000, got {ms}"
            )));
        }

        let mut seen_owners: HashMap<String, usize> = HashMap::new();
        for (idx, item) in self.items.iter().enumerate() {
            if item.worktree_path.trim().is_empty() {
                return Err(SomaError::InvalidRequest(format!(
                    "apply_batch item[{idx}] worktree_path must not be empty"
                )));
            }
            if item.owned_files.is_empty() || item.owned_files.len() > 32 {
                return Err(SomaError::InvalidRequest(format!(
                    "apply_batch item[{idx}] requires 1..=32 owned_files"
                )));
            }
            for raw_file in &item.owned_files {
                let norm = normalize_owned_file(raw_file);
                if norm.is_empty() {
                    return Err(SomaError::InvalidRequest(format!(
                        "apply_batch item[{idx}] contains blank owned_files entry"
                    )));
                }
                if let Some(prev_idx) = seen_owners.insert(norm.clone(), idx) {
                    return Err(SomaError::InvalidRequest(format!(
                        "apply_batch overlapping owned_file '{norm}' between item[{prev_idx}] and item[{idx}]"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Terminal classification of an `axon_apply_batch` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyBatchOutcomeKind {
    Applied,
    PartiallyAppliedBisected,
    ReadonlyDegraded,
    Failed,
}

/// Per-slice outcome reported by `axon_apply_batch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyBatchSliceResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default)]
    pub owned_files: Vec<String>,
    pub applied: bool,
    #[serde(default)]
    pub bisected_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Parsed result returned from [`crate::engine::AxonEngineClient::apply_batch`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonApplyBatchResult {
    pub ok: bool,
    pub outcome: ApplyBatchOutcomeKind,
    #[serde(default)]
    pub applied_slices: Vec<ApplyBatchSliceResult>,
    #[serde(default)]
    pub failed_slices: Vec<ApplyBatchSliceResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_merge_verify_passed: Option<bool>,
    pub degraded_readonly: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
    pub raw: Value,
}

impl AxonApplyBatchResult {
    /// Builds a structured read-only degradation response without failing the caller.
    #[must_use]
    pub fn readonly_degraded(req: &AxonApplyBatchRequest, reason: String) -> Self {
        let failed_slices = req
            .items
            .iter()
            .map(|item| ApplyBatchSliceResult {
                job_id: item.job_id.clone(),
                worktree_path: Some(item.worktree_path.clone()),
                owned_files: item.owned_files.clone(),
                applied: false,
                bisected_out: false,
                error: Some(reason.clone()),
            })
            .collect();
        Self {
            ok: false,
            outcome: ApplyBatchOutcomeKind::ReadonlyDegraded,
            applied_slices: Vec::new(),
            failed_slices,
            verify_passed: None,
            post_merge_verify_passed: None,
            degraded_readonly: true,
            degraded_reason: Some(reason),
            raw: Value::Null,
        }
    }
}

/// Effective capability mode reported by `probe_or_degrade`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxonEngineDegradeMode {
    FullWriter,
    ReadonlyOnly,
    OfflineSingleAgent,
}

/// Readiness probe snapshot with honest fallback mode reporting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AxonEngineAvailability {
    pub online: bool,
    pub mode: AxonEngineDegradeMode,
    pub writer_enabled: bool,
    pub free_readonly_idle: usize,
    pub free_writer_idle: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<AxonEngineStatus>,
}

/// Outcome returned by [`crate::engine::AxonEngineClient::dispatch_guarded`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GuardedDispatchOutcome {
    Dispatched {
        receipt: AxonDispatchReceipt,
        granted_slots: usize,
    },
    FallbackSingleAgent {
        reason: BrakeReason,
        circuit_open: bool,
    },
}

fn string_vec(value: &Value, keys: &[&str]) -> Vec<String> {
    for key in keys {
        if let Some(arr) = value[*key].as_array() {
            return arr
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .or_else(|| swarm_job_id(item).map(str::to_string))
                })
                .collect();
        }
    }
    Vec::new()
}

/// Parses a `mission` or `mission_watch` JSON payload into [`AxonMissionSnapshot`].
#[must_use]
pub fn parse_mission_snapshot(payload: Value) -> AxonMissionSnapshot {
    let root = payload.get("mission").unwrap_or(&payload);
    let ok = payload["ok"].as_bool().unwrap_or(true);
    let mission_id = swarm_text(root, &["missionId", "mission_id", "id"])
        .or_else(|| swarm_text(&payload, &["missionId", "mission_id", "id"]))
        .unwrap_or_default()
        .to_string();
    let state_raw = swarm_text(root, &["state", "status", "phase"])
        .or_else(|| swarm_text(&payload, &["state", "status", "phase"]))
        .unwrap_or("unknown");
    let phase = swarm_text(root, &["phase"])
        .or_else(|| swarm_text(&payload, &["phase"]))
        .map(str::to_string);
    let goal = swarm_text(root, &["goal", "prompt"])
        .or_else(|| swarm_text(&payload, &["goal", "prompt"]))
        .map(str::to_string);
    let active_instruction = swarm_text(
        root,
        &[
            "activeInstruction",
            "active_instruction",
            "instruction",
            "lastInstruction",
        ],
    )
    .or_else(|| {
        swarm_text(
            &payload,
            &["activeInstruction", "active_instruction", "instruction"],
        )
    })
    .map(str::to_string);
    let max_cost_tier = swarm_text(root, &["maxCostTier", "max_cost_tier"])
        .or_else(|| swarm_text(&payload, &["maxCostTier", "max_cost_tier"]))
        .map(str::to_string);
    let job_ids = {
        let ids = string_vec(root, &["jobIds", "job_ids", "jobs"]);
        if ids.is_empty() {
            string_vec(&payload, &["jobIds", "job_ids", "jobs"])
        } else {
            ids
        }
    };
    let needs_action_reason = swarm_text(
        root,
        &[
            "needsActionReason",
            "needs_action_reason",
            "blockReason",
            "block_reason",
        ],
    )
    .or_else(|| swarm_text(&payload, &["needsActionReason", "needs_action_reason"]))
    .map(str::to_string);
    let error = swarm_text(root, &["error"])
        .or_else(|| swarm_text(&payload, &["error"]))
        .map(str::to_string);

    AxonMissionSnapshot {
        ok,
        mission_id,
        state: AxonMissionState::from_wire(state_raw),
        phase,
        goal,
        active_instruction,
        max_cost_tier,
        job_ids,
        needs_action_reason,
        error,
        raw: payload,
    }
}

/// Parses an `axon_dispatch` JSON payload into [`AxonDispatchReceipt`].
#[must_use]
pub fn parse_dispatch_receipt(payload: Value) -> AxonDispatchReceipt {
    let job = payload.get("job").unwrap_or(&payload);
    let ok = payload["ok"].as_bool().unwrap_or(true);
    let job_id = swarm_job_id(job)
        .or_else(|| swarm_job_id(&payload))
        .unwrap_or_default()
        .to_string();
    let status = swarm_text(job, &["status", "state"])
        .or_else(|| swarm_text(&payload, &["status", "state"]))
        .unwrap_or("queued")
        .to_string();
    let slot_id = swarm_text(job, &["slotId", "slot_id"])
        .or_else(|| swarm_text(&payload, &["slotId", "slot_id"]))
        .map(str::to_string);
    let max_cost_tier = swarm_text(job, &["maxCostTier", "max_cost_tier"])
        .or_else(|| swarm_text(&payload, &["maxCostTier", "max_cost_tier"]))
        .map(str::to_string);
    let raced_job_ids = {
        let ids = string_vec(job, &["racedJobIds", "raced_job_ids"]);
        if ids.is_empty() {
            string_vec(&payload, &["racedJobIds", "raced_job_ids"])
        } else {
            ids
        }
    };
    let cancelled_job_ids = {
        let ids = string_vec(
            job,
            &["cancelledJobIds", "cancelled_job_ids", "canceledJobIds"],
        );
        if ids.is_empty() {
            string_vec(
                &payload,
                &["cancelledJobIds", "cancelled_job_ids", "canceledJobIds"],
            )
        } else {
            ids
        }
    };
    let hedged = job["hedged"]
        .as_bool()
        .or_else(|| payload["hedged"].as_bool())
        .unwrap_or(false);

    AxonDispatchReceipt {
        ok,
        job_id,
        status,
        slot_id,
        max_cost_tier,
        raced_job_ids,
        cancelled_job_ids,
        hedged,
        raw: payload,
    }
}

/// Parses an `axon_wait` JSON payload into [`AxonWaitResult`].
#[must_use]
pub fn parse_wait_result(payload: Value, fallback_mode: AxonWaitMode) -> AxonWaitResult {
    let ok = payload["ok"].as_bool().unwrap_or(true);
    let mode = match swarm_text(&payload, &["mode"]) {
        Some("all") => AxonWaitMode::All,
        Some("any") => AxonWaitMode::Any,
        _ => fallback_mode,
    };
    let timed_out = payload["timedOut"]
        .as_bool()
        .or_else(|| payload["timed_out"].as_bool())
        .unwrap_or(false);

    let mut completed = Vec::new();
    let mut failed_job_ids = string_vec(&payload, &["failedJobIds", "failed_job_ids"]);

    for key in ["completed", "jobs", "done"] {
        if let Some(arr) = payload[key].as_array() {
            for item in arr {
                let Some(id) = swarm_job_id(item) else {
                    continue;
                };
                if completed
                    .iter()
                    .any(|w: &SwarmWorkerProjection| w.job_id == id)
                {
                    continue;
                }
                let worker = project_worker(item, id, false);
                if worker.state == SwarmWorkerState::Failed
                    && !failed_job_ids.iter().any(|fid| fid == id)
                {
                    failed_job_ids.push(id.to_string());
                }
                completed.push(worker);
            }
        }
    }

    let pending_job_ids = string_vec(&payload, &["pendingJobIds", "pending_job_ids", "pending"]);

    AxonWaitResult {
        ok,
        mode,
        timed_out,
        completed,
        pending_job_ids,
        failed_job_ids,
        raw: payload,
    }
}

fn parse_slice_entry(entry: &Value, default_applied: bool) -> ApplyBatchSliceResult {
    let owned_files = entry["ownedFiles"]
        .as_array()
        .or_else(|| entry["owned_files"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let applied = entry["applied"]
        .as_bool()
        .or_else(|| entry["ok"].as_bool())
        .unwrap_or(default_applied);
    let bisected_out = entry["bisectedOut"]
        .as_bool()
        .or_else(|| entry["bisected_out"].as_bool())
        .or_else(|| entry["bisected"].as_bool())
        .unwrap_or(false);
    let error = swarm_text(entry, &["error", "reason"]).map(str::to_string);
    ApplyBatchSliceResult {
        job_id: swarm_text(entry, &["jobId", "job_id"]).map(str::to_string),
        worktree_path: swarm_text(entry, &["worktreePath", "worktree_path"]).map(str::to_string),
        owned_files,
        applied,
        bisected_out,
        error,
    }
}

/// Parses an `axon_apply_batch` JSON payload into [`AxonApplyBatchResult`].
#[must_use]
pub fn parse_apply_batch_result(
    payload: Value,
    req: &AxonApplyBatchRequest,
) -> AxonApplyBatchResult {
    let ok = payload["ok"].as_bool().unwrap_or(false);
    let degraded_readonly = payload["degradedReadonly"]
        .as_bool()
        .or_else(|| payload["degraded_readonly"].as_bool())
        .or_else(|| payload["writerEnabled"].as_bool().map(|enabled| !enabled))
        .unwrap_or(false);
    let degraded_reason = swarm_text(
        &payload,
        &["degradedReason", "degraded_reason", "readonlyReason"],
    )
    .map(str::to_string);
    let verify_passed = payload["verifyPassed"]
        .as_bool()
        .or_else(|| payload["verify_passed"].as_bool());
    let post_merge_verify_passed = payload["postMergeVerifyPassed"]
        .as_bool()
        .or_else(|| payload["post_merge_verify_passed"].as_bool());

    let mut applied_slices = Vec::new();
    let mut failed_slices = Vec::new();

    for key in ["appliedSlices", "applied_slices", "applied"] {
        if let Some(arr) = payload[key].as_array() {
            for entry in arr {
                applied_slices.push(parse_slice_entry(entry, true));
            }
            break;
        }
    }
    for key in ["failedSlices", "failed_slices", "failed", "bisected"] {
        if let Some(arr) = payload[key].as_array() {
            for entry in arr {
                let mut slice = parse_slice_entry(entry, false);
                if key == "bisected" {
                    slice.bisected_out = true;
                }
                failed_slices.push(slice);
            }
            break;
        }
    }
    if applied_slices.is_empty()
        && failed_slices.is_empty()
        && let Some(arr) = payload["slices"]
            .as_array()
            .or_else(|| payload["items"].as_array())
    {
        for entry in arr {
            let slice = parse_slice_entry(entry, ok);
            if slice.applied {
                applied_slices.push(slice);
            } else {
                failed_slices.push(slice);
            }
        }
    }

    // If the payload omitted per-slice arrays on a clean success, reflect requested items.
    if ok && applied_slices.is_empty() && failed_slices.is_empty() && !degraded_readonly {
        for item in &req.items {
            applied_slices.push(ApplyBatchSliceResult {
                job_id: item.job_id.clone(),
                worktree_path: Some(item.worktree_path.clone()),
                owned_files: item.owned_files.clone(),
                applied: true,
                bisected_out: false,
                error: None,
            });
        }
    }

    let outcome = if degraded_readonly {
        ApplyBatchOutcomeKind::ReadonlyDegraded
    } else if !applied_slices.is_empty() && !failed_slices.is_empty() {
        ApplyBatchOutcomeKind::PartiallyAppliedBisected
    } else if ok && failed_slices.is_empty() {
        ApplyBatchOutcomeKind::Applied
    } else {
        ApplyBatchOutcomeKind::Failed
    };

    AxonApplyBatchResult {
        ok,
        outcome,
        applied_slices,
        failed_slices,
        verify_passed,
        post_merge_verify_passed,
        degraded_readonly,
        degraded_reason,
        raw: payload,
    }
}
