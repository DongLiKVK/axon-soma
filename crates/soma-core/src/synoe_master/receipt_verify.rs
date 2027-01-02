//! Strict verification of host-locked cost-reconciliation artifacts before accounting.
//!
//! Never clears `unknown_cost_present` unless a verified artifact explicitly declares
//! `reconciliation_complete == true`, all pending items are resolved, and `max_total_tokens`
//! is known. Rejects `simulated == true` on `RunSource::SynoeLive`.

use std::collections::BTreeSet;

use serde_json::Value;

use crate::synoe_master::credential_verify::read_host_locked_regular_file;
use crate::synoe_master::engine_requests::LateReceiptRequest;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::strict_json::parse_strict_json;
use crate::synoe_master::types::{MasterError, MasterRunRecord, RunSource};

/// Verified outcome returned after inspecting a cost-reconciliation artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedReconciliation {
    pub artifact_sha256: Option<String>,
    pub verified_resolved_items: Vec<String>,
    pub reconciliation_complete: bool,
}

/// Validates a late-receipt request and (when present) its host-locked reconciliation artifact.
/// Performs ALL checks prior to mutating store state.
pub fn verify_late_receipt_evidence(
    registry: &TrustedServiceRegistry,
    run: &MasterRunRecord,
    req: &LateReceiptRequest,
    now_sec: u64,
) -> Result<VerifiedReconciliation, MasterError> {
    if req.event_id.trim().is_empty() {
        return Err(MasterError::InvalidInput(
            "late receipt event_id must not be empty".into(),
        ));
    }

    let Some(ev_ref) = req.evidence_ref.as_deref() else {
        if !req.resolved_unknown_items.is_empty() {
            return Err(MasterError::Blocked(
                "clearing unknown_items requires a valid host-locked evidence_ref".into(),
            ));
        }
        return Ok(VerifiedReconciliation {
            artifact_sha256: None,
            verified_resolved_items: Vec::new(),
            reconciliation_complete: false,
        });
    };

    let (bytes, sha256) = read_host_locked_regular_file(registry, ev_ref)?;
    let text = std::str::from_utf8(&bytes).map_err(|e| {
        MasterError::Unauthorized(format!("reconciliation artifact is not valid UTF-8: {e}"))
    })?;
    let val = parse_strict_json(text)?;
    let obj = val.as_object().ok_or_else(|| {
        MasterError::Unauthorized("reconciliation artifact must be a JSON object".into())
    })?;

    // 1. Schema / kind check (rejects `{}` and unrelated JSON docs).
    let schema = obj
        .get("kind")
        .or_else(|| obj.get("schema"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(
        schema,
        "synoe.cost_reconciliation" | "synoe.cost-reconciliation/1"
    ) {
        return Err(MasterError::Unauthorized(format!(
            "unsupported reconciliation artifact schema '{schema}'"
        )));
    }

    // 2. Trusted issuer/source check & simulated guard for live runs.
    let issuer = obj
        .get("issuer_id")
        .or_else(|| obj.get("source_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            MasterError::Unauthorized("reconciliation artifact missing issuer_id/source_id".into())
        })?;
    let trusted = registry.trusted_meter_sources.contains(issuer)
        || registry.independent_review_signers.contains(issuer);
    if !trusted {
        return Err(MasterError::Unauthorized(format!(
            "untrusted reconciliation issuer '{issuer}'"
        )));
    }
    if run.source == RunSource::SynoeLive
        && obj.get("simulated").and_then(Value::as_bool) == Some(true)
    {
        return Err(MasterError::Unauthorized(
            "simulated reconciliation artifact rejected for synoe_live run".into(),
        ));
    }

    // 3. Exact run & attempt binding check (support nested `binding` or top-level fields).
    let b_obj = obj.get("binding").and_then(Value::as_object).unwrap_or(obj);
    for (field, expected) in [
        ("project", run.binding.project.as_str()),
        ("goal_id", run.binding.goal_id.as_str()),
        ("run_id", run.binding.run_id.as_str()),
        ("attempt_id", run.binding.attempt_id.as_str()),
    ] {
        let got = b_obj.get(field).and_then(Value::as_str).unwrap_or("");
        if got != expected {
            return Err(MasterError::Conflict(format!(
                "reconciliation artifact {field} mismatch: expected '{expected}', got '{got}'"
            )));
        }
    }
    let doc_epoch = b_obj
        .get("epoch")
        .and_then(Value::as_u64)
        .ok_or_else(|| MasterError::Unauthorized("reconciliation artifact missing epoch".into()))?;
    if doc_epoch != run.binding.epoch {
        return Err(MasterError::Conflict(format!(
            "reconciliation artifact epoch mismatch: expected {}, got {doc_epoch}",
            run.binding.epoch
        )));
    }

    // 4. Event ID and exact amount match.
    let doc_event = obj.get("event_id").and_then(Value::as_str).unwrap_or("");
    if doc_event != req.event_id {
        return Err(MasterError::Conflict(format!(
            "reconciliation artifact event_id mismatch: expected '{}', got '{doc_event}'",
            req.event_id
        )));
    }
    let doc_tokens = obj
        .get("tokens_delta")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            MasterError::Unauthorized("reconciliation artifact missing tokens_delta".into())
        })?;
    let doc_cost = obj
        .get("cost_micros_delta")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            MasterError::Unauthorized("reconciliation artifact missing cost_micros_delta".into())
        })?;
    if doc_tokens != req.tokens_delta || doc_cost != req.cost_micros_delta {
        return Err(MasterError::Conflict(
            "reconciliation artifact amounts do not match late receipt request".into(),
        ));
    }

    // 5. Timeliness check.
    let issued_at = obj
        .get("issued_at_sec")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            MasterError::Unauthorized("reconciliation artifact missing issued_at_sec".into())
        })?;
    if issued_at > now_sec {
        return Err(MasterError::Unauthorized(
            "reconciliation artifact issued_at_sec is in the future".into(),
        ));
    }
    if let Some(exp) = obj.get("expires_at_sec").and_then(Value::as_u64)
        && now_sec >= exp
    {
        return Err(MasterError::Expired(format!(
            "reconciliation artifact expired at {exp} (now={now_sec})"
        )));
    }

    // 6. Pending items check: every requested resolved item must be in both run & artifact.
    let doc_items_arr = obj
        .get("resolved_unknown_items")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            MasterError::Unauthorized(
                "reconciliation artifact missing resolved_unknown_items array".into(),
            )
        })?;
    let doc_items: BTreeSet<String> = doc_items_arr
        .iter()
        .filter_map(Value::as_str)
        .map(String::from)
        .collect();
    if doc_items.len() != doc_items_arr.len() {
        return Err(MasterError::Unauthorized(
            "reconciliation artifact resolved_unknown_items must contain strings".into(),
        ));
    }
    let pending: BTreeSet<&str> = run
        .budget
        .unknown_items
        .iter()
        .map(String::as_str)
        .collect();
    let mut verified_items = Vec::new();
    for item in &req.resolved_unknown_items {
        if !pending.contains(item.as_str()) {
            return Err(MasterError::Conflict(format!(
                "requested resolved item '{item}' is not pending on run"
            )));
        }
        if !doc_items.contains(item) {
            return Err(MasterError::Unauthorized(format!(
                "requested resolved item '{item}' is not attested by reconciliation artifact"
            )));
        }
        verified_items.push(item.clone());
    }

    // 7. Only mark complete when artifact explicitly sets reconciliation_complete == true.
    let doc_complete = obj
        .get("reconciliation_complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(VerifiedReconciliation {
        artifact_sha256: Some(sha256),
        verified_resolved_items: verified_items,
        reconciliation_complete: doc_complete,
    })
}
