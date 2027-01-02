//! Request DTOs accepted by [`crate::synoe_master::SynoeMasterHost`].

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::types::{
    ControlState, DecisionState, ExecutionState, HardBudgetSpec, MasterError, MasterRunRecord,
    ReviewState, RunBinding, RunSource,
};
use crate::synoe_master::validation::{validate_goal_id, validate_run_id};

/// Request to register a new run (`S1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeGoalRequest {
    pub project: String,
    pub goal_id: String,
    pub run_id: String,
    pub baseline_commit: String,
    pub source: RunSource,
    pub goal_summary: String,
    pub acceptance_criteria: Vec<Value>,
    pub budget: HardBudgetSpec,
    #[serde(default)]
    pub worktree_isolated: bool,
}

impl IntakeGoalRequest {
    /// Validates identifiers, project authorization, baseline, and budget expiration.
    pub fn validate(
        &self,
        registry: &TrustedServiceRegistry,
        now_sec: u64,
    ) -> Result<(), MasterError> {
        validate_goal_id(&self.goal_id)?;
        validate_run_id(&self.run_id)?;
        let Some(auth) = registry.authorized_projects.get(&self.project) else {
            return Err(MasterError::Unauthorized(format!(
                "project '{}' not authorized",
                self.project
            )));
        };
        if self.baseline_commit != auth.baseline_commit {
            return Err(MasterError::Conflict(format!(
                "baseline_commit mismatch for '{}'",
                self.project
            )));
        }
        if self.budget.is_expired(now_sec) {
            return Err(MasterError::Expired(format!(
                "budget already expired at {}",
                self.budget.expires_at_sec
            )));
        }
        Ok(())
    }

    /// Builds an initial `Accepted` run record pinned to `attempt_id = "att_01"` and `epoch = 1`.
    #[must_use]
    pub fn into_accepted_record(
        self,
        missing_integrations: Vec<String>,
        now_sec: u64,
    ) -> MasterRunRecord {
        MasterRunRecord {
            binding: RunBinding {
                project: self.project,
                goal_id: self.goal_id,
                run_id: self.run_id,
                attempt_id: "att_01".into(),
                epoch: 1,
                baseline_commit: self.baseline_commit,
                candidate_sha256: None,
            },
            source: self.source,
            goal_summary: self.goal_summary,
            acceptance_criteria: self.acceptance_criteria,
            control_state: ControlState::Accepted,
            execution_state: ExecutionState::Idle,
            review_state: ReviewState::NotStarted,
            decision_state: DecisionState::Pending,
            budget: self.budget,
            idempotency_key: None,
            request_sha256: None,
            submit_run_id: None,
            claim_ref: None,
            phase_ref: None,
            approved_plan_summary: None,
            external_job_id: None,
            executor_id: None,
            candidate_bound_at_sec: None,
            verified_credential_sha256: None,
            next_observe_seq: 1,
            worktree_isolated: self.worktree_isolated,
            diff_summary: None,
            main_repo_clean: true,
            rollback_ref: None,
            unverified_boundaries: Vec::new(),
            observation_gaps: 0,
            remediation_count: 0,
            consecutive_same_cause_no_progress: 0,
            last_finding_signature: None,
            open_questions: Vec::new(),
            latest_plan: None,
            latest_preaccept: None,
            independent_verdict: None,
            decision_packet: None,
            remediation_orders: Vec::new(),
            enra_advisory: None,
            cote_advisory: None,
            missing_integrations,
            blocked_reason: None,
            revoked: false,
            revocation_reason: None,
            created_at_sec: now_sec,
            updated_at_sec: now_sec,
        }
    }
}

/// Request to preview a plan (`S2`) without queuing any execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanPreviewRequest {
    pub source_ref: String,
    pub scope_ref: String,
    pub budget_ref: String,
    pub pool_ref: String,
    pub cohort_ref: String,
    #[serde(default)]
    pub model_lock: Option<String>,
    pub query: String,
    pub submit_preview: Value,
}

/// Request to commit through `synoe_submit`, claim, validate `axon_phase`, and dispatch (`S2`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitAndDispatchRequest {
    pub submit_commit: Value,
    pub policy_ref: String,
    pub axon_phase_intent: Value,
    #[serde(default)]
    pub estimated_tokens: u64,
}

/// Request to reconcile a late cost receipt after a run stopped or reached terminal state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LateReceiptRequest {
    pub event_id: String,
    pub tokens_delta: u64,
    pub cost_micros_delta: u64,
    #[serde(default)]
    pub resolved_unknown_items: Vec<String>,
    #[serde(default)]
    pub evidence_ref: Option<String>,
}
