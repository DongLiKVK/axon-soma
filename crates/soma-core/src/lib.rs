#![forbid(unsafe_code)]

//! Loopback-only local session bridge daemon and hot-handoff runtime for **Axon Soma**.

mod bridge;
pub mod cli_router;
pub mod config;
pub mod diagnostics;
pub mod doctor;
mod engine;
pub mod extension_slots;
mod extensions;
pub mod goal_loop;
pub mod headless;
mod hooks_runtime;
pub mod json_schema;
pub mod lsp;
pub mod lsp_client;
pub mod mcp_http;
mod mcp_runtime;
pub mod migrate;
pub mod model_profile;
pub mod plan_mode;
pub mod process_manager;
pub mod pty_manager;
mod redaction;
pub mod sandbox;
pub mod scheduler;
mod server;
mod server_automation;
pub mod skills_discovery;
pub mod stream_replay;
pub mod summarizer;
mod text_match;
pub mod web_fetch;
mod workspace_ops;

#[cfg(test)]
mod tests;

pub use axon_budget::{
    CallUsagePurpose, CallUsageRecord, ModelUsageSummary, PurposeUsageSummary, UsageBreakdown,
};
pub use axon_ops_adapter::{PermissionMode, WorkspacePermissionRules};
pub use axon_session::{
    FileSnapshotEntry, RestoreFilePreview, RestorePreview, RestoreReport, WorkspaceCheckpoint,
    WorkspaceCheckpointStore,
};
pub use bridge::*;
pub use cli_router::*;
pub use config::{
    ConfigSourceReport, LspConfigV1, LspServerOverride, PersistedGatewayConfig, ResolvedConfig,
    RoutingTiersConfigV1, SomaConfigV1, TierRouteSpecV1, ToolLoadingMode, UsdLimit,
    build_tier_router_from_config,
};
pub use diagnostics::*;
pub use doctor::*;
pub use engine::*;
pub use extension_slots::*;
pub use extensions::*;
pub use goal_loop::*;
pub use hooks_runtime::*;
pub use lsp::{LspDiagnosticItem, LspServerProbe, LspStatusOverview};
pub use lsp_client::*;
pub use mcp_http::McpHttpConfig;
pub use mcp_runtime::*;
pub use migrate::*;
pub use plan_mode::*;
pub use process_manager::{BackgroundProcessInfo, BackgroundProcessStatus};
pub use redaction::{redact_diagnostics_text, redact_endpoint_url};
pub use sandbox::{SandboxProbeReport, SandboxProfile};
pub use scheduler::*;
pub use server::*;
pub use skills_discovery::{
    CustomCommandEntry, SkillIndexEntry, WorkspaceInstructionEntry, WorkspaceInstructionsReport,
};
pub use text_match::*;
pub use web_fetch::WebFetchResult;
pub use workspace_ops::*;

pub use axon_gateway::{ConnectivityProbeResult, GatewayError, ModelTier};
use axon_memory::{MemoryError, MemoryQuery, MemoryScope};
use axon_observability::ObservabilityError;
use axon_ops_adapter::{ResultHandle, ToolDirectoryEntry};
use axon_protocol::{
    ConfirmedWatermark, PromptPlan, ProtocolError, ProviderUsageReceipt, SessionMode,
    ToolAccessMode, ToolCallRequest, ToolCallResult, TrustTier, UsageProvenance,
};
use axon_session::{CompactionTerminalStatus, RolloutRecord, SessionError};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Crate version matching `Cargo.toml`.
pub const SOMA_CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default loopback host for the local session bridge.
pub const DEFAULT_BRIDGE_HOST: &str = "127.0.0.1";

/// Default loopback port for the local session bridge.
pub const DEFAULT_BRIDGE_PORT: u16 = 4780;

/// Default maximum automatic tool rounds per turn.
pub const DEFAULT_MAX_AUTO_TOOL_ROUNDS: usize = 100;

/// Upper bound on automatic tool rounds per turn.
pub const MAX_ALLOWED_AUTO_TOOL_ROUNDS: usize = 200;

/// Errors produced by `soma-core` session management, hot handoff, persistence, and HTTP/SSE serving.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum SomaError {
    #[error("bridge I/O error: {0}")]
    Io(String),

    #[error("bridge serialization error: {0}")]
    Serialization(String),

    #[error("session not found: {0}")]
    SessionNotFound(String),

    #[error("session already exists: {0}")]
    SessionAlreadyExists(String),

    #[error("invalid bridge request: {0}")]
    InvalidRequest(String),

    #[error("non-loopback bind host forbidden: {0}")]
    NonLoopbackBindForbidden(String),

    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error(transparent)]
    Session(#[from] SessionError),

    #[error(transparent)]
    Memory(#[from] MemoryError),

    #[error(transparent)]
    Observability(#[from] ObservabilityError),

    #[error("context assembly error: {0}")]
    Context(String),

    #[error(transparent)]
    Gateway(#[from] GatewayError),

    #[error("budget error: {0}")]
    Budget(String),

    #[error(
        "OS kernel sandbox required (backend={backend}): {reason} (remediation: {remediation})"
    )]
    SandboxKernelRequired {
        backend: String,
        reason: String,
        remediation: String,
    },
}

/// Active UI surface or in-window presentation mode bound to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    Studio,
    GeekTui,
    NativeTui,
}

/// Client surface currently attached to a live session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedClient {
    pub client_id: String,
    pub surface: ViewMode,
    pub attached_at_ms: u64,
}

fn default_model_tier() -> ModelTier {
    ModelTier::Executor
}

/// Compact summary of a session used in listings and hot-handoff events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub model_id: String,
    pub provider_id: String,
    pub mode: SessionMode,
    pub view_mode: ViewMode,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default = "default_model_tier")]
    pub model_tier: ModelTier,
    pub last_seq: u64,
    pub turn_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_watermark: Option<ConfirmedWatermark>,
    #[serde(default)]
    pub attached_clients: Vec<AttachedClient>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
}

/// Approval persistence scope selected when approving a pending tool call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    #[default]
    Once,
    Session,
    #[serde(alias = "always")]
    AlwaysRule,
}

/// Lifecycle state of an interactive Plan Review item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanReviewStatus {
    Pending,
    Approved,
    Rejected,
}

/// Structured implementation plan awaiting user review before mutating execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanReviewItem {
    pub plan_id: String,
    pub session_id: String,
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub steps: Vec<String>,
    pub status: PlanReviewStatus,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

/// Request payload for `POST /v1/sessions/{id}/plan-review`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePlanReviewRequest {
    pub title: String,
    pub summary: String,
    #[serde(default)]
    pub steps: Vec<String>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Request payload for `POST /v1/sessions/{id}/plan-review/resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvePlanReviewRequest {
    pub approve: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_to_mode: Option<PermissionMode>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Request payload for `POST /v1/sessions/{id}/model-tier`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetModelTierRequest {
    pub tier: ModelTier,
}

/// Active multi-model routing tier view for a session (`GET /v1/sessions/{id}/model-tier`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelTierView {
    pub session_id: String,
    pub tier: ModelTier,
    pub effective_model: String,
    #[serde(default)]
    pub configured_tiers: std::collections::BTreeMap<String, String>,
}

/// Auto-recall configuration for verified long-term memory injected into the dynamic suffix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoMemoryRecallConfig {
    pub enabled: bool,
    pub max_hits: usize,
    pub max_bytes: usize,
}

impl Default for AutoMemoryRecallConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_hits: crate::config::DEFAULT_AUTO_MEMORY_MAX_HITS,
            max_bytes: crate::config::DEFAULT_AUTO_MEMORY_MAX_BYTES,
        }
    }
}

/// Full session state returned on resume or client attach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionDetail {
    pub summary: SessionSummary,
    pub records: Vec<RolloutRecord>,
    pub real_billed_receipts: u64,
    pub simulated_receipts: u64,
}

/// Real-time lifecycle event broadcast to attached TUI and Desktop surfaces over SSE.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BridgeEvent {
    SessionCreated {
        summary: SessionSummary,
    },
    SessionResumed {
        summary: SessionSummary,
    },
    ClientAttached {
        session_id: String,
        client: AttachedClient,
    },
    ClientDetached {
        session_id: String,
        client_id: String,
    },
    ViewModeSwitched {
        session_id: String,
        view_mode: ViewMode,
    },
    PermissionModeSwitched {
        session_id: String,
        permission_mode: PermissionMode,
    },
    ModelTierSwitched {
        session_id: String,
        tier: ModelTier,
        model_id: String,
    },
    PlanReviewProposed {
        session_id: String,
        plan: PlanReviewItem,
    },
    PlanReviewResolved {
        session_id: String,
        plan_id: String,
        approved: bool,
        permission_mode: PermissionMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
    ReflectionCompleted {
        session_id: String,
        candidate_count: usize,
        new_candidates: usize,
    },
    MemoryCandidateUpdated {
        session_id: String,
        candidate_id: String,
        status: String,
    },
    Notification {
        session_id: String,
        kind: String,
        message: String,
    },
    SubagentStatusUpdated {
        session_id: String,
        job_id: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    HookExecuted {
        session_id: String,
        extension_id: String,
        event: HookEventV1,
        allowed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    PromptPlanned {
        session_id: String,
        turn_index: u64,
        plan_id: Uuid,
        prefix_sha256: String,
        prefix_bytes: u64,
        compacted: bool,
        folded_segments: usize,
    },
    TurnCompleted {
        session_id: String,
        turn_index: u64,
        output_text: String,
        usage: ProviderUsageReceipt,
        confirmed_watermark: ConfirmedWatermark,
    },
    TurnDelta {
        session_id: String,
        turn_index: u64,
        delta: String,
    },
    ReasoningDelta {
        session_id: String,
        turn_index: u64,
        delta: String,
    },
    TurnCancelled {
        session_id: String,
        turn_index: u64,
        reason: String,
    },
    TurnFailed {
        session_id: String,
        turn_index: u64,
        error: String,
    },
    ToolOutputDelta {
        session_id: String,
        call_id: String,
        tool_name: String,
        stream: String,
        chunk: String,
    },
    EngineDispatched {
        session_id: String,
        job_id: String,
        role: String,
        max_cost_tier: String,
    },
    EngineMissionUpdated {
        session_id: String,
        mission_id: String,
        action: String,
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
        needs_action: bool,
    },
    ToolCallProposed {
        session_id: String,
        call_id: String,
        tool_name: String,
        access_mode: ToolAccessMode,
        arguments_preview: String,
    },
    ApprovalRequested {
        session_id: String,
        approval: PendingToolApproval,
    },
    ApprovalResolved {
        session_id: String,
        approval_id: String,
        approved: bool,
        #[serde(default)]
        scope: ApprovalScope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    ToolCallFinished {
        session_id: String,
        call_id: String,
        tool_name: String,
        ok: bool,
        output_preview: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offloaded_handle: Option<ResultHandle>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unified_diff: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sandbox_probe: Option<SandboxProbeReport>,
    },
    ExtensionStateChanged {
        session_id: String,
        extension_id: String,
        enabled: bool,
        status: String,
    },
    PrefillHeartbeat {
        session_id: String,
        turn_index: u64,
        elapsed_secs: u64,
        estimated_context_tokens: u64,
    },
    CompactionStarted {
        session_id: String,
        compaction_id: String,
        turn_index: u64,
        trigger_reason: String,
    },
    CompactionFinished {
        session_id: String,
        compaction_id: String,
        turn_index: u64,
        status: CompactionTerminalStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fold_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    DiffAnnotationsUpdated {
        session_id: String,
        count: usize,
    },
    SwarmProjected {
        session_id: String,
        projection: SwarmProjection,
    },
    CallUsageRecorded {
        session_id: String,
        record: CallUsageRecord,
    },
    CheckpointCreated {
        session_id: String,
        checkpoint_id: String,
        turn_index: u64,
    },
    SessionRewound {
        session_id: String,
        checkpoint_id: String,
    },
    BackgroundProcessUpdated {
        session_id: String,
        proc_id: String,
        status: String,
    },
    TodoUpdated {
        session_id: String,
        todos: Vec<TodoItem>,
    },
    AskUserRequested {
        session_id: String,
        question: PendingUserQuestion,
    },
    PlanReadyForReview {
        session_id: String,
        plan_id: String,
        path: String,
        summary: String,
    },
    PlanDecisionApplied {
        session_id: String,
        plan_id: String,
        action: PlanDecisionAction,
        plan_state: PlanSessionState,
    },
    BestOfNRaceCompleted {
        session_id: String,
        report: BestOfNSelectionReport,
    },
    CoprocessorSummaryReady {
        session_id: String,
        call_id: String,
        tool_name: String,
        archive_ref: String,
        slot_id: String,
        summary: String,
    },
}

impl BridgeEvent {
    /// Returns the session ID targeted by this event.
    #[must_use]
    pub fn session_id(&self) -> &str {
        match self {
            Self::SessionCreated { summary } | Self::SessionResumed { summary } => {
                &summary.session_id
            }
            Self::ClientAttached { session_id, .. }
            | Self::ClientDetached { session_id, .. }
            | Self::ViewModeSwitched { session_id, .. }
            | Self::PermissionModeSwitched { session_id, .. }
            | Self::ModelTierSwitched { session_id, .. }
            | Self::PlanReviewProposed { session_id, .. }
            | Self::PlanReviewResolved { session_id, .. }
            | Self::ReflectionCompleted { session_id, .. }
            | Self::MemoryCandidateUpdated { session_id, .. }
            | Self::Notification { session_id, .. }
            | Self::SubagentStatusUpdated { session_id, .. }
            | Self::HookExecuted { session_id, .. }
            | Self::PromptPlanned { session_id, .. }
            | Self::TurnCompleted { session_id, .. }
            | Self::TurnDelta { session_id, .. }
            | Self::ReasoningDelta { session_id, .. }
            | Self::TurnCancelled { session_id, .. }
            | Self::TurnFailed { session_id, .. }
            | Self::ToolOutputDelta { session_id, .. }
            | Self::EngineDispatched { session_id, .. }
            | Self::EngineMissionUpdated { session_id, .. }
            | Self::ToolCallProposed { session_id, .. }
            | Self::ApprovalRequested { session_id, .. }
            | Self::ApprovalResolved { session_id, .. }
            | Self::ToolCallFinished { session_id, .. }
            | Self::ExtensionStateChanged { session_id, .. }
            | Self::PrefillHeartbeat { session_id, .. }
            | Self::CompactionStarted { session_id, .. }
            | Self::CompactionFinished { session_id, .. }
            | Self::DiffAnnotationsUpdated { session_id, .. }
            | Self::SwarmProjected { session_id, .. }
            | Self::CallUsageRecorded { session_id, .. }
            | Self::CheckpointCreated { session_id, .. }
            | Self::SessionRewound { session_id, .. }
            | Self::BackgroundProcessUpdated { session_id, .. }
            | Self::TodoUpdated { session_id, .. }
            | Self::AskUserRequested { session_id, .. }
            | Self::PlanReadyForReview { session_id, .. }
            | Self::PlanDecisionApplied { session_id, .. }
            | Self::BestOfNRaceCompleted { session_id, .. }
            | Self::CoprocessorSummaryReady { session_id, .. } => session_id,
        }
    }
}

/// Request payload for `POST /v1/sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    pub session_id: String,
    pub model_id: String,
    pub provider_id: String,
    pub timestamp_ms: u64,
}

/// Request payload for `POST /v1/sessions/{id}/attach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachClientRequest {
    pub client_id: String,
    pub surface: ViewMode,
    pub attached_at_ms: u64,
    #[serde(default)]
    pub switch_view_mode: bool,
}

/// Request payload for `POST /v1/sessions/{id}/view-mode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchViewModeRequest {
    pub view_mode: ViewMode,
}

/// Request payload for `POST /v1/sessions/{id}/permission-mode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchPermissionModeRequest {
    pub permission_mode: PermissionMode,
}

/// Request payload for `POST /v1/sessions/{id}/turns`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitTurnRequest {
    pub content: String,
    #[serde(default)]
    pub requested_tool_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_query: Option<MemoryQuery>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_rounds: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachment_ids: Vec<String>,
    pub timestamp_ms: u64,
}

/// Wire format spoken by the configured runtime LLM gateway.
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

/// Pending user approval item for a mutating workspace tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingToolApproval {
    pub approval_id: String,
    pub session_id: String,
    pub call: ToolCallRequest,
    pub reason: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified_diff: Option<String>,
    pub created_at_ms: u64,
    #[serde(default)]
    pub origin_from_llm: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapper_tool_name: Option<String>,
}

/// Request payload for `POST /v1/sessions/{id}/tools/invoke`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvokeToolRequest {
    pub tool_name: String,
    #[serde(default)]
    pub arguments: serde_json::Value,
    pub timestamp_ms: u64,
}

/// Result returned when invoking a tool or resolving a pending approval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvokeToolResponse {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolCallResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offloaded_handle: Option<ResultHandle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unified_diff: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<PendingToolApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<TurnOutcome>,
}

/// Execution status of a structured session task item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

/// Structured session task entry managed by the `todo_write` built-in tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    #[serde(default)]
    pub status: TodoStatus,
}

/// Pending structured clarification prompt emitted by the `ask_user` built-in tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingUserQuestion {
    pub question_id: String,
    pub session_id: String,
    pub call_id: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default = "default_true_bool")]
    pub allow_freeform: bool,
    pub created_at_ms: u64,
}

fn default_true_bool() -> bool {
    true
}

/// Request payload for `POST /v1/sessions/{id}/ask-user/answer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerUserQuestionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_id: Option<String>,
    pub answer: String,
    #[serde(default)]
    pub continue_turn: bool,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Request payload for `POST /v1/sessions/{id}/approvals/{approval_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveApprovalRequest {
    pub approve: bool,
    #[serde(default)]
    pub scope: ApprovalScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continue_turn: Option<bool>,
    pub timestamp_ms: u64,
}

/// Provenance descriptor for a tool returned in [`ToolsOverview`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSourceDescriptor {
    pub tool_name: String,
    pub source_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_tool_name: Option<String>,
}

/// Tool catalog and active sandbox root exposed at `GET /v1/tools`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsOverview {
    pub workspace_root: String,
    pub tools: Vec<ToolDirectoryEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_sources: Vec<ToolSourceDescriptor>,
}

/// Request payload for `POST /v1/workspace`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceConfigRequest {
    pub workspace_root: String,
}

/// Active sandboxed workspace path view (`GET /v1/workspace`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceConfigView {
    pub workspace_root: String,
}

/// Result returned from executing or dry-running a session turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub turn_index: u64,
    pub plan: PromptPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderUsageReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_watermark: Option<ConfirmedWatermark>,
    pub compacted: bool,
    #[serde(default)]
    pub recalled_memory_ids: Vec<String>,
}

/// Request payload for `POST /v1/memory`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteMemoryRequest {
    pub entry_id: String,
    pub topic: String,
    pub scope: MemoryScope,
    pub content: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub recorded_at_ms: u64,
    pub trust_tier: TrustTier,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Request payload for `POST /v1/sessions/{id}/compact`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactSessionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Response payload for `POST /v1/sessions/{id}/compact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactSessionResponse {
    pub ok: bool,
    pub folded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fold_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadow_ref: Option<String>,
    pub replaced_count: usize,
    pub summary_preview: String,
}

/// Staged line-level review annotation bound to a diff file and line range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffAnnotation {
    pub id: String,
    pub file_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub comment: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    pub created_at_ms: u64,
}

/// Request payload for `POST /v1/sessions/{id}/annotations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddDiffAnnotationRequest {
    pub file_path: String,
    pub start_line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    pub comment: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Request payload for `POST /v1/sessions/{id}/annotations/feed`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedAnnotationsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub stream: bool,
    #[serde(default)]
    pub clear_after_feed: bool,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Response payload for `POST /v1/sessions/{id}/annotations/feed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeedAnnotationsResponse {
    pub annotation_count: usize,
    pub formatted_prompt: String,
    pub cleared: bool,
    pub turn_outcome: TurnOutcome,
}

/// Formats staged line-level diff annotations into a structured repair prompt for the Agent.
#[must_use]
pub fn format_annotations_for_agent(
    annotations: &[DiffAnnotation],
    instruction: Option<&str>,
) -> String {
    let mut lines = Vec::new();
    lines.push("Please address the following staged line-level review annotations:".to_string());
    for (idx, ann) in annotations.iter().enumerate() {
        let range = if ann.start_line == ann.end_line {
            format!("L{}", ann.start_line)
        } else {
            format!("L{}-L{}", ann.start_line, ann.end_line)
        };
        let side = ann
            .side
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!(" [{s}]"))
            .unwrap_or_default();
        lines.push(format!(
            "{}. `{}` ({range}{side}): {}",
            idx + 1,
            ann.file_path,
            ann.comment.trim()
        ));
    }
    if let Some(extra) = instruction.map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(String::new());
        lines.push(format!("Additional instruction: {extra}"));
    }
    lines.join("\n")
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
