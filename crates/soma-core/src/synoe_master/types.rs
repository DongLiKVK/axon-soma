//! Core data types, four-column state machine enums, and budget specs
//! for the Synoe Master Host. Intentionally contains NO merge-completion state variant.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::synoe_master::errors::MasterError;

/// Provenance classification separating external intake, test fixtures, and live autonomous runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunSource {
    External,
    Fixture,
    SynoeLive,
}

/// Primary control-plane lifecycle state (Column 1 of 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlState {
    Accepted,
    PlanPreviewed,
    QueuedLocal,
    Claimed,
    DispatchUnknown,
    Running,
    CompletedUnverified,
    CandidatePendingCheck,
    AwaitingPreaccept,
    AwaitingIndependentReview,
    AwaitingMasterDecision,
    Remediating,
    PausedReconciliation,
    Stopped,
    Blocked,
}

impl ControlState {
    /// Returns `true` when this control state is terminal and must never be resurrected.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped)
    }

    /// Returns `true` when this run counts as active for reopen-readonly detection.
    #[must_use]
    pub const fn is_active(self) -> bool {
        !matches!(
            self,
            Self::Stopped | Self::Blocked | Self::AwaitingMasterDecision
        )
    }
}

/// Execution-plane lifecycle state (Column 2 of 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionState {
    Idle,
    QueuedLocal,
    DispatchUnknown,
    Running,
    ExecutionTerminal,
    Stopped,
    Failed,
}

/// Review/verification-plane lifecycle state (Column 3 of 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    NotStarted,
    CandidateUnbound,
    PreacceptPending,
    PreacceptInsufficientEvidence,
    PreacceptRemediationRecommended,
    AwaitingIndependentReview,
    IndependentApproved,
    IndependentRejected,
    InvalidatedByCandidateChange,
}

/// Master decision-plane lifecycle state (Column 4 of 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionState {
    Pending,
    AwaitingMasterDecision,
    Blocked,
    UserStopped,
}

/// Immutable run identity tuple echoed across every cross-service request and response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunBinding {
    pub project: String,
    pub goal_id: String,
    pub run_id: String,
    pub attempt_id: String,
    pub epoch: u64,
    pub baseline_commit: String,
    pub candidate_sha256: Option<String>,
}

/// Hard budget specification with fail-closed semantics for unknown limits or unreconciled costs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardBudgetSpec {
    #[serde(default)]
    pub max_total_tokens: Option<u64>,
    #[serde(default)]
    pub max_cost_micros: Option<u64>,
    #[serde(default = "default_max_remediations")]
    pub max_remediations: u32,
    pub expires_at_sec: u64,
    #[serde(default = "default_true")]
    pub free_pool_only: bool,
    #[serde(default)]
    pub unknown_cost_present: bool,
    #[serde(default)]
    pub spent_tokens: u64,
    #[serde(default)]
    pub spent_cost_micros: u64,
    #[serde(default)]
    pub reserved_tokens: u64,
    #[serde(default)]
    pub unknown_items: Vec<String>,
}

const fn default_max_remediations() -> u32 {
    2
}

const fn default_true() -> bool {
    true
}

pub(crate) const fn default_one_u64() -> u64 {
    1
}

impl HardBudgetSpec {
    /// Returns `true` when expiration deadline has been reached (`now >= expires_at_sec`).
    #[must_use]
    pub const fn is_expired(&self, now_sec: u64) -> bool {
        now_sec >= self.expires_at_sec
    }

    /// Returns `true` when hard budget caps are missing or unknown costs remain unreconciled.
    #[must_use]
    pub fn has_unknown_budget(&self) -> bool {
        self.max_total_tokens.is_none()
            || self.unknown_cost_present
            || !self.unknown_items.is_empty()
    }

    /// Checks whether the budget allows launching a new action or remediation at `now_sec`.
    pub fn check_continuable(&self, now_sec: u64, additional_tokens: u64) -> Result<(), String> {
        if self.is_expired(now_sec) {
            return Err(format!(
                "budget expired: now_sec={now_sec} >= expires_at_sec={}",
                self.expires_at_sec
            ));
        }
        if !self.free_pool_only {
            return Err("non-free_pool tier is forbidden in this host".into());
        }
        if self.has_unknown_budget() {
            return Err(format!(
                "unknown hard budget or unreconciled cost items block continuation: {:?}",
                self.unknown_items
            ));
        }
        if let Some(max_tok) = self.max_total_tokens {
            let projected = self
                .spent_tokens
                .saturating_add(self.reserved_tokens)
                .saturating_add(additional_tokens);
            if projected > max_tok || self.spent_tokens >= max_tok {
                return Err(format!(
                    "token budget exhausted: spent={} reserved={} projected={} max={max_tok}",
                    self.spent_tokens, self.reserved_tokens, projected
                ));
            }
        }
        if let Some(max_cost) = self.max_cost_micros
            && self.spent_cost_micros >= max_cost
        {
            return Err(format!(
                "cost budget exhausted: spent_micros={} max_micros={max_cost}",
                self.spent_cost_micros
            ));
        }
        Ok(())
    }
}

/// Request envelope for local single-line UTF-8 JSON service adapters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceAdapterRequest {
    pub op: String,
    pub binding: RunBinding,
    pub input: Value,
}

/// Outcome discriminator returned by local service adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterStatus {
    Ok,
    Blocked,
    Error,
}

/// Response envelope returned by local single-line UTF-8 JSON service adapters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceAdapterResponse {
    pub op: String,
    pub binding: RunBinding,
    pub status: AdapterStatus,
    pub output: Option<Value>,
    pub errors: Vec<String>,
}

/// Deduplicated catch-up notification persisted prior to advancing inbox cursor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotificationRecord {
    pub notification_id: String,
    pub dedup_key: String,
    pub binding: RunBinding,
    pub event_id: String,
    pub digest: String,
    pub kind: String,
    pub candidate_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_review_index: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notification_category: Option<String>,
    #[serde(default)]
    pub evidence_gaps: Vec<String>,
    #[serde(default)]
    pub advisories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u64>,
    pub diff_summary: Option<String>,
    pub missing_evidence: Vec<String>,
    pub next_step: String,
    pub delivery_mode: String,
    pub created_at_sec: u64,
}

/// Run-scoped event record with strictly contiguous `seq` separate from `source_seq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEventRecord {
    pub run_id: String,
    pub event_id: String,
    pub seq: u64,
    pub source_seq: u64,
    pub binding: RunBinding,
    pub event_type: String,
    pub payload: Value,
    pub digest: String,
    pub quarantined: bool,
    pub quarantine_reason: Option<String>,
    pub timestamp_sec: u64,
}

/// Structured independent review verdict bound strictly to current candidate, epoch, and artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndependentVerdict {
    pub binding: RunBinding,
    pub reviewer_id: String,
    pub credential_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_sha256: Option<String>,
    pub approved: bool,
    #[serde(default)]
    pub observation_gaps: u64,
    pub issued_at_sec: u64,
    pub summary: String,
}

/// Final packet prepared for Master decision. `auto_merge` is always `false`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MasterDecisionPacket {
    pub binding: RunBinding,
    pub diff_summary: String,
    pub main_repo_clean: bool,
    pub rollback_ref: String,
    pub unverified_boundaries: Vec<String>,
    pub known_cost_tokens: u64,
    pub known_cost_micros: u64,
    pub unknown_cost_items: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_credential_sha256: Option<String>,
    pub enra_advisory: Option<Value>,
    pub cote_advisory: Option<Value>,
    pub missing_integrations: Vec<String>,
    pub auto_merge: bool,
}

/// Local remediation order emitted when an external delivery lacks a return channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalRemediationOrder {
    pub order_id: String,
    pub binding: RunBinding,
    pub findings: Vec<Value>,
    pub reason: String,
    pub waiting_for_external: bool,
    pub created_at_sec: u64,
}

/// Persisted snapshot of one Synoe Master run across all four status columns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MasterRunRecord {
    pub binding: RunBinding,
    pub source: RunSource,
    pub goal_summary: String,
    pub acceptance_criteria: Vec<Value>,
    pub control_state: ControlState,
    pub execution_state: ExecutionState,
    pub review_state: ReviewState,
    pub decision_state: DecisionState,
    pub budget: HardBudgetSpec,
    pub idempotency_key: Option<String>,
    pub request_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_run_id: Option<String>,
    pub claim_ref: Option<String>,
    pub phase_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_plan_summary: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_bound_at_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_credential_sha256: Option<String>,
    #[serde(default = "default_one_u64")]
    pub next_observe_seq: u64,
    pub worktree_isolated: bool,
    pub diff_summary: Option<String>,
    pub main_repo_clean: bool,
    pub rollback_ref: Option<String>,
    pub unverified_boundaries: Vec<String>,
    pub observation_gaps: u64,
    pub remediation_count: u32,
    pub consecutive_same_cause_no_progress: u32,
    pub last_finding_signature: Option<String>,
    pub open_questions: Vec<String>,
    pub latest_plan: Option<Value>,
    pub latest_preaccept: Option<Value>,
    pub independent_verdict: Option<IndependentVerdict>,
    pub decision_packet: Option<MasterDecisionPacket>,
    pub remediation_orders: Vec<LocalRemediationOrder>,
    pub enra_advisory: Option<Value>,
    pub cote_advisory: Option<Value>,
    pub missing_integrations: Vec<String>,
    pub blocked_reason: Option<String>,
    pub revoked: bool,
    pub revocation_reason: Option<String>,
    pub created_at_sec: u64,
    pub updated_at_sec: u64,
}

/// Host health and delivery mode overview returned by `GET /v1/synoe/master/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MasterHostStatus {
    pub delivery_mode: String,
    pub offline_push_supported: bool,
    #[serde(default)]
    pub realtime_notifications_supported: bool,
    pub reopen_readonly: bool,
    pub reopen_reason: Option<String>,
    pub missing_integrations: Vec<String>,
    pub active_run_count: usize,
    pub total_run_count: usize,
    pub pending_notifications: usize,
    pub inbox_cursor: u64,
    #[serde(default)]
    pub inbox_cursors: BTreeMap<String, u64>,
    #[serde(default)]
    pub quarantined_inbox_count: usize,
    pub extra_diagnostics: BTreeMap<String, String>,
}
