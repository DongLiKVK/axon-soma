//! Atomic late-receipt deduplication and accounting inside `MasterStore`.

use axon_protocol::sha256_hex;
use serde_json::json;

use crate::goal_loop::atomic_write_json;
use crate::synoe_master::engine_requests::LateReceiptRequest;
use crate::synoe_master::inbox_parse::QuarantinedInboxItem;
use crate::synoe_master::store::MasterStore;
use crate::synoe_master::store_state::{MasterPersistedState, ReconciledReceiptEntry};
use crate::synoe_master::types::{MasterError, MasterRunRecord};

impl MasterStore {
    /// Advances `inbox_cursor` monotonically after all real notifications are durably persisted.
    pub fn advance_inbox_cursor(&self, next_cursor: u64) -> Result<(), MasterError> {
        let mut guard = self.inner.lock();
        if next_cursor > guard.inbox_cursor {
            guard.inbox_cursor = next_cursor;
            atomic_write_json(&self.state_path, &*guard)
                .map_err(|e| MasterError::Io(e.to_string()))?;
        }
        Ok(())
    }

    /// Advances an independent per-project inbox cursor monotonically.
    pub fn advance_project_inbox_cursor(
        &self,
        project: &str,
        next_cursor: u64,
    ) -> Result<(), MasterError> {
        let mut guard = self.inner.lock();
        let entry = guard.inbox_cursors.entry(project.into()).or_insert(0);
        if next_cursor > *entry {
            *entry = next_cursor;
            atomic_write_json(&self.state_path, &*guard)
                .map_err(|e| MasterError::Io(e.to_string()))?;
        }
        Ok(())
    }

    /// Appends quarantined inbox items durably without blocking valid items.
    pub fn append_quarantined_inbox_items(
        &self,
        items: Vec<QuarantinedInboxItem>,
    ) -> Result<(), MasterError> {
        if items.is_empty() {
            return Ok(());
        }
        let mut guard = self.inner.lock();
        guard.quarantined_inbox_items.extend(items);
        atomic_write_json(&self.state_path, &*guard).map_err(|e| MasterError::Io(e.to_string()))
    }

    /// Atomically deduplicates and applies a late receipt under one lock and write.
    pub fn reconcile_late_receipt_atomic(
        &self,
        run_id: &str,
        req: &LateReceiptRequest,
        now_sec: u64,
    ) -> Result<LateReceiptOutcome, MasterError> {
        let mut guard = self.inner.lock();
        apply_late_receipt_atomic(&mut guard, &self.state_path, run_id, req, now_sec)
    }
}

/// Outcome of atomically reconciling a late receipt against persisted dedup ledger.
#[derive(Debug, Clone, PartialEq)]
pub enum LateReceiptOutcome {
    Applied(MasterRunRecord),
    ExactReplay(MasterRunRecord),
    Conflict {
        key: String,
        existing_digest: String,
        incoming_digest: String,
    },
}

/// Computes canonical SHA-256 of a late receipt payload.
pub fn late_receipt_payload_sha256(req: &LateReceiptRequest) -> Result<String, MasterError> {
    let mut sorted_items = req.resolved_unknown_items.clone();
    sorted_items.sort();
    let bytes = serde_json::to_vec(&json!({
        "event_id": req.event_id,
        "tokens_delta": req.tokens_delta,
        "cost_micros_delta": req.cost_micros_delta,
        "resolved_unknown_items": sorted_items,
        "evidence_ref": req.evidence_ref,
    }))
    .map_err(|e| MasterError::Serialization(e.to_string()))?;
    Ok(sha256_hex(&bytes))
}

/// Applies late-receipt dedup check and balance update atomically under one lock & write.
pub fn apply_late_receipt_atomic(
    state: &mut MasterPersistedState,
    state_path: &std::path::Path,
    run_id: &str,
    req: &LateReceiptRequest,
    now_sec: u64,
) -> Result<LateReceiptOutcome, MasterError> {
    let payload_sha = late_receipt_payload_sha256(req)?;
    let key = format!("{run_id}::{}", req.event_id);

    if !state.runs.contains_key(run_id) {
        return Err(MasterError::NotFound(format!("run not found: {run_id}")));
    }
    if let Some(existing) = state.reconciled_receipts.get(&key) {
        if existing.payload_sha256 == payload_sha {
            let run = state.runs[run_id].clone();
            return Ok(LateReceiptOutcome::ExactReplay(run));
        }
        return Ok(LateReceiptOutcome::Conflict {
            key,
            existing_digest: existing.payload_sha256.clone(),
            incoming_digest: payload_sha,
        });
    }

    let rec = state
        .runs
        .get_mut(run_id)
        .ok_or_else(|| MasterError::NotFound(format!("run not found: {run_id}")))?;
    // Strictly preserve control_state / execution_state / decision_state (no resurrection).
    rec.budget.spent_tokens = rec.budget.spent_tokens.saturating_add(req.tokens_delta);
    rec.budget.spent_cost_micros = rec
        .budget
        .spent_cost_micros
        .saturating_add(req.cost_micros_delta);
    for item in &req.resolved_unknown_items {
        rec.budget.unknown_items.retain(|u| u != item);
    }
    if rec.budget.unknown_items.is_empty() && rec.budget.max_total_tokens.is_some() {
        rec.budget.unknown_cost_present = false;
    }
    rec.updated_at_sec = now_sec;
    let updated = rec.clone();

    state.reconciled_receipts.insert(
        key,
        ReconciledReceiptEntry {
            payload_sha256: payload_sha,
            tokens_delta: req.tokens_delta,
            cost_micros_delta: req.cost_micros_delta,
            evidence_ref: req.evidence_ref.clone(),
            reconciled_at_sec: now_sec,
        },
    );
    atomic_write_json(state_path, state).map_err(|e| MasterError::Io(e.to_string()))?;
    Ok(LateReceiptOutcome::Applied(updated))
}
