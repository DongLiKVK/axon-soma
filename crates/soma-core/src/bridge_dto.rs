//! Shared bridge DTO definitions extracted from `soma-core/src/lib.rs` (W4-B3).

use axon_budget::{CallUsageRecord, UsageBreakdown};
use axon_protocol::UsageProvenance;
use axon_session::{RestorePreview, RestoreReport, RolloutRecord};
use serde::{Deserialize, Serialize};

use crate::{
    ConfigSourceReport, GatewayApiFormat, LocalCoprocessorSelection, PlanDagError,
    PlanParallelSlice, SandboxProbeReport, SlotHealthRoutingDecision, SomaConfigV1,
    ValidatedPlanDag, WorktreeCandidateInput,
};

/// Public redacted status of the active runtime gateway (`GET /v1/gateway`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayStatusView {
    pub configured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_format: Option<GatewayApiFormat>,
    pub has_auth: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_provenance: Option<UsageProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<u64>,
}

/// Response returned by `GET /v1/config` and `POST /v1/config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigResponseView {
    pub config: SomaConfigV1,
    pub source_report: ConfigSourceReport,
    pub sandbox_probe: SandboxProbeReport,
}

/// Request payload for `POST /v1/attachments`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadAttachmentRequest {
    pub filename: String,
    pub media_type: String,
    pub data_base64: String,
}

impl std::fmt::Debug for UploadAttachmentRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploadAttachmentRequest")
            .field("filename", &self.filename)
            .field("media_type", &self.media_type)
            .field(
                "data_base64",
                &format!("[REDACTED {} chars]", self.data_base64.len()),
            )
            .finish()
    }
}

/// Stored attachment metadata exposed by `GET /v1/attachments` and `POST /v1/attachments`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentMetaView {
    pub id: String,
    pub filename: String,
    pub media_type: String,
    pub sha256: String,
    pub byte_len: u64,
}

/// Detailed attachment response returned by `GET /v1/attachments/{id}` (includes data URL).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentDetailView {
    pub meta: AttachmentMetaView,
    pub data_url: String,
}

impl std::fmt::Debug for AttachmentDetailView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttachmentDetailView")
            .field("meta", &self.meta)
            .field("data_url", &"[REDACTED]")
            .finish()
    }
}

/// Response returned by `GET /v1/sessions/{id}/usage-calls`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageCallsResponse {
    pub session_id: String,
    pub calls: Vec<CallUsageRecord>,
    pub breakdown: UsageBreakdown,
}

/// Request payload for `POST /v1/sessions/{id}/rewind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindSessionRequest {
    pub checkpoint_id: String,
    #[serde(default)]
    pub preview: bool,
}

/// Response payload for `POST /v1/sessions/{id}/rewind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindSessionResponse {
    pub checkpoint_id: String,
    pub preview: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_preview: Option<RestorePreview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_report: Option<RestoreReport>,
}

/// Request payload for `POST /v1/sessions/{id}/fork`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkSessionRequest {
    pub target_turn: u64,
    pub new_session_id: String,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Bounded chronological window of session rollout records (`GET /v1/sessions/{id}/records`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RolloutPage {
    pub session_id: String,
    pub total_records: usize,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_seq: Option<u64>,
    pub records: Vec<RolloutRecord>,
}

fn default_race_timeout_ms() -> u64 {
    30_000
}

/// Response returned by `GET /v1/engine/healthy-slots`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthySlotsResponse {
    pub online: bool,
    pub standalone_mode: bool,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer: Option<SlotHealthRoutingDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readonly: Option<SlotHealthRoutingDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<SlotHealthRoutingDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_coprocessor: Option<LocalCoprocessorSelection>,
    pub local_coprocessor_enabled: bool,
    pub captured_at_ms: u64,
}

/// Request payload for `POST /v1/sessions/{id}/plan/validate-dag`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatePlanDagRequest {
    pub slices: Vec<PlanParallelSlice>,
}

/// Response payload for `POST /v1/sessions/{id}/plan/validate-dag`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidatePlanDagResponse {
    pub ok: bool,
    pub valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dag: Option<ValidatedPlanDag>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<PlanDagError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Request payload for `POST /v1/sessions/{id}/race`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RaceWorktreeRequest {
    pub candidates: Vec<WorktreeCandidateInput>,
    pub verify_command: String,
    #[serde(default = "default_race_timeout_ms")]
    pub timeout_ms: u64,
}

/// Optional zero-cost LAN/local coprocessor summary hint recorded after large tool archival.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoprocessorSummaryHint {
    pub call_id: String,
    pub tool_name: String,
    pub archive_ref: String,
    pub slot_id: String,
    pub summary: String,
    pub created_at_ms: u64,
}
