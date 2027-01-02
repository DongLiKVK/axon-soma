//! Late-receipt reconciliation (atomic dedup + regular-file evidence gate) and
//! read-only `synoe_review` evidence inspection helpers for [`crate::synoe_master::SynoeMasterHost`].

use serde_json::{Value, json};

use crate::synoe_master::clients::GovernanceMcpClient;
use crate::synoe_master::credential_verify::read_host_locked_regular_file;
use crate::synoe_master::engine_requests::LateReceiptRequest;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::store::{LateReceiptOutcome, MasterStore};
use crate::synoe_master::types::{MasterError, MasterRunRecord};
use crate::synoe_master::validation::validate_sha256_hex;

/// Atomically deduplicates and reconciles a late cost receipt (never resurrects terminal state).
pub fn run_reconcile_late_receipt(
    store: &MasterStore,
    registry: &TrustedServiceRegistry,
    run_id: &str,
    req: LateReceiptRequest,
    now_sec: u64,
) -> Result<MasterRunRecord, MasterError> {
    if req.event_id.trim().is_empty() {
        return Err(MasterError::InvalidInput(
            "late receipt event_id must not be empty".into(),
        ));
    }
    if !req.resolved_unknown_items.is_empty() {
        let ev_ref = req.evidence_ref.as_deref().ok_or_else(|| {
            MasterError::Blocked(
                "clearing unknown_items requires a valid host-locked evidence_ref".into(),
            )
        })?;
        let _ = read_host_locked_regular_file(registry, ev_ref)?;
    }
    match store.reconcile_late_receipt_atomic(run_id, &req, now_sec)? {
        LateReceiptOutcome::ExactReplay(run) => Ok(run),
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
                    "resolved_unknown_items": req.resolved_unknown_items,
                    "evidence_ref": req.evidence_ref,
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
            let run = store.get_run(run_id)?;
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
