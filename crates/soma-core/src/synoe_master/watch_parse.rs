//! Governance `synoe_watch` event parser supporting both nested `binding` and flat 01 events.

use serde_json::Value;

use crate::synoe_master::types::{MasterError, RunBinding};

/// Parses a `synoe_watch` event supporting both nested `binding` and flat Governance events.
pub fn parse_watch_event(
    ev: &Value,
    fallback: &RunBinding,
) -> Result<(RunBinding, String, u64, String), MasterError> {
    let src_seq = ev.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let ev_type = ev
        .get("event_type")
        .or_else(|| ev.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("watch.event")
        .to_string();
    let binding = if let Some(b_val) = ev.get("binding") {
        serde_json::from_value(b_val.clone())
            .map_err(|e| MasterError::InvalidInput(format!("watch nested binding invalid: {e}")))?
    } else {
        let project = ev
            .get("project")
            .and_then(Value::as_str)
            .ok_or_else(|| MasterError::InvalidInput("watch event missing project".into()))?;
        let candidate_sha256 = match ev.get("candidate_sha256") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Null) => None,
            None => fallback.candidate_sha256.clone(),
            Some(_) => {
                return Err(MasterError::InvalidInput(
                    "watch event candidate_sha256 invalid".into(),
                ));
            }
        };
        RunBinding {
            project: project.to_string(),
            goal_id: ev
                .get("goal_id")
                .and_then(Value::as_str)
                .unwrap_or(&fallback.goal_id)
                .into(),
            run_id: ev
                .get("run_id")
                .and_then(Value::as_str)
                .unwrap_or(&fallback.run_id)
                .into(),
            attempt_id: ev
                .get("attempt_id")
                .and_then(Value::as_str)
                .unwrap_or(&fallback.attempt_id)
                .into(),
            epoch: ev
                .get("epoch")
                .and_then(Value::as_u64)
                .unwrap_or(fallback.epoch),
            baseline_commit: ev
                .get("baseline_commit")
                .and_then(Value::as_str)
                .unwrap_or(&fallback.baseline_commit)
                .into(),
            candidate_sha256,
        }
    };
    let event_id = ev
        .get("event_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            format!(
                "watch_{}_{}_{}_{src_seq}",
                binding.project, binding.run_id, binding.attempt_id
            )
        });
    Ok((binding, event_id, src_seq, ev_type))
}
