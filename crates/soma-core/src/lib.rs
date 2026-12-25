#![forbid(unsafe_code)]

//! Loopback-only local session bridge daemon and hot-handoff runtime for **Axon Soma**.

mod bridge;
mod engine;
mod server;

#[cfg(test)]
mod tests;

pub use bridge::*;
pub use engine::*;
pub use server::*;

use axon_gateway::GatewayError;
use axon_memory::{MemoryError, MemoryQuery, MemoryScope};
use axon_observability::ObservabilityError;
use axon_protocol::{
    ConfirmedWatermark, PromptPlan, ProtocolError, ProviderUsageReceipt, SessionMode, TrustTier,
};
use axon_session::{RolloutRecord, SessionError};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Crate version matching `Cargo.toml`.
pub const SOMA_CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default loopback host for the local session bridge.
pub const DEFAULT_BRIDGE_HOST: &str = "127.0.0.1";

/// Default loopback port for the local session bridge.
pub const DEFAULT_BRIDGE_PORT: u16 = 4780;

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

/// Compact summary of a session used in listings and hot-handoff events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub model_id: String,
    pub provider_id: String,
    pub mode: SessionMode,
    pub view_mode: ViewMode,
    pub last_seq: u64,
    pub turn_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_watermark: Option<ConfirmedWatermark>,
    #[serde(default)]
    pub attached_clients: Vec<AttachedClient>,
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
    TurnFailed {
        session_id: String,
        turn_index: u64,
        error: String,
    },
    EngineDispatched {
        session_id: String,
        job_id: String,
        role: String,
        max_cost_tier: String,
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
            | Self::PromptPlanned { session_id, .. }
            | Self::TurnCompleted { session_id, .. }
            | Self::TurnFailed { session_id, .. }
            | Self::EngineDispatched { session_id, .. } => session_id,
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
    pub timestamp_ms: u64,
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
