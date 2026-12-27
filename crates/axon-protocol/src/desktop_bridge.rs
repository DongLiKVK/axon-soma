//! Pure wire DTOs shared between `soma-core` and thin-client frontends (`soma-desktop`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::UsageProvenance;

/// Calm standalone label shown when no optional Axon compute pool (`:4771`) is attached.
pub const STANDALONE_POOL_LABEL: &str = "独立单机模式（可选接入 Axon 算力池）";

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
    /// Parses a wire-format mission state string into a normalized enum variant.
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

/// Calm HTTP-200 overview returned by `GET /v1/engine/overview`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineOverviewResponse {
    pub available: bool,
    pub mode: String,
    pub label: String,
    pub engine_configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swarm: Option<Value>,
    #[serde(default)]
    pub require_axon_engine_for_subagents: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missions: Vec<AxonMissionSnapshot>,
}

/// Supported upstream LLM API wire formats for the runtime gateway.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayApiFormat {
    AxonProtocol,
    #[default]
    OpenaiCompat,
    AnthropicMessages,
    OpenaiResponses,
    GeminiNative,
}

/// Runtime gateway configuration request (`POST /v1/gateway`).
///
/// Stored strictly in memory and never persisted to disk.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigureGatewayRequest {
    #[serde(default)]
    pub clear: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default)]
    pub api_format: GatewayApiFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_provenance: Option<UsageProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<u64>,
}

impl std::fmt::Debug for ConfigureGatewayRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigureGatewayRequest")
            .field("clear", &self.clear)
            .field("provider_id", &self.provider_id)
            .field("endpoint_url", &self.endpoint_url)
            .field("default_model", &self.default_model)
            .field("api_format", &self.api_format)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_env", &self.api_key_env)
            .field("timeout_ms", &self.timeout_ms)
            .field("expected_provenance", &self.expected_provenance)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("thinking_budget_tokens", &self.thinking_budget_tokens)
            .finish()
    }
}

/// Request payload for `POST /v1/gateway/test` connectivity and auth probe.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestGatewayRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default)]
    pub api_format: GatewayApiFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl std::fmt::Debug for TestGatewayRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestGatewayRequest")
            .field("provider_id", &self.provider_id)
            .field("endpoint_url", &self.endpoint_url)
            .field("default_model", &self.default_model)
            .field("api_format", &self.api_format)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("api_key_env", &self.api_key_env)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}
