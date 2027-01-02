//! Strict identifier, binding, whitelist, `axon_phase` intent, and adapter response validators.

use axon_protocol::sha256_hex;
use serde_json::{Map, Value};

use crate::synoe_master::strict_json::parse_strict_json;
use crate::synoe_master::types::{AdapterStatus, MasterError, RunBinding, ServiceAdapterResponse};

/// Allowlisted local service adapter operations.
pub const ALLOWED_ADAPTER_OPS: &[&str] = &[
    "plan",
    "replan",
    "preaccept",
    "remember",
    "recall",
    "cost_report",
    "select",
];

/// Allowlisted keys for `synoe_submit` requests (matches Governance contract strictly).
pub const ALLOWED_SYNOE_SUBMIT_FIELDS: &[&str] = &[
    "mode",
    "project",
    "goal_id",
    "idempotency_key",
    "goal",
    "acceptance_criteria",
    "context_ids",
    "write_ids",
    "max_total_tokens",
    "max_retries",
    "expected_head",
    "preview_request_sha256",
];

/// Rejects any field name in `obj` not listed in `allowed`.
pub fn reject_unknown_fields(
    obj: &Map<String, Value>,
    allowed: &[&str],
    context: &str,
) -> Result<(), MasterError> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(MasterError::InvalidInput(format!(
                "{context}: unknown field '{key}'"
            )));
        }
    }
    Ok(())
}

/// Validates cross-layer `goal_id`: 2-64 chars, first `[A-Za-z0-9]`, rest `[A-Za-z0-9_-]`.
pub fn validate_goal_id(goal_id: &str) -> Result<(), MasterError> {
    let b = goal_id.as_bytes();
    if !(2..=64).contains(&b.len()) || !b[0].is_ascii_alphanumeric() {
        return Err(MasterError::InvalidInput(
            "invalid goal_id length/prefix".into(),
        ));
    }
    if !b[1..]
        .iter()
        .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
    {
        return Err(MasterError::InvalidInput(
            "goal_id contains invalid characters".into(),
        ));
    }
    Ok(())
}

/// Validates `run_id`: `"run_"` prefix + 4-60 chars, first after prefix `[A-Za-z0-9]`, rest `[A-Za-z0-9_-]`.
pub fn validate_run_id(run_id: &str) -> Result<(), MasterError> {
    let Some(suffix) = run_id.strip_prefix("run_") else {
        return Err(MasterError::InvalidInput(
            "run_id must start with 'run_'".into(),
        ));
    };
    let b = suffix.as_bytes();
    if !(4..=60).contains(&b.len()) || !b[0].is_ascii_alphanumeric() {
        return Err(MasterError::InvalidInput(
            "invalid run_id suffix length/prefix".into(),
        ));
    }
    if !b[1..]
        .iter()
        .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
    {
        return Err(MasterError::InvalidInput(
            "run_id suffix contains invalid characters".into(),
        ));
    }
    Ok(())
}

/// Validates `attempt_id` contains only safe identifier characters.
pub fn validate_attempt_id(attempt_id: &str) -> Result<(), MasterError> {
    let b = attempt_id.as_bytes();
    if b.is_empty()
        || b.len() > 32
        || !b
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
    {
        return Err(MasterError::InvalidInput("invalid attempt_id".into()));
    }
    Ok(())
}

/// Validates a lowercase 64-character SHA-256 hex digest.
pub fn validate_sha256_hex(hex: &str) -> Result<(), MasterError> {
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(MasterError::InvalidInput(
            "digest must be lowercase 64-char hex SHA-256".into(),
        ));
    }
    Ok(())
}

/// Validates a host-locked reference ID; rejects paths, URLs, whitespace, and command chars.
pub fn validate_ref_id(ref_id: &str) -> Result<(), MasterError> {
    if ref_id.is_empty() || ref_id.len() > 128 {
        return Err(MasterError::InvalidInput(
            "ref_id length must be 1..=128".into(),
        ));
    }
    if ref_id.contains("..")
        || ref_id.contains("://")
        || ref_id.contains('/')
        || ref_id.contains('\\')
        || ref_id.contains(':')
    {
        return Err(MasterError::InvalidInput(format!(
            "ref_id '{ref_id}' contains forbidden path/URL characters"
        )));
    }
    if !ref_id
        .bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
    {
        return Err(MasterError::InvalidInput(format!(
            "ref_id '{ref_id}' contains forbidden whitespace or command characters"
        )));
    }
    Ok(())
}

/// Validates an adapter operation against the strict allowlist.
pub fn validate_adapter_op(op: &str) -> Result<(), MasterError> {
    if !ALLOWED_ADAPTER_OPS.contains(&op) {
        return Err(MasterError::InvalidInput(format!(
            "unknown adapter op '{op}'"
        )));
    }
    Ok(())
}

/// Verifies `incoming` binding matches `expected` before any cache write or cursor advance.
pub fn validate_binding_match(
    expected: &RunBinding,
    incoming: &RunBinding,
    allow_candidate_change: bool,
) -> Result<(), MasterError> {
    if incoming.project != expected.project {
        return Err(MasterError::Conflict(format!(
            "binding project mismatch: expected '{}', got '{}'",
            expected.project, incoming.project
        )));
    }
    if incoming.goal_id != expected.goal_id {
        return Err(MasterError::Conflict("binding goal_id mismatch".into()));
    }
    if incoming.run_id != expected.run_id {
        return Err(MasterError::Conflict("binding run_id mismatch".into()));
    }
    if incoming.attempt_id != expected.attempt_id {
        return Err(MasterError::Conflict("binding attempt_id mismatch".into()));
    }
    if incoming.epoch < expected.epoch {
        return Err(MasterError::Conflict(format!(
            "stale binding epoch: expected >= {}, got {}",
            expected.epoch, incoming.epoch
        )));
    }
    if incoming.baseline_commit != expected.baseline_commit {
        return Err(MasterError::Conflict(
            "binding baseline_commit mismatch".into(),
        ));
    }
    if !allow_candidate_change && incoming.candidate_sha256 != expected.candidate_sha256 {
        return Err(MasterError::Conflict(
            "binding candidate_sha256 mismatch".into(),
        ));
    }
    Ok(())
}

/// Validates a `synoe_submit` payload against the strict whitelist and returns canonical `request_sha256`.
pub fn validate_synoe_submit_whitelist(payload: &Value) -> Result<String, MasterError> {
    let obj = payload
        .as_object()
        .ok_or_else(|| MasterError::InvalidInput("synoe_submit payload must be object".into()))?;
    reject_unknown_fields(obj, ALLOWED_SYNOE_SUBMIT_FIELDS, "synoe_submit")?;
    let mode = obj
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| MasterError::InvalidInput("synoe_submit missing mode".into()))?;
    if !matches!(mode, "preview" | "commit") {
        return Err(MasterError::InvalidInput(format!(
            "synoe_submit invalid mode '{mode}'"
        )));
    }
    if mode == "preview" && obj.contains_key("preview_request_sha256") {
        return Err(MasterError::InvalidInput(
            "preview_request_sha256 is only allowed when mode == 'commit'".into(),
        ));
    }
    if let Some(prev_sha) = obj.get("preview_request_sha256") {
        let s = prev_sha.as_str().ok_or_else(|| {
            MasterError::InvalidInput("preview_request_sha256 must be string".into())
        })?;
        validate_sha256_hex(s)?;
    }
    for req in [
        "project",
        "goal_id",
        "idempotency_key",
        "goal",
        "expected_head",
    ] {
        if obj
            .get(req)
            .and_then(Value::as_str)
            .is_none_or(|s| s.trim().is_empty())
        {
            return Err(MasterError::InvalidInput(format!(
                "synoe_submit missing '{req}'"
            )));
        }
    }
    validate_goal_id(obj["goal_id"].as_str().unwrap_or(""))?;
    let head = obj["expected_head"].as_str().unwrap_or("");
    if head.len() != 40
        || !head
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(MasterError::InvalidInput(
            "expected_head must be 40-char lowercase git SHA".into(),
        ));
    }
    for key in ["context_ids", "write_ids"] {
        let arr = obj
            .get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| MasterError::InvalidInput(format!("missing array '{key}'")))?;
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| MasterError::InvalidInput(format!("{key} items must be strings")))?;
            validate_ref_id(s)?;
        }
    }
    if obj
        .get("acceptance_criteria")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        return Err(MasterError::InvalidInput(
            "acceptance_criteria must not be empty".into(),
        ));
    }
    let mut canonical = Map::new();
    let mut keys: Vec<&String> = obj.keys().filter(|k| k.as_str() != "mode").collect();
    keys.sort();
    for k in keys {
        canonical.insert(k.clone(), obj[k].clone());
    }
    let bytes = serde_json::to_vec(&Value::Object(canonical))
        .map_err(|e| MasterError::Serialization(e.to_string()))?;
    Ok(sha256_hex(&bytes))
}

/// Validates and normalizes a `phase_ref` intent into an `axon_phase` request.
/// Blocks before send and reports exact missing/invalid fields if any constraint lacks mapping.
pub fn validate_axon_phase_intent(intent: &Value) -> Result<Value, MasterError> {
    let Some(obj) = intent.as_object() else {
        return Err(MasterError::Blocked(
            "axon_phase intent must be a JSON object".into(),
        ));
    };
    let mut missing = Vec::new();
    if obj.get("mode").and_then(Value::as_str) != Some("plan") {
        missing.push("mode=plan");
    }
    if obj
        .get("goal")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        missing.push("goal");
    }
    if obj
        .get("acceptanceCriteria")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        missing.push("acceptanceCriteria");
    }
    if !obj.get("contextFiles").is_some_and(Value::is_array) {
        missing.push("contextFiles");
    }
    if !obj.get("writableFiles").is_some_and(Value::is_array) {
        missing.push("writableFiles");
    }
    if obj.get("maxCostTier").and_then(Value::as_str) != Some("free_pool") {
        missing.push("maxCostTier=free_pool");
    }
    if obj.get("isolation").and_then(Value::as_str) != Some("worktree") {
        missing.push("isolation=worktree");
    }
    let budget_ok = obj
        .get("hardBudget")
        .and_then(Value::as_object)
        .is_some_and(|b| {
            b.get("maxTotalTokens")
                .and_then(Value::as_u64)
                .is_some_and(|v| v > 0)
        });
    if !budget_ok {
        missing.push("hardBudget.maxTotalTokens");
    }
    if obj
        .get("stopConditions")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        missing.push("stopConditions");
    }
    if obj.get("forbidRecursion").and_then(Value::as_bool) != Some(true) {
        missing.push("forbidRecursion=true");
    }
    if !missing.is_empty() {
        return Err(MasterError::Blocked(format!(
            "axon_phase missing required constraints: {}",
            missing.join(", ")
        )));
    }
    Ok(Value::Object(obj.clone()))
}

/// Strictly parses and verifies a local service adapter response line (exact op & binding echo).
pub fn validate_service_response_strict(
    raw: &str,
    expected_op: &str,
    expected_binding: &RunBinding,
) -> Result<ServiceAdapterResponse, MasterError> {
    let val = parse_strict_json(raw)?;
    let obj = val.as_object().ok_or_else(|| {
        MasterError::InvalidInput("adapter response must be a JSON object".into())
    })?;
    reject_unknown_fields(
        obj,
        &["op", "binding", "status", "output", "errors"],
        "adapter_response",
    )?;
    let resp: ServiceAdapterResponse = serde_json::from_value(val)
        .map_err(|e| MasterError::InvalidInput(format!("adapter response schema error: {e}")))?;
    validate_adapter_op(&resp.op)?;
    if resp.op != expected_op {
        return Err(MasterError::Conflict(format!(
            "adapter op mismatch: expected '{expected_op}', got '{}'",
            resp.op
        )));
    }
    validate_binding_match(expected_binding, &resp.binding, false)?;
    if resp.binding.epoch != expected_binding.epoch {
        return Err(MasterError::Conflict(
            "adapter binding epoch echo mismatch".into(),
        ));
    }
    if resp.status == AdapterStatus::Ok && resp.output.is_none() {
        return Err(MasterError::InvalidInput(
            "adapter status=ok requires non-null output".into(),
        ));
    }
    Ok(resp)
}
