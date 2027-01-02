//! Strict inbox item validation, quarantine isolation, `review_ref` normalization,
//! and Governance flat `synoe_watch` event parsing.

use axon_protocol::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::types::{MasterError, NotificationRecord, RunBinding};
use crate::synoe_master::validation::{
    validate_attempt_id, validate_goal_id, validate_ref_id, validate_run_id, validate_sha256_hex,
};

/// Quarantine record for a missing-field, conflicting, unauthorized, or unparseable inbox item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuarantinedInboxItem {
    pub project: Option<String>,
    pub event_id: Option<String>,
    pub reason: String,
    pub raw_item: Value,
    pub quarantined_at_sec: u64,
}

/// Result of parsing a single `inbox_since` response page without letting bad items block valid ones.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedInboxPage {
    pub notifications: Vec<NotificationRecord>,
    pub quarantined: Vec<QuarantinedInboxItem>,
    pub next_cursor: u64,
    pub has_more: bool,
}

/// Parses an `inbox_since` output object, isolating invalid items into `quarantined`.
pub fn parse_inbox_page(
    payload: &Value,
    after_cursor: u64,
    registry: &TrustedServiceRegistry,
    target_project: Option<&str>,
    now_sec: u64,
) -> ParsedInboxPage {
    let items_val = payload
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let next_cursor = payload
        .get("next_cursor")
        .and_then(Value::as_u64)
        .unwrap_or(after_cursor);
    let has_more = payload
        .get("has_more")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut notifications = Vec::new();
    let mut quarantined = Vec::new();
    for raw in items_val {
        match parse_single_item(&raw, registry, target_project, now_sec) {
            Ok(notif) => notifications.push(notif),
            Err(reason) => quarantined.push(QuarantinedInboxItem {
                project: raw
                    .get("binding")
                    .and_then(|b| b.get("project"))
                    .and_then(Value::as_str)
                    .map(String::from),
                event_id: raw
                    .get("event_id")
                    .and_then(Value::as_str)
                    .map(String::from),
                reason,
                raw_item: raw,
                quarantined_at_sec: now_sec,
            }),
        }
    }
    ParsedInboxPage {
        notifications,
        quarantined,
        next_cursor,
        has_more,
    }
}

fn parse_single_item(
    raw: &Value,
    registry: &TrustedServiceRegistry,
    target_project: Option<&str>,
    now_sec: u64,
) -> Result<NotificationRecord, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "inbox item is not a JSON object".to_string())?;
    let binding_val = obj
        .get("binding")
        .ok_or_else(|| "missing required binding object".to_string())?;
    let binding: RunBinding = serde_json::from_value(binding_val.clone())
        .map_err(|e| format!("invalid 7-field binding: {e}"))?;
    validate_goal_id(&binding.goal_id).map_err(|e| e.to_string())?;
    validate_run_id(&binding.run_id).map_err(|e| e.to_string())?;
    validate_attempt_id(&binding.attempt_id).map_err(|e| e.to_string())?;
    if binding.epoch < 1 || binding.baseline_commit.len() != 40 {
        return Err("binding epoch or baseline_commit invalid".into());
    }
    if let Some(sha) = &binding.candidate_sha256 {
        validate_sha256_hex(sha).map_err(|e| e.to_string())?;
    }
    if let Some(expected) = target_project
        && binding.project != expected
    {
        return Err(format!(
            "inbox item project '{}' does not match target '{expected}'",
            binding.project
        ));
    }
    if !registry.authorized_projects.contains_key(&binding.project) {
        return Err(format!(
            "inbox item for unauthorized project '{}'",
            binding.project
        ));
    }

    let event_id = obj
        .get("event_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "missing non-empty event_id".to_string())?
        .to_string();
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "missing non-empty kind".to_string())?
        .to_string();
    let state = obj
        .get("state")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "missing non-empty state".to_string())?;

    let manifest_sha256 = match obj.get("manifest_sha256") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            validate_sha256_hex(s).map_err(|e| format!("invalid manifest_sha256: {e}"))?;
            Some(s.clone())
        }
        Some(_) => return Err("manifest_sha256 must be string or null".into()),
    };

    let (review_ref, raw_review_index) = parse_review_ref(obj.get("review_ref"))?;
    let digest = manifest_sha256
        .clone()
        .unwrap_or_else(|| sha256_hex(format!("{event_id}|{}", binding.run_id).as_bytes()));
    let review_stage = classify_review_stage(state, &kind);

    Ok(NotificationRecord {
        notification_id: format!("ntf_{}", &Uuid::new_v4().simple().to_string()[..12]),
        dedup_key: String::new(),
        binding: binding.clone(),
        event_id,
        digest,
        kind,
        candidate_sha256: binding.candidate_sha256,
        review_ref,
        raw_review_index,
        review_stage: Some(review_stage.into()),
        diff_summary: None,
        missing_evidence: if review_stage == "checked" {
            vec!["independent_verdict".into()]
        } else {
            vec!["preaccept".into(), "independent_verdict".into()]
        },
        next_step: if review_stage == "checked" {
            "await_independent_review".into()
        } else {
            "inspect_external_package".into()
        },
        delivery_mode: "catch_up_on_open".into(),
        created_at_sec: now_sec,
    })
}

fn parse_review_ref(val: Option<&Value>) -> Result<(Option<String>, Option<Value>), String> {
    match val {
        None | Some(Value::Null) => Ok((None, None)),
        Some(Value::String(s)) => {
            validate_ref_id(s).map_err(|e| format!("invalid review_ref string: {e}"))?;
            Ok((Some(s.clone()), None))
        }
        Some(obj @ Value::Object(map)) => {
            for key in ["review_ref", "ref", "ref_id", "id", "digest"] {
                if let Some(s) = map.get(key).and_then(Value::as_str)
                    && validate_ref_id(s).is_ok()
                {
                    return Ok((Some(s.to_string()), Some(obj.clone())));
                }
            }
            Err("review_ref object lacks extractable valid stable string reference".into())
        }
        Some(_) => Err("review_ref must be string, object, or null".into()),
    }
}

fn classify_review_stage(state: &str, kind: &str) -> &'static str {
    let lower_state = state.to_ascii_lowercase();
    let lower_kind = kind.to_ascii_lowercase();
    if lower_state.contains("awaiting_independent")
        || lower_state.contains("ready_for_independent")
        || lower_kind.contains("independent_review")
    {
        "awaiting_independent_review"
    } else {
        "checked"
    }
}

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
        let goal_id = ev
            .get("goal_id")
            .and_then(Value::as_str)
            .unwrap_or(&fallback.goal_id);
        let run_id = ev
            .get("run_id")
            .and_then(Value::as_str)
            .unwrap_or(&fallback.run_id);
        let attempt_id = ev
            .get("attempt_id")
            .and_then(Value::as_str)
            .unwrap_or(&fallback.attempt_id);
        let epoch = ev
            .get("epoch")
            .and_then(Value::as_u64)
            .unwrap_or(fallback.epoch);
        let baseline_commit = ev
            .get("baseline_commit")
            .and_then(Value::as_str)
            .unwrap_or(&fallback.baseline_commit);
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
            goal_id: goal_id.to_string(),
            run_id: run_id.to_string(),
            attempt_id: attempt_id.to_string(),
            epoch,
            baseline_commit: baseline_commit.to_string(),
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
