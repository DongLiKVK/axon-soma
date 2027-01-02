//! Strict verification of host-locked cost-reconciliation artifacts before accounting.
//!
//! Never clears `unknown_cost_present` unless a verified artifact explicitly declares
//! `reconciliation_complete == true`, all pending items are resolved, and `max_total_tokens`
//! is known. Enforces explicit 7-field `binding`, `trusted_meter_sources`-only issuers,
//! anti-simulation flags on `RunSource::SynoeLive`, strict JSON types, exact resolved-item
//! set equality, and blocks evidence/unfreeze attempts on revoked or stopped runs.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::synoe_master::credential_verify::read_host_locked_regular_file;
use crate::synoe_master::engine_requests::LateReceiptRequest;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::strict_json::parse_strict_json;
use crate::synoe_master::types::{ControlState, MasterError, MasterRunRecord, RunSource};

/// Verified outcome returned after inspecting a cost-reconciliation artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedReconciliation {
    pub artifact_sha256: Option<String>,
    pub verified_resolved_items: Vec<String>,
    pub reconciliation_complete: bool,
}

fn is_valid_commit_sha40(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn require_strict_u64(obj: &Map<String, Value>, field: &str) -> Result<u64, MasterError> {
    obj.get(field).and_then(Value::as_u64).ok_or_else(|| {
        MasterError::Unauthorized(format!(
            "reconciliation artifact field '{field}' must be present and an unsigned integer"
        ))
    })
}

fn verify_binding_object(
    registry: &TrustedServiceRegistry,
    run: &MasterRunRecord,
    obj: &Map<String, Value>,
) -> Result<(), MasterError> {
    let b_obj = obj
        .get("binding")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            MasterError::Unauthorized(
                "reconciliation artifact must contain an explicit 'binding' object".into(),
            )
        })?;

    for (field, expected) in [
        ("project", run.binding.project.as_str()),
        ("goal_id", run.binding.goal_id.as_str()),
        ("run_id", run.binding.run_id.as_str()),
        ("attempt_id", run.binding.attempt_id.as_str()),
    ] {
        let got = b_obj.get(field).and_then(Value::as_str).ok_or_else(|| {
            MasterError::Unauthorized(format!(
                "reconciliation artifact binding.{field} must be a string"
            ))
        })?;
        if got != expected {
            return Err(MasterError::Conflict(format!(
                "reconciliation artifact {field} mismatch: expected '{expected}', got '{got}'"
            )));
        }
    }

    let doc_epoch = require_strict_u64(b_obj, "epoch").map_err(|_| {
        MasterError::Unauthorized("reconciliation artifact binding.epoch must be a u64".into())
    })?;
    if doc_epoch != run.binding.epoch {
        return Err(MasterError::Conflict(format!(
            "reconciliation artifact epoch mismatch: expected {}, got {doc_epoch}",
            run.binding.epoch
        )));
    }

    let doc_baseline = b_obj
        .get("baseline_commit")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            MasterError::Unauthorized(
                "reconciliation artifact binding.baseline_commit must be a string".into(),
            )
        })?;
    if !is_valid_commit_sha40(doc_baseline) {
        return Err(MasterError::Unauthorized(
            "reconciliation artifact binding.baseline_commit must be a 40-char lowercase hex SHA"
                .into(),
        ));
    }
    if doc_baseline != run.binding.baseline_commit {
        return Err(MasterError::Conflict(format!(
            "reconciliation artifact baseline_commit mismatch: expected '{}', got '{doc_baseline}'",
            run.binding.baseline_commit
        )));
    }
    let auth_proj = registry
        .authorized_projects
        .get(&run.binding.project)
        .ok_or_else(|| {
            MasterError::Unauthorized(format!(
                "project '{}' is not authorized in registry",
                run.binding.project
            ))
        })?;
    if doc_baseline != auth_proj.baseline_commit {
        return Err(MasterError::Conflict(format!(
            "reconciliation artifact baseline_commit does not match registry for project '{}'",
            run.binding.project
        )));
    }

    let cand_val = b_obj.get("candidate_sha256").ok_or_else(|| {
        MasterError::Unauthorized(
            "reconciliation artifact binding.candidate_sha256 must be explicitly present".into(),
        )
    })?;
    match (&run.binding.candidate_sha256, cand_val) {
        (Some(expected), Value::String(got)) => {
            if got != expected {
                return Err(MasterError::Conflict(format!(
                    "reconciliation artifact candidate_sha256 mismatch: expected '{expected}', got '{got}'"
                )));
            }
        }
        (Some(_), _) => {
            return Err(MasterError::Unauthorized(
                "reconciliation artifact binding.candidate_sha256 must be a string matching the bound candidate".into(),
            ));
        }
        (None, Value::Null) => {}
        (None, Value::String(got)) => {
            return Err(MasterError::Conflict(format!(
                "reconciliation artifact candidate_sha256 mismatch: expected null, got '{got}'"
            )));
        }
        (None, _) => {
            return Err(MasterError::Unauthorized(
                "reconciliation artifact binding.candidate_sha256 must be null for unbound run"
                    .into(),
            ));
        }
    }

    Ok(())
}

fn verify_anti_simulation(obj: &Map<String, Value>, source: RunSource) -> Result<(), MasterError> {
    if source != RunSource::SynoeLive {
        return Ok(());
    }
    for flag in [
        "simulated",
        "simulation_only",
        "synthetic",
        "dry_run",
        "fixture",
    ] {
        if let Some(val) = obj.get(flag) {
            match val.as_bool() {
                Some(false) => {}
                Some(true) => {
                    return Err(MasterError::Unauthorized(format!(
                        "simulated reconciliation artifact rejected for synoe_live run ({flag}=true)"
                    )));
                }
                None => {
                    return Err(MasterError::Unauthorized(format!(
                        "reconciliation artifact field '{flag}' must be a boolean for synoe_live run"
                    )));
                }
            }
        }
    }
    for mode_key in ["execution_source", "source_mode"] {
        if let Some(val) = obj.get(mode_key) {
            let mode = val.as_str().ok_or_else(|| {
                MasterError::Unauthorized(format!(
                    "reconciliation artifact field '{mode_key}' must be a string"
                ))
            })?;
            if mode != "synoe_live" {
                return Err(MasterError::Unauthorized(format!(
                    "reconciliation artifact {mode_key}='{mode}' rejected for synoe_live run"
                )));
            }
        }
    }
    Ok(())
}

fn parse_unique_nonempty_items(
    raw_items: &[String],
    label: &str,
) -> Result<BTreeSet<String>, MasterError> {
    if raw_items.is_empty() {
        return Err(MasterError::Unauthorized(format!(
            "{label} must be a non-empty array of strings"
        )));
    }
    let mut set = BTreeSet::new();
    for item in raw_items {
        if item.trim().is_empty() {
            return Err(MasterError::Unauthorized(format!(
                "{label} must not contain empty or whitespace-only items"
            )));
        }
        if !set.insert(item.clone()) {
            return Err(MasterError::Unauthorized(format!(
                "{label} must not contain duplicate item '{item}'"
            )));
        }
    }
    Ok(set)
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

    let is_terminal = run.revoked || run.control_state == ControlState::Stopped;
    if is_terminal && (req.evidence_ref.is_some() || !req.resolved_unknown_items.is_empty()) {
        return Err(MasterError::Blocked(
            "revoked or stopped run cannot apply reconciliation evidence or clear unknown items"
                .into(),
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
    let schema = match (obj.get("kind"), obj.get("schema")) {
        (Some(k), Some(s)) => {
            let ks = k.as_str().ok_or_else(|| {
                MasterError::Unauthorized("reconciliation artifact kind must be a string".into())
            })?;
            let ss = s.as_str().ok_or_else(|| {
                MasterError::Unauthorized("reconciliation artifact schema must be a string".into())
            })?;
            if ks != ss {
                return Err(MasterError::Unauthorized(
                    "reconciliation artifact kind and schema must match".into(),
                ));
            }
            ks
        }
        (Some(k), None) => k.as_str().ok_or_else(|| {
            MasterError::Unauthorized("reconciliation artifact kind must be a string".into())
        })?,
        (None, Some(s)) => s.as_str().ok_or_else(|| {
            MasterError::Unauthorized("reconciliation artifact schema must be a string".into())
        })?,
        (None, None) => "",
    };
    if !matches!(
        schema,
        "synoe.cost_reconciliation" | "synoe.cost-reconciliation/1"
    ) {
        return Err(MasterError::Unauthorized(format!(
            "unsupported reconciliation artifact schema '{schema}'"
        )));
    }

    // 2. Trusted meter source ONLY (never accept independent_review_signers) & anti-simulation.
    let issuer = match (obj.get("issuer_id"), obj.get("source_id")) {
        (Some(i), Some(s)) => {
            let is = i.as_str().map(str::trim).unwrap_or("");
            let ss = s.as_str().map(str::trim).unwrap_or("");
            if is.is_empty() || is != ss {
                return Err(MasterError::Unauthorized(
                    "reconciliation artifact issuer_id and source_id mismatch or invalid".into(),
                ));
            }
            is
        }
        (Some(i), None) => i.as_str().map(str::trim).unwrap_or(""),
        (None, Some(s)) => s.as_str().map(str::trim).unwrap_or(""),
        (None, None) => "",
    };
    if issuer.is_empty() {
        return Err(MasterError::Unauthorized(
            "reconciliation artifact missing issuer_id/source_id".into(),
        ));
    }
    if !registry.trusted_meter_sources.contains(issuer) {
        return Err(MasterError::Unauthorized(format!(
            "untrusted reconciliation meter source '{issuer}'"
        )));
    }
    verify_anti_simulation(obj, run.source)?;

    // 3. Explicit top-level `binding` object with all 7 fields strictly verified.
    verify_binding_object(registry, run, obj)?;

    // 4. Event ID and exact strict-u64 amount match.
    let doc_event = obj.get("event_id").and_then(Value::as_str).ok_or_else(|| {
        MasterError::Unauthorized("reconciliation artifact event_id must be a string".into())
    })?;
    if doc_event != req.event_id {
        return Err(MasterError::Conflict(format!(
            "reconciliation artifact event_id mismatch: expected '{}', got '{doc_event}'",
            req.event_id
        )));
    }
    let doc_tokens = require_strict_u64(obj, "tokens_delta")?;
    let doc_cost = require_strict_u64(obj, "cost_micros_delta")?;
    if doc_tokens != req.tokens_delta || doc_cost != req.cost_micros_delta {
        return Err(MasterError::Conflict(
            "reconciliation artifact amounts do not match late receipt request".into(),
        ));
    }

    // 5. Strict timeliness check: issued_at_sec and expires_at_sec are mandatory strict u64.
    let issued_at = require_strict_u64(obj, "issued_at_sec")?;
    if issued_at > now_sec {
        return Err(MasterError::Unauthorized(
            "reconciliation artifact issued_at_sec is in the future".into(),
        ));
    }
    let exp = require_strict_u64(obj, "expires_at_sec")?;
    if now_sec >= exp {
        return Err(MasterError::Expired(format!(
            "reconciliation artifact expired at {exp} (now={now_sec})"
        )));
    }

    // 6. Pending items check: doc and req must be deduplicated non-empty string arrays,
    //    exact set equality (`doc_items == req_items`), and every item pending on the run.
    let doc_items_arr = obj
        .get("resolved_unknown_items")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            MasterError::Unauthorized(
                "reconciliation artifact missing resolved_unknown_items array".into(),
            )
        })?;
    let mut doc_raw = Vec::with_capacity(doc_items_arr.len());
    for entry in doc_items_arr {
        let s = entry.as_str().ok_or_else(|| {
            MasterError::Unauthorized(
                "reconciliation artifact resolved_unknown_items must contain strings".into(),
            )
        })?;
        doc_raw.push(s.to_string());
    }
    let doc_items = parse_unique_nonempty_items(&doc_raw, "artifact resolved_unknown_items")?;
    let req_items = parse_unique_nonempty_items(
        &req.resolved_unknown_items,
        "request resolved_unknown_items",
    )?;
    if doc_items != req_items {
        return Err(MasterError::Conflict(format!(
            "resolved_unknown_items mismatch between artifact {doc_items:?} and request {req_items:?}"
        )));
    }
    let pending: BTreeSet<&str> = run
        .budget
        .unknown_items
        .iter()
        .map(String::as_str)
        .collect();
    for item in &req_items {
        if !pending.contains(item.as_str()) {
            return Err(MasterError::Conflict(format!(
                "requested resolved item '{item}' is not pending on run"
            )));
        }
    }

    // 7. Strict optional boolean for reconciliation_complete (defaults to false).
    let doc_complete = match obj.get("reconciliation_complete") {
        None => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            MasterError::Unauthorized(
                "reconciliation artifact reconciliation_complete must be a boolean".into(),
            )
        })?,
    };
    Ok(VerifiedReconciliation {
        artifact_sha256: Some(sha256),
        verified_resolved_items: req.resolved_unknown_items.clone(),
        reconciliation_complete: doc_complete,
    })
}
