//! Synoe Master Host core: trusted service registry, strict validation, durable store,
//! subprocess MCP / single-line JSON clients, orchestration engine, and remediation flow.
//!
//! Never emits merge-completion status, never auto-merges, never reads `~/.codex`, and never
//! executes commands declared inside delivery manifests.

pub mod axon_client;
pub mod axon_receipt;
pub mod axon_schema;
pub mod clients;
pub mod credential_verify;
pub mod dispatch;
pub mod dispatch_outcome;
pub mod engine;
pub mod engine_requests;
pub mod errors;
pub mod event_log;
pub mod handoff_artifact;
pub mod handoff_client;
pub mod inbox_parse;
pub mod line_client;
pub mod polling;
pub mod preview;
pub mod receipt_verify;
pub mod reconciliation;
pub mod registry;
pub mod remediation;
pub mod review_ref;
pub mod store;
pub mod store_reconcile;
pub mod store_state;
pub mod strict_json;
pub mod types;
pub mod validation;
pub mod verdict;
pub mod watch_parse;

pub use axon_client::{AxonDispatchResult, AxonPhaseClient};
pub use axon_receipt::{AxonHandoffOutcome, AxonReceiptMeta, parse_axon_handoff_receipt};
pub use axon_schema::{
    AxonStatusBinding, compute_canonical_utf8_sha256, compute_root_fingerprint,
    map_phase_intent_to_schema, select_auto_plan_schema, verify_axon_status_binding,
};
pub use clients::GovernanceMcpClient;
pub use credential_verify::{
    read_host_locked_regular_file, verify_independent_credential, verify_preaccept_gate,
};
pub use engine::{InboxPollResult, SynoeMasterHost};
pub use engine_requests::{
    IntakeGoalRequest, LateReceiptRequest, PlanPreviewRequest, SubmitAndDispatchRequest,
};
pub use errors::MasterError;
pub use event_log::{EventIngestOutcome, RunEventLog};
pub use handoff_artifact::{
    VerifiedHandoffPayload, persist_observation_artifact, verify_immutable_handoff,
};
pub use handoff_client::{GovernanceHandoffClient, HandoffCapabilities, HandoffResponse};
pub use inbox_parse::{
    ParsedInboxPage, QuarantinedInboxItem, parse_inbox_page, parse_single_inbox_item,
    parse_watch_event,
};
pub use line_client::LocalLineJsonClient;
pub use receipt_verify::{VerifiedReconciliation, verify_late_receipt_evidence};
pub use registry::{
    LineJsonServiceConfig, ProjectAuthBinding, ServiceEndpointConfig, TrustedServiceRegistry,
};
pub use remediation::{PreacceptActionResult, PreacceptRequest};
pub use review_ref::validate_review_ref;
pub use store::MasterStore;
pub use store_reconcile::LateReceiptOutcome;
pub use store_state::{
    MasterPersistedState, ReconciledReceiptEntry, RunLease, SubmitIdempotencyEntry,
};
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
