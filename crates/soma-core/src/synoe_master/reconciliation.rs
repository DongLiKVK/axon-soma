//! Late-receipt reconciliation (strict artifact verification before atomic dedup & accounting)
//! and read-only `synoe_review` evidence inspection helpers.

use serde_json::{Value, json};

use crate::synoe_master::clients::GovernanceMcpClient;
use crate::synoe_master::engine_requests::LateReceiptRequest;
use crate::synoe_master::receipt_verify::verify_late_receipt_evidence;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::{LateReceiptOutcome, MasterStore};
use crate::synoe_master::types::{
    ControlState, DecisionState, ExecutionState, MasterError, MasterHostStatus, MasterRunRecord,
};
use crate::synoe_master::validation::validate_sha256_hex;

/// Builds host status snapshot without mutating state.
#[must_use]
pub fn build_host_status(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    extra_missing: Vec<String>,
) -> MasterHostStatus {
    let snap = store.snapshot();
    let active_run_count = snap
        .runs
        .values()
        .filter(|r| r.control_state.is_active())
        .count();
    let mut missing = registry.missing_integrations();
    missing.extend(extra_missing);
    let mut extra_diagnostics = std::collections::BTreeMap::new();
    extra_diagnostics.insert("auto_merge".into(), "disabled".into());
    MasterHostStatus {
        delivery_mode: "catch_up_on_open".into(),
        offline_push_supported: false,
        realtime_notifications_supported: false,
        reopen_readonly: snap.reopen_readonly,
        reopen_reason: snap.reopen_reason,
        missing_integrations: missing,
        active_run_count,
        total_run_count: snap.runs.len(),
        pending_notifications: snap.notifications.len(),
        inbox_cursor: snap.inbox_cursor,
        inbox_cursors: snap.inbox_cursors,
        quarantined_inbox_count: snap.quarantined_inbox_items.len(),
        extra_diagnostics,
    }
}

/// Revokes run authorization immediately and transitions to terminal `Stopped`.
pub fn run_revoke_authorization(
    store: &MasterStore,
    run_id: &str,
    reason: &str,
    now_sec: u64,
) -> Result<MasterRunRecord, MasterError> {
    let updated = store.update_run(run_id, |r| {
        r.revoked = true;
        r.revocation_reason = Some(reason.to_string());
        r.control_state = ControlState::Stopped;
        r.execution_state = ExecutionState::Stopped;
        r.decision_state = DecisionState::UserStopped;
        r.blocked_reason = Some(format!("revoked: {reason}"));
        r.updated_at_sec = now_sec;
        Ok(())
    })?;
    store.record_event(
        run_id,
        &format!("ev_revoked_{run_id}_{now_sec}"),
        0,
        updated.binding.clone(),
        "authorization.revoked",
        json!({ "reason": reason }),
        now_sec,
    )?;
    Ok(updated)
}

/// Atomically verifies evidence, deduplicates, and reconciles a late cost receipt.
/// Failed checks perform ZERO mutations in memory or on disk. Never resurrects terminal state.
pub fn run_reconcile_late_receipt(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    run_id: &str,
    req: LateReceiptRequest,
    now_sec: u64,
) -> Result<MasterRunRecord, MasterError> {
    let run = store.get_run(run_id)?;
    if let Some(prior) = store.lookup_reconciled_receipt(run_id, &req)? {
        return match prior {
            LateReceiptOutcome::ExactReplay(replay_run) => Ok(replay_run),
            LateReceiptOutcome::Conflict {
                key,
                existing_digest,
                incoming_digest,
            } => {
                store.record_event(
                    run_id,
                    &req.event_id,
                    0,
                    run.binding.clone(),
                    "receipt.late_conflict",
                    json!({
                        "key": key,
                        "existing_digest": existing_digest,
                        "incoming_digest": incoming_digest,
                    }),
                    now_sec,
                )?;
                Err(MasterError::Conflict(format!(
                    "late receipt '{key}' replayed with conflicting payload"
                )))
            }
            LateReceiptOutcome::Applied(r) => Ok(r),
        };
    }
    let verified = verify_late_receipt_evidence(registry, &run, &req, now_sec)?;

    match store.reconcile_late_receipt_atomic(
        run_id,
        &req,
        &verified.verified_resolved_items,
        verified.reconciliation_complete,
        now_sec,
    )? {
        LateReceiptOutcome::ExactReplay(replay_run) => Ok(replay_run),
        LateReceiptOutcome::Applied(updated) => {
            store.record_event(
                run_id,
                &req.event_id,
                0,
                updated.binding.clone(),
                "receipt.late_reconciled",
                json!({
                    "tokens_delta": req.tokens_delta,
                    "cost_micros_delta": req.cost_micros_delta,
                    "resolved_unknown_items": verified.verified_resolved_items,
                    "reconciliation_complete": verified.reconciliation_complete,
                    "evidence_ref": req.evidence_ref,
                    "artifact_sha256": verified.artifact_sha256,
                }),
                now_sec,
            )?;
            Ok(updated)
        }
        LateReceiptOutcome::Conflict {
            key,
            existing_digest,
            incoming_digest,
        } => {
            store.record_event(
                run_id,
                &req.event_id,
                0,
                run.binding.clone(),
                "receipt.late_conflict",
                json!({
                    "key": key,
                    "existing_digest": existing_digest,
                    "incoming_digest": incoming_digest,
                }),
                now_sec,
            )?;
            Err(MasterError::Conflict(format!(
                "late receipt '{key}' replayed with conflicting payload"
            )))
        }
    }
}

/// Read-only `synoe_review` query distinguishing checked vs awaiting independent review.
pub fn run_inspect_review_evidence<G>(
    registry: &TrustedServiceRegistry,
    project: &str,
    candidate_sha256: &str,
    with_gov: G,
) -> Result<Value, MasterError>
where
    G: FnOnce(
        &dyn Fn(&GovernanceMcpClient) -> Result<Value, MasterError>,
    ) -> Result<Value, MasterError>,
{
    if !registry.authorized_projects.contains_key(project) {
        return Err(MasterError::Unauthorized(format!(
            "project '{project}' not authorized"
        )));
    }
    validate_sha256_hex(candidate_sha256)?;
    let out = with_gov(&|g| g.review(project, candidate_sha256))?;
    let stage = if out
        .get("independent_verdict_issued")
        .and_then(Value::as_bool)
        == Some(true)
    {
        "independent_verdict_present"
    } else if out.get("recommendation").and_then(Value::as_str)
        == Some("ready_for_independent_review")
    {
        "awaiting_independent_review"
    } else {
        "checked"
    };
    Ok(json!({
        "project": project,
        "candidate_sha256": candidate_sha256,
        "review_stage": stage,
        "evidence": out,
    }))
}
