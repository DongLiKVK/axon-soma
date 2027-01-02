//! Candidate binding with approval invalidation, independent verdict credential verification,
//! and Master decision packet construction (`auto_merge` is unconditionally `false`).

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::synoe_master::credential_verify::{
    verify_independent_credential, verify_preaccept_gate,
};
use crate::synoe_master::dispatch::ensure_active_auth;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    ControlState, DecisionState, IndependentVerdict, MasterDecisionPacket, MasterError,
    MasterRunRecord, ReviewState, RunBinding,
};
use crate::synoe_master::validation::{
    validate_binding_match, validate_ref_id, validate_sha256_hex,
};

/// Request to bind or update a candidate SHA-256 on a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindCandidateRequest {
    pub binding: RunBinding,
    pub candidate_sha256: String,
    pub diff_summary: String,
    pub main_repo_clean: bool,
    pub rollback_ref: String,
    #[serde(default)]
    pub unverified_boundaries: Vec<String>,
    pub worktree_isolated: bool,
}

/// Binds a candidate SHA-256. Any change immediately invalidates prior preaccept & approvals.
pub fn bind_candidate(
    store: &MasterStore,
    run_id: &str,
    req: BindCandidateRequest,
    now_sec: u64,
) -> Result<MasterRunRecord, MasterError> {
    store.ensure_writable()?;
    validate_sha256_hex(&req.candidate_sha256)?;
    let existing = store.get_run(run_id)?;
    ensure_active_auth(&existing, now_sec)?;
    validate_binding_match(&existing.binding, &req.binding, true)?;

    let mut invalidated = false;
    let updated = store.update_run(run_id, |run| {
        if let Some(prev) = &run.binding.candidate_sha256
            && prev != &req.candidate_sha256
        {
            invalidated = true;
            run.latest_preaccept = None;
            run.independent_verdict = None;
            run.decision_packet = None;
            run.verified_credential_sha256 = None;
            run.review_state = ReviewState::InvalidatedByCandidateChange;
            run.decision_state = DecisionState::Pending;
            run.control_state = ControlState::CandidatePendingCheck;
        } else if run.binding.candidate_sha256.is_none() {
            run.review_state = ReviewState::PreacceptPending;
            run.control_state = ControlState::AwaitingPreaccept;
        }
        run.binding.candidate_sha256 = Some(req.candidate_sha256.clone());
        run.candidate_bound_at_sec = Some(now_sec);
        run.diff_summary = Some(req.diff_summary);
        run.main_repo_clean = req.main_repo_clean;
        run.rollback_ref = Some(req.rollback_ref);
        run.unverified_boundaries = req.unverified_boundaries;
        run.worktree_isolated = req.worktree_isolated;
        run.updated_at_sec = now_sec;
        Ok(())
    })?;

    let ev_type = if invalidated {
        "candidate.changed_approval_invalidated"
    } else {
        "candidate.bound"
    };
    let _ = store.record_event(
        run_id,
        &format!("ev_{ev_type}_{now_sec}_{}", &req.candidate_sha256[..8]),
        0,
        updated.binding.clone(),
        ev_type,
        json!({ "candidate_sha256": req.candidate_sha256, "invalidated": invalidated }),
        now_sec,
    );
    Ok(updated)
}

/// Verifies preaccept gate AND real host-locked independent review credential artifact before
/// transitioning to `AwaitingMasterDecision`.
pub fn record_independent_verdict(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    run_id: &str,
    verdict: IndependentVerdict,
    now_sec: u64,
) -> Result<MasterRunRecord, MasterError> {
    store.ensure_writable()?;
    store.ensure_lease_owner(run_id, &registry.owner_id)?;
    let run = store.get_run(run_id)?;
    ensure_active_auth(&run, now_sec)?;
    verify_preaccept_gate(&run)?;

    if verdict.credential_ref.trim().is_empty()
        || !registry
            .independent_review_signers
            .contains(&verdict.reviewer_id)
    {
        return Err(MasterError::Unauthorized(
            "missing or untrusted independent verdict credential".into(),
        ));
    }
    validate_ref_id(&verdict.credential_ref)?;
    validate_binding_match(&run.binding, &verdict.binding, false)?;
    if verdict.binding.epoch != run.binding.epoch {
        return Err(MasterError::Conflict(
            "verdict epoch must exactly match current run epoch".into(),
        ));
    }
    let cred_sha = verify_independent_credential(registry, &run, &verdict, now_sec)?;

    let approved = verdict.approved;
    let packet = approved.then(|| build_decision_packet(&run, registry, Some(cred_sha.clone())));
    store.update_run(run_id, |r| {
        r.verified_credential_sha256 = Some(cred_sha);
        r.independent_verdict = Some(verdict);
        r.decision_packet = packet;
        if approved {
            r.review_state = ReviewState::IndependentApproved;
            r.control_state = ControlState::AwaitingMasterDecision;
            r.decision_state = DecisionState::AwaitingMasterDecision;
            r.blocked_reason = None;
        } else {
            r.review_state = ReviewState::IndependentRejected;
            r.control_state = ControlState::Blocked;
            r.decision_state = DecisionState::Blocked;
            r.blocked_reason = Some("independent review rejected candidate".into());
        }
        r.updated_at_sec = now_sec;
        Ok(())
    })
}

/// Builds the final Master decision packet. `auto_merge` is unconditionally `false`.
#[must_use]
pub fn build_decision_packet(
    run: &MasterRunRecord,
    registry: &TrustedServiceRegistry,
    verified_credential_sha256: Option<String>,
) -> MasterDecisionPacket {
    MasterDecisionPacket {
        binding: run.binding.clone(),
        diff_summary: run
            .diff_summary
            .clone()
            .unwrap_or_else(|| "unavailable".into()),
        main_repo_clean: run.main_repo_clean,
        rollback_ref: run
            .rollback_ref
            .clone()
            .unwrap_or_else(|| run.binding.baseline_commit.clone()),
        unverified_boundaries: run.unverified_boundaries.clone(),
        known_cost_tokens: run.budget.spent_tokens,
        known_cost_micros: run.budget.spent_cost_micros,
        unknown_cost_items: run.budget.unknown_items.clone(),
        verified_credential_sha256,
        enra_advisory: run.enra_advisory.clone(),
        cote_advisory: run.cote_advisory.clone(),
        missing_integrations: registry.missing_integrations(),
        auto_merge: false,
    }
}
