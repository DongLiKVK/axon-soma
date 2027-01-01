//! Axon Client Protocol & Ops Adapter Protocol (`v1.0.0`).
//!
//! Pure-Rust, provider-agnostic wire DTOs, version negotiation, trust tiers,
//! prompt planning, usage provenance, and prompt-cache capability probes.

#![forbid(unsafe_code)]

mod capabilities;
pub mod context_meter;
pub mod desktop_bridge;
mod encoding;
mod gateway;
pub mod redaction;
mod segments;
pub mod synoe_v1;

/// Native wire protocol support.
pub mod native_wire;
mod tools;
mod version;

pub use crate::capabilities::{
    ContextWindowBudget, ContextWindowSemantics, PrefixCalibrationIdentity, PrefixUsageCalibration,
    ProbeObservation, ProviderCapabilities, ProviderUsageReceipt, UsageProvenance,
};
pub use crate::desktop_bridge::{
    AxonMissionSnapshot, AxonMissionState, ConfigureGatewayRequest, EngineOverviewResponse,
    GatewayApiFormat, STANDALONE_POOL_LABEL, TestGatewayRequest,
};
pub use crate::encoding::{base64_decode, base64_encode, sha256_hex};
pub use crate::gateway::{
    GatewayRequest, GatewayResponse, GatewayStreamEvent, GatewayStreamPayload,
};
pub use crate::redaction::{redact_diagnostics_text, redact_endpoint_url};
pub use crate::segments::{
    AttachmentRef, AttributedFragment, CanonicalSegment, ConfirmedWatermark,
    DehydratedImageReceipt, MAX_INLINE_IMAGE_BYTES, SegmentKind, SessionMode, ToolCallMeta,
    TrustTier,
};
pub use crate::tools::{
    ExecDecision, PromptPlan, ToolAccessMode, ToolCallRequest, ToolCallResult, ToolSchema,
    validate_tool_identifier,
};
pub use crate::version::{PROTOCOL_VERSION, ProtocolError, ProtocolVersion};

#[cfg(test)]
mod tests;
