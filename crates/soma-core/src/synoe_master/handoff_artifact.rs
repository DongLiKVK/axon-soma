//! Immutable `handoff.json` verification (`immutable_handoff_json_under_watch_set_read_only`)
//! and atomic persistence of `synoe.observation/1` artifacts prior to calling `observe`.

use std::fs;
use std::path::{Path, PathBuf};

use axon_protocol::sha256_hex;
use serde_json::{Value, json};

use crate::goal_loop::atomic_write_json;
use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::strict_json::parse_strict_json;
use crate::synoe_master::types::{MasterError, MasterRunRecord};

/// Verified immutable `handoff.json` content and its full lowercase 64-hex SHA-256.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedHandoffPayload {
    pub sha256: String,
    pub doc: Value,
    pub is_read_only: bool,
}

/// Resolves and verifies immutable `handoff.json` for `submit_run_id` under host-locked config.
pub fn verify_immutable_handoff(
    registry: &TrustedServiceRegistry,
    run: &MasterRunRecord,
    submit_run_id: &str,
    approved_request_sha256: &str,
    phase_ref: &str,
    phase_intent: &Value,
) -> Result<VerifiedHandoffPayload, MasterError> {
    let path = resolve_handoff_path(registry, &run.binding.project, submit_run_id, phase_ref)?;
    let meta = fs::symlink_metadata(&path)
        .map_err(|e| MasterError::Unauthorized(format!("handoff.json inaccessible: {e}")))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(MasterError::Unauthorized(
            "handoff.json must be a regular non-symlink file".into(),
        ));
    }
    let bytes = fs::read(&path)
        .map_err(|e| MasterError::Unauthorized(format!("failed to read handoff.json: {e}")))?;
    let full_sha = sha256_hex(&bytes);

    if let Some(prefix) = phase_ref.strip_prefix("phase_")
        && !prefix.is_empty()
        && !full_sha.starts_with(prefix)
    {
        return Err(MasterError::Conflict(format!(
            "phase_ref '{phase_ref}' does not match handoff.json SHA-256 prefix"
        )));
    }

    let text = std::str::from_utf8(&bytes)
        .map_err(|e| MasterError::Unauthorized(format!("handoff.json is not valid UTF-8: {e}")))?;
    let doc = parse_strict_json(text)?;
    let obj = doc
        .as_object()
        .ok_or_else(|| MasterError::Unauthorized("handoff.json must be a JSON object".into()))?;

    if obj.get("schema").and_then(Value::as_str) != Some("synoe.handoff-payload/1") {
        return Err(MasterError::Unauthorized(
            "handoff.json schema must be 'synoe.handoff-payload/1'".into(),
        ));
    }
    if obj.get("project").and_then(Value::as_str) != Some(run.binding.project.as_str()) {
        return Err(MasterError::Conflict(
            "handoff.json project mismatch".into(),
        ));
    }
    if obj.get("goal_id").and_then(Value::as_str) != Some(run.binding.goal_id.as_str()) {
        return Err(MasterError::Conflict(
            "handoff.json goal_id mismatch".into(),
        ));
    }
    if obj.get("run_id").and_then(Value::as_str) != Some(submit_run_id) {
        return Err(MasterError::Conflict(
            "handoff.json run_id mismatch with submit_run_id".into(),
        ));
    }

    let sm = obj
        .get("summary_meta")
        .and_then(Value::as_object)
        .ok_or_else(|| MasterError::Unauthorized("handoff.json missing summary_meta".into()))?;
    if sm.get("request_sha256").and_then(Value::as_str) != Some(approved_request_sha256) {
        return Err(MasterError::Conflict(
            "handoff.json summary_meta.request_sha256 mismatch".into(),
        ));
    }
    if sm.get("base_head").and_then(Value::as_str) != Some(run.binding.baseline_commit.as_str()) {
        return Err(MasterError::Conflict(
            "handoff.json summary_meta.base_head mismatch".into(),
        ));
    }

    let pl = obj
        .get("payload")
        .and_then(Value::as_object)
        .ok_or_else(|| MasterError::Unauthorized("handoff.json missing payload".into()))?;
    if pl.get("maxCostTier").and_then(Value::as_str) != Some("free_pool") {
        return Err(MasterError::Unauthorized(
            "handoff.json payload.maxCostTier must be 'free_pool'".into(),
        ));
    }
    if pl.get("recursiveDispatch").and_then(Value::as_bool) != Some(false) {
        return Err(MasterError::Unauthorized(
            "handoff.json payload.recursiveDispatch must be false".into(),
        ));
    }
    if pl
        .get("maxTotalTokens")
        .and_then(Value::as_u64)
        .is_none_or(|v| v == 0)
    {
        return Err(MasterError::Blocked(
            "handoff.json missing positive payload.maxTotalTokens".into(),
        ));
    }
    if !pl.get("contextFiles").is_some_and(Value::is_array)
        || !pl.get("writableFiles").is_some_and(Value::is_array)
    {
        return Err(MasterError::Blocked(
            "handoff.json missing contextFiles/writableFiles arrays".into(),
        ));
    }

    let handoff_iso = pl
        .get("isolation")
        .and_then(Value::as_str)
        .unwrap_or("read_only");
    let handoff_writable_empty = pl
        .get("writableFiles")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let sm_write_zero = sm.get("write_count").and_then(Value::as_u64) == Some(0);
    let is_read_only = handoff_iso == "read_only" || handoff_writable_empty || sm_write_zero;

    // Enforce read-only guard: never promote a read-only handoff into a mutating phase!
    if is_read_only {
        let intent_wants_write = phase_intent
            .get("writableFiles")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty());
        if intent_wants_write {
            return Err(MasterError::Blocked(
                "handoff.json is read_only; refusing phase intent with non-empty writableFiles"
                    .into(),
            ));
        }
    }

    Ok(VerifiedHandoffPayload {
        sha256: full_sha,
        doc,
        is_read_only,
    })
}

fn resolve_handoff_path(
    registry: &TrustedServiceRegistry,
    project: &str,
    submit_run_id: &str,
    phase_ref: &str,
) -> Result<PathBuf, MasterError> {
    if let Ok(mapped) = registry.resolve_ref(phase_ref) {
        return Ok(PathBuf::from(mapped));
    }
    if let Some(auth) = registry.authorized_projects.get(project)
        && let Some(root) = &auth.handoff_watch_root
    {
        let direct = root.join(submit_run_id).join("handoff.json");
        if direct.exists() {
            return Ok(direct);
        }
        let nested = root.join("runs").join(submit_run_id).join("handoff.json");
        if nested.exists() {
            return Ok(nested);
        }
        let flat = root.join("handoff.json");
        if flat.exists() {
            return Ok(flat);
        }
        return Ok(direct);
    }
    Err(MasterError::Unauthorized(format!(
        "cannot resolve immutable handoff.json for phase_ref '{phase_ref}'"
    )))
}

/// Persists a `synoe.observation/1` artifact before calling `observe`, returning its ref name.
pub fn persist_observation_artifact(
    default_store_root: &Path,
    registry: &TrustedServiceRegistry,
    project: &str,
    submit_run_id: &str,
    source_seq: u64,
    state: &str,
    job_ids: &[String],
    known_tokens: u64,
) -> Result<(String, PathBuf), MasterError> {
    let base_dir = registry
        .authorized_projects
        .get(project)
        .and_then(|p| p.observation_dir.clone())
        .unwrap_or_else(|| default_store_root.join("observations"));
    fs::create_dir_all(&base_dir).map_err(|e| MasterError::Io(e.to_string()))?;
    let obs_ref = format!("obs_{submit_run_id}_{source_seq}");
    let path = base_dir.join(format!("{obs_ref}.json"));
    let doc = json!({
        "schema": "synoe.observation/1",
        "state": state,
        "job_ids": job_ids,
        "known_tokens": known_tokens,
    });
    atomic_write_json(&path, &doc).map_err(|e| MasterError::Io(e.to_string()))?;
    Ok((obs_ref, path))
}
