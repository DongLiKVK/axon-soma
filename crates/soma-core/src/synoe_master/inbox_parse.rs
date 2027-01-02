//! Strict `synoe.inbox-since/2` validation, quarantine isolation, `rev:<snap>:<sha256>`
//! normalization, 5-stage review classification, and Governance flat `synoe_watch` event parsing.

use axon_protocol::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::review_ref::validate_review_ref;
use crate::synoe_master::types::{NotificationRecord, RunBinding};
use crate::synoe_master::validation::{
    validate_attempt_id, validate_goal_id, validate_ref_id, validate_run_id, validate_sha256_hex,
};
pub use crate::synoe_master::watch_parse::parse_watch_event;

/// Quarantine record for host-rejected or upstream `isolated_items` inbox entries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuarantinedInboxItem {
    pub project: Option<String>,
    pub event_id: Option<String>,
    pub reason: String,
    #[serde(default = "default_host_source")]
    pub source: String,
    pub raw_item: Value,
    pub quarantined_at_sec: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reinspected_at_sec: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_notification_id: Option<String>,
}

fn default_host_source() -> String {
    "host_validation".into()
}

/// Result of parsing a single `inbox_since` response page without letting bad items block valid ones.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedInboxPage {
    pub notifications: Vec<NotificationRecord>,
    pub quarantined: Vec<QuarantinedInboxItem>,
    pub next_cursor: u64,
    pub has_more: bool,
}

/// Parses an `inbox_since` output object, capturing upstream `isolated_items` and isolating bad items.
pub fn parse_inbox_page(
    payload: &Value,
    after_cursor: u64,
    registry: &TrustedServiceRegistry,
    target_project: Option<&str>,
    inbox_schema: Option<&str>,
    legacy_compat: bool,
    now_sec: u64,
) -> ParsedInboxPage {
    let items_val = payload
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let upstream_isolated = payload
        .get("isolated_items")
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

    for iso in upstream_isolated {
        let reason = iso
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("upstream_isolated")
            .to_string();
        quarantined.push(QuarantinedInboxItem {
            project: iso
                .get("project")
                .or_else(|| iso.get("binding").and_then(|b| b.get("project")))
                .and_then(Value::as_str)
                .map(String::from)
                .or_else(|| target_project.map(String::from)),
            event_id: iso
                .get("event_id")
                .and_then(Value::as_str)
                .map(String::from),
            reason,
            source: "upstream_isolated".into(),
            raw_item: iso,
            quarantined_at_sec: now_sec,
            reinspected_at_sec: None,
            promoted_notification_id: None,
        });
    }

    for raw in items_val {
        match parse_single_inbox_item(
            &raw,
            registry,
            target_project,
            inbox_schema,
            legacy_compat,
            now_sec,
        ) {
            Ok(notif) => notifications.push(notif),
            Err(reason) => quarantined.push(QuarantinedInboxItem {
                project: raw
                    .get("binding")
                    .and_then(|b| b.get("project"))
                    .and_then(Value::as_str)
                    .map(String::from)
                    .or_else(|| target_project.map(String::from)),
                event_id: raw
                    .get("event_id")
                    .and_then(Value::as_str)
                    .map(String::from),
                reason,
                source: "host_validation".into(),
                raw_item: raw,
                quarantined_at_sec: now_sec,
                reinspected_at_sec: None,
                promoted_notification_id: None,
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

/// Validates and converts a single inbox item into a `NotificationRecord` (used by parser & reinspect).
pub fn parse_single_inbox_item(
    raw: &Value,
    registry: &TrustedServiceRegistry,
    target_project: Option<&str>,
    inbox_schema: Option<&str>,
    legacy_compat: bool,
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
    let auth = registry
        .authorized_projects
        .get(&binding.project)
        .ok_or_else(|| format!("inbox item for unauthorized project '{}'", binding.project))?;
    if binding.baseline_commit != auth.baseline_commit {
        return Err(format!(
            "inbox item baseline_commit mismatch for '{}'",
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

    let (review_ref, raw_review_index) =
        parse_review_ref(obj.get("review_ref"), inbox_schema, legacy_compat)?;

    // Candidate-bearing events strictly require manifest_sha256, candidate_sha256, and review_ref.
    let is_diagnostic = matches!(
        kind.as_str(),
        "diagnostic" | "blocked_received" | "external.diagnostic"
    );
    if !is_diagnostic
        && (manifest_sha256.is_none() || binding.candidate_sha256.is_none() || review_ref.is_none())
    {
        return Err(format!(
            "candidate-bearing event '{kind}' missing manifest_sha256, candidate_sha256, or review_ref"
        ));
    }

    let notification_category = obj
        .get("notification_category")
        .and_then(Value::as_str)
        .map(String::from);
    let evidence_gaps: Vec<String> = obj
        .get("evidence_gaps")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let advisories: Vec<String> = obj
        .get("advisories")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let received_at = obj
        .get("received_at")
        .and_then(Value::as_str)
        .map(String::from);
    let cursor = obj.get("cursor").and_then(Value::as_u64);

    let review_stage = classify_review_stage(
        state,
        notification_category.as_deref(),
        &evidence_gaps,
        is_diagnostic,
    );
    let digest = manifest_sha256
        .clone()
        .unwrap_or_else(|| sha256_hex(format!("{event_id}|{}", binding.run_id).as_bytes()));
    let next_step = match review_stage {
        "awaiting_independent_review" => "await_independent_review",
        "needs_evidence" => "collect_missing_evidence",
        "checked" => "prepare_independent_review",
        _ => "inspect_external_package",
    };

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
        notification_category,
        missing_evidence: evidence_gaps.clone(),
        evidence_gaps,
        advisories,
        received_at,
        cursor,
        diff_summary: None,
        next_step: next_step.into(),
        delivery_mode: "catch_up_on_open".into(),
        created_at_sec: now_sec,
    })
}

fn parse_review_ref(
    val: Option<&Value>,
    inbox_schema: Option<&str>,
    legacy_compat: bool,
) -> Result<(Option<String>, Option<Value>), String> {
    match val {
        None | Some(Value::Null) => Ok((None, None)),
        Some(Value::String(s)) => {
            validate_review_ref(s, inbox_schema, legacy_compat)
                .map_err(|e| format!("invalid review_ref string: {e}"))?;
            Ok((Some(s.clone()), None))
        }
        Some(obj @ Value::Object(map)) => {
            for key in ["review_ref", "ref", "ref_id", "id", "digest"] {
                if let Some(s) = map.get(key).and_then(Value::as_str)
                    && (validate_review_ref(s, inbox_schema, legacy_compat).is_ok()
                        || validate_ref_id(s).is_ok())
                {
                    return Ok((Some(s.to_string()), Some(obj.clone())));
                }
            }
            Err("review_ref object lacks extractable valid stable string reference".into())
        }
        Some(_) => Err("review_ref must be string, object, or null".into()),
    }
}

/// Classifies inbox receipt into distinct stages (NEVER promotes inbox receipt to independent verdict!).
fn classify_review_stage(
    state: &str,
    category: Option<&str>,
    evidence_gaps: &[String],
    is_diagnostic: bool,
) -> &'static str {
    let ls = state.to_ascii_lowercase();
    let lc = category.unwrap_or("").to_ascii_lowercase();
    if is_diagnostic {
        return if ls.contains("needs_evidence") || !evidence_gaps.is_empty() {
            "needs_evidence"
        } else {
            "received"
        };
    }
    let only_independent_gap =
        evidence_gaps.len() == 1 && evidence_gaps[0] == "independent_review_missing";
    if ls == "needs_evidence"
        || lc == "needs_evidence"
        || (!evidence_gaps.is_empty() && !only_independent_gap)
    {
        return "needs_evidence";
    }
    if matches!(
        ls.as_str(),
        "ready_for_review" | "awaiting_independent_review" | "ready_for_independent_review"
    ) || lc == "awaiting_review"
        || only_independent_gap
    {
        return "awaiting_independent_review";
    }
    if ls == "checked" && evidence_gaps.is_empty() {
        return "checked";
    }
    "received"
}
