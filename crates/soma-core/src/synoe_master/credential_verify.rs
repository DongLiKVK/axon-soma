//! Independent review credential artifact verification and pre-acceptance gate checks.
//!
//! Never accepts a bare `approved` boolean or `preaccept-v1-draft` report as an independent
//! verdict. Verifies host-locked regular file existence, SHA-256 integrity, signer trust and
//! independence, timestamps/expiration, exact 7-field binding match, and zero observation gaps.

use std::fs;
use std::path::Path;

use axon_protocol::sha256_hex;
use serde_json::Value;

use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::strict_json::parse_strict_json;
use crate::synoe_master::types::{
    IndependentVerdict, MasterError, MasterRunRecord, ReviewState, RunBinding,
};
use crate::synoe_master::validation::{validate_binding_match, validate_sha256_hex};

/// Resolves a host-locked `ref_id` to a regular non-symlink file and returns `(raw_bytes, sha256)`.
pub fn read_host_locked_regular_file(
    registry: &TrustedServiceRegistry,
    ref_id: &str,
) -> Result<(Vec<u8>, String), MasterError> {
    let raw_path = registry.resolve_ref(ref_id)?;
    let path = Path::new(raw_path);
    let meta = fs::symlink_metadata(path).map_err(|e| {
        MasterError::Unauthorized(format!("referenced artifact '{ref_id}' inaccessible: {e}"))
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(MasterError::Unauthorized(format!(
            "referenced artifact '{ref_id}' must be a regular non-symlink file"
        )));
    }
    let bytes = fs::read(path).map_err(|e| {
        MasterError::Unauthorized(format!(
            "failed to read referenced artifact '{ref_id}': {e}"
        ))
    })?;
    let digest = sha256_hex(&bytes);
    Ok((bytes, digest))
}

/// Ensures pre-acceptance succeeded with `ready_for_independent_review` before verdict recording.
pub fn verify_preaccept_gate(run: &MasterRunRecord) -> Result<(), MasterError> {
    if run.binding.candidate_sha256.is_none() {
        return Err(MasterError::Blocked(
            "cannot record verdict without bound candidate_sha256".into(),
        ));
    }
    if !run.worktree_isolated {
        return Err(MasterError::Blocked(
            "independent verdict requires isolated worktree verification".into(),
        ));
    }
    if run.review_state != ReviewState::AwaitingIndependentReview {
        return Err(MasterError::Blocked(format!(
            "run review_state {:?} is not awaiting_independent_review",
            run.review_state
        )));
    }
    let pre = run.latest_preaccept.as_ref().ok_or_else(|| {
        MasterError::Blocked("missing preaccept report prior to independent verdict".into())
    })?;
    if pre.get("recommendation").and_then(Value::as_str) != Some("ready_for_independent_review") {
        return Err(MasterError::Blocked(
            "latest preaccept recommendation is not ready_for_independent_review".into(),
        ));
    }
    if pre
        .get("independent_verdict_issued")
        .and_then(Value::as_bool)
        != Some(false)
    {
        return Err(MasterError::Unauthorized(
            "preaccept report must have independent_verdict_issued=false".into(),
        ));
    }
    Ok(())
}

/// Verifies the independent review credential artifact on disk and returns its lowercase SHA-256.
pub fn verify_independent_credential(
    registry: &TrustedServiceRegistry,
    run: &MasterRunRecord,
    verdict: &IndependentVerdict,
    now_sec: u64,
) -> Result<String, MasterError> {
    let (bytes, actual_sha) = read_host_locked_regular_file(registry, &verdict.credential_ref)?;
    if let Some(expected_sha) = &verdict.credential_sha256 {
        validate_sha256_hex(expected_sha)?;
        if expected_sha != &actual_sha {
            return Err(MasterError::Unauthorized(
                "credential_sha256 mismatch with artifact raw bytes".into(),
            ));
        }
    }
    let text = std::str::from_utf8(&bytes).map_err(|e| {
        MasterError::Unauthorized(format!("credential artifact is not valid UTF-8: {e}"))
    })?;
    let val = parse_strict_json(text)?;
    let obj = val.as_object().ok_or_else(|| {
        MasterError::Unauthorized("credential artifact must be a JSON object".into())
    })?;

    if obj.get("kind").and_then(Value::as_str) != Some("lydi.review_verdict") {
        return Err(MasterError::Unauthorized(
            "credential artifact kind must be 'lydi.review_verdict'".into(),
        ));
    }
    if obj
        .get("independent_verdict_issued")
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err(MasterError::Unauthorized(
            "credential artifact must set independent_verdict_issued=true".into(),
        ));
    }

    let doc_reviewer = obj
        .get("reviewer_id")
        .and_then(Value::as_str)
        .ok_or_else(|| MasterError::Unauthorized("credential missing reviewer_id".into()))?;
    if doc_reviewer != verdict.reviewer_id {
        return Err(MasterError::Unauthorized(
            "credential reviewer_id mismatch with verdict".into(),
        ));
    }
    if !registry.independent_review_signers.contains(doc_reviewer) {
        return Err(MasterError::Unauthorized(format!(
            "untrusted independent reviewer '{doc_reviewer}'"
        )));
    }
    if doc_reviewer == registry.owner_id {
        return Err(MasterError::Unauthorized(
            "self-review forbidden: reviewer_id equals host owner_id".into(),
        ));
    }
    if let Some(run_exec) = &run.executor_id
        && doc_reviewer == run_exec
    {
        return Err(MasterError::Unauthorized(
            "self-review forbidden: reviewer_id equals run executor_id".into(),
        ));
    }
    if let Some(doc_exec) = obj.get("executor_id").and_then(Value::as_str)
        && doc_reviewer == doc_exec
    {
        return Err(MasterError::Unauthorized(
            "self-review forbidden: reviewer_id equals credential executor_id".into(),
        ));
    }

    let doc_issued = obj
        .get("issued_at_sec")
        .and_then(Value::as_u64)
        .ok_or_else(|| MasterError::Unauthorized("credential missing issued_at_sec".into()))?;
    if doc_issued != verdict.issued_at_sec {
        return Err(MasterError::Unauthorized(
            "credential issued_at_sec mismatch with verdict".into(),
        ));
    }
    if doc_issued > now_sec {
        return Err(MasterError::Unauthorized(
            "credential issued_at_sec is in the future".into(),
        ));
    }
    let doc_expires = obj
        .get("expires_at_sec")
        .and_then(Value::as_u64)
        .ok_or_else(|| MasterError::Unauthorized("credential missing expires_at_sec".into()))?;
    if now_sec >= doc_expires {
        return Err(MasterError::Expired(format!(
            "independent review credential expired at {doc_expires} (now={now_sec})"
        )));
    }
    if let Some(bound_at) = run.candidate_bound_at_sec
        && doc_issued < bound_at
    {
        return Err(MasterError::Unauthorized(format!(
            "stale credential issued at {doc_issued} before candidate bound at {bound_at}"
        )));
    }

    let doc_binding_val = obj
        .get("binding")
        .cloned()
        .ok_or_else(|| MasterError::Unauthorized("credential missing binding object".into()))?;
    let doc_binding: RunBinding = serde_json::from_value(doc_binding_val).map_err(|e| {
        MasterError::Unauthorized(format!("credential binding schema invalid: {e}"))
    })?;
    validate_binding_match(&run.binding, &doc_binding, false)?;
    if doc_binding.epoch != run.binding.epoch {
        return Err(MasterError::Conflict(
            "credential binding epoch must exactly match current run epoch".into(),
        ));
    }

    let doc_gaps = obj
        .get("observation_gaps")
        .and_then(Value::as_u64)
        .ok_or_else(|| MasterError::Unauthorized("credential missing observation_gaps".into()))?;
    if doc_gaps > 0 || verdict.observation_gaps > 0 || run.observation_gaps > 0 {
        return Err(MasterError::Blocked(format!(
            "observation gaps block awaiting_master_decision (run={}, verdict={}, doc={doc_gaps})",
            run.observation_gaps, verdict.observation_gaps
        )));
    }

    let doc_verdict = obj
        .get("verdict")
        .and_then(Value::as_str)
        .ok_or_else(|| MasterError::Unauthorized("credential missing explicit verdict".into()))?;
    let expected = if verdict.approved {
        "approved"
    } else {
        "rejected"
    };
    if doc_verdict != expected {
        return Err(MasterError::Unauthorized(format!(
            "credential verdict '{doc_verdict}' does not match request '{expected}'"
        )));
    }

    Ok(actual_sha)
}
