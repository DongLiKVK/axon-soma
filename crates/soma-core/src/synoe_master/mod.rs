//! Synoe Master Host core: trusted service registry, strict validation, durable store,
//! subprocess MCP / single-line JSON clients, orchestration engine, and remediation flow.
//!
//! Never emits merge-completion status, never auto-merges, never reads `~/.codex`, and never
//! executes commands declared inside delivery manifests.

pub mod axon_client;
pub mod clients;
pub mod dispatch;
pub mod engine;
pub mod engine_requests;
pub mod event_log;
pub mod line_client;
pub mod polling;
pub mod registry;
pub mod remediation;
pub mod store;
pub mod store_state;
pub mod strict_json;
pub mod types;
pub mod validation;
pub mod verdict;

pub use axon_client::{AxonDispatchResult, AxonPhaseClient};
pub use clients::GovernanceMcpClient;
pub use engine::{InboxPollResult, SynoeMasterHost};
pub use engine_requests::{
    IntakeGoalRequest, LateReceiptRequest, PlanPreviewRequest, SubmitAndDispatchRequest,
};
pub use event_log::{EventIngestOutcome, RunEventLog};
pub use line_client::LocalLineJsonClient;
pub use registry::{
    LineJsonServiceConfig, ProjectAuthBinding, ServiceEndpointConfig, TrustedServiceRegistry,
};
pub use remediation::{PreacceptActionResult, PreacceptRequest};
pub use store::MasterStore;
pub use store_state::{MasterPersistedState, RunLease, SubmitIdempotencyEntry};
pub use strict_json::parse_strict_json;
pub use types::*;
pub use validation::{
    reject_unknown_fields, validate_adapter_op, validate_attempt_id, validate_axon_phase_intent,
    validate_binding_match, validate_goal_id, validate_ref_id, validate_run_id,
    validate_service_response_strict, validate_sha256_hex, validate_synoe_submit_whitelist,
};
pub use verdict::{
    BindCandidateRequest, bind_candidate, build_decision_packet, record_independent_verdict,
};
