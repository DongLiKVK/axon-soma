//! Applies `axon.handoff/1` 6-state outcomes and usage floor metadata onto `MasterRunRecord`.

use crate::synoe_master::axon_receipt::{AxonHandoffOutcome, AxonReceiptMeta};
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::types::{
    ControlState, DecisionState, ExecutionState, MasterError, MasterRunRecord,
};

/// Transitions run state according to an `axon.handoff/1` receipt outcome.
pub fn apply_handoff_outcome(
    store: &MasterStore,
    run_id: &str,
    outcome: AxonHandoffOutcome,
    now_sec: u64,
) -> Result<(&'static str, Vec<String>, u64, MasterRunRecord), MasterError> {
    let (state_str, jids, u) = match outcome {
        AxonHandoffOutcome::Accepted { job_id, meta } => {
            let u = store.update_run(run_id, |r| {
                r.external_job_id = Some(job_id.clone());
                r.control_state = ControlState::Running;
                r.execution_state = ExecutionState::Running;
                apply_receipt_meta(r, &meta, false);
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            ("accepted", vec![job_id], u)
        }
        AxonHandoffOutcome::Running { job_id, meta } => {
            let jids = job_id.clone().into_iter().collect();
            let u = store.update_run(run_id, |r| {
                if job_id.is_some() {
                    r.external_job_id = job_id;
                }
                r.control_state = ControlState::Running;
                r.execution_state = ExecutionState::Running;
                apply_receipt_meta(r, &meta, false);
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            ("running", jids, u)
        }
        AxonHandoffOutcome::DispatchUnknown {
            job_id,
            diagnostic,
            meta,
        } => {
            let jids = job_id.clone().into_iter().collect();
            let u = store.update_run(run_id, |r| {
                if job_id.is_some() {
                    r.external_job_id = job_id;
                }
                r.control_state = ControlState::PausedReconciliation;
                r.execution_state = ExecutionState::DispatchUnknown;
                r.decision_state = DecisionState::Blocked;
                r.blocked_reason = Some(diagnostic);
                apply_receipt_meta(r, &meta, false);
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            ("dispatch_unknown", jids, u)
        }
        AxonHandoffOutcome::CompletedUnverified { job_id, meta } => {
            let jids = job_id.into_iter().collect();
            let u = store.update_run(run_id, |r| {
                r.control_state = ControlState::CompletedUnverified;
                r.execution_state = ExecutionState::ExecutionTerminal;
                r.budget.reserved_tokens = 0;
                apply_receipt_meta(r, &meta, true);
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            ("completed_unverified", jids, u)
        }
        AxonHandoffOutcome::TerminalFailed { job_id, meta } => {
            let jids = job_id.into_iter().collect();
            let u = store.update_run(run_id, |r| {
                r.control_state = ControlState::Blocked;
                r.execution_state = ExecutionState::Failed;
                r.decision_state = DecisionState::Blocked;
                r.budget.reserved_tokens = 0;
                apply_receipt_meta(r, &meta, true);
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            ("failed", jids, u)
        }
        AxonHandoffOutcome::TerminalStopped { job_id, meta } => {
            let jids = job_id.into_iter().collect();
            let u = store.update_run(run_id, |r| {
                r.control_state = ControlState::Stopped;
                r.execution_state = ExecutionState::Stopped;
                r.decision_state = DecisionState::UserStopped;
                r.budget.reserved_tokens = 0;
                apply_receipt_meta(r, &meta, true);
                r.updated_at_sec = now_sec;
                Ok(())
            })?;
            ("stopped", jids, u)
        }
    };
    let spent = u.budget.spent_tokens;
    Ok((state_str, jids, spent, u))
}

/// Applies `axon.handoff/1` usage floor and degradation metadata without inventing total cost.
pub fn apply_receipt_meta(
    run: &mut MasterRunRecord,
    meta: &AxonReceiptMeta,
    clear_reservation: bool,
) {
    run.budget.spent_tokens = run.budget.spent_tokens.max(meta.known_spent_floor);
    if !clear_reservation && meta.reserved_tokens > 0 {
        run.budget.reserved_tokens = run.budget.reserved_tokens.max(meta.reserved_tokens);
    }
    if meta.has_unknown_cost() {
        run.budget.unknown_cost_present = true;
        let reason = meta.unknown_reason.as_deref().unwrap_or("cost_unknown");
        let item = format!(
            "axon_receipt:{reason}:{}:{}",
            run.binding.run_id, run.binding.attempt_id
        );
        if !run.budget.unknown_items.contains(&item) {
            run.budget.unknown_items.push(item);
        }
    }
    if meta.observation_degraded {
        run.observation_gaps = run.observation_gaps.saturating_add(1);
    }
    if let Some(m) = meta.executor_models.first() {
        run.executor_id = Some(m.clone());
    }
}
