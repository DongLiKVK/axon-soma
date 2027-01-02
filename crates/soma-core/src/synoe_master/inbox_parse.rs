//! Strict `synoe.inbox-since/2` validation, quarantine isolation, `rev:<snap>:<sha256>`
//! normalization, 5-stage review classification, and Governance flat `synoe_watch` event parsing.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use axon_protocol::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::synoe_master::registry::TrustedServiceRegistry;
use crate::synoe_master::review_ref::{parse_v2_review_ref, validate_review_ref};
use crate::synoe_master::strict_json::parse_strict_json;
use crate::synoe_master::types::{NotificationRecord, RunBinding};
use crate::synoe_master::validation::{
    validate_attempt_id, validate_goal_id, validate_run_id, validate_sha256_hex,
};
pub use crate::synoe_master::watch_parse::parse_watch_event;

const MAX_VERIFICATION_JSON_BYTES: u64 = 262_144;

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

    let is_diagnostic = matches!(
        kind.as_str(),
        "diagnostic" | "blocked_received" | "external.diagnostic"
    );

    let notification_category = parse_notification_category(obj.get("notification_category"))?;
    validate_state_and_category(state, notification_category.as_deref(), is_diagnostic)?;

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
    if !is_diagnostic
        && (manifest_sha256.is_none() || binding.candidate_sha256.is_none() || review_ref.is_none())
    {
        return Err(format!(
            "candidate-bearing event '{kind}' missing manifest_sha256, candidate_sha256, or review_ref"
        ));
    }

    // Validate index_binding project alignment when present.
    if let Some(idx_val) = obj.get("index_binding")
        && !idx_val.is_null()
    {
        let idx_obj = idx_val
            .as_object()
            .ok_or_else(|| "index_binding must be a JSON object or null".to_string())?;
        if let Some(proj_val) = idx_obj.get("project") {
            let proj = proj_val
                .as_str()
                .ok_or_else(|| "index_binding.project must be a string".to_string())?;
            if proj != binding.project {
                return Err(format!(
                    "index_binding.project '{proj}' does not match binding.project '{}'",
                    binding.project
                ));
            }
        }
    }

    let strict_v2 = inbox_schema == Some("synoe.inbox-since/2") && !legacy_compat;
    if let Some(ref_str) = review_ref.as_deref() {
        if strict_v2 || ref_str.starts_with("rev:") {
            let (snap_set, verification_sha256) =
                parse_v2_review_ref(ref_str).map_err(|e| e.to_string())?;

            // Project prefix binding: block cross-project review_ref reuse.
            let expected_prefix = format!("{}-", binding.project.to_ascii_lowercase());
            if !snap_set.starts_with(&expected_prefix) {
                return Err(format!(
                    "review_ref snap_set '{snap_set}' does not match project prefix '{expected_prefix}'"
                ));
            }

            // Manifest digest prefix binding: if snap_set encodes -snap-<hex>, match manifest_sha256 prefix.
            if let Some((_, hex_tail)) = snap_set.rsplit_once("-snap-") {
                if hex_tail.is_empty()
                    || !hex_tail
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    return Err(format!(
                        "review_ref snap_set '{snap_set}' has invalid -snap-<hex> suffix"
                    ));
                }
                let man = manifest_sha256.as_deref().ok_or_else(|| {
                    format!(
                        "review_ref snap_set '{snap_set}' requires manifest_sha256 matching prefix '{hex_tail}'"
                    )
                })?;
                if !man.starts_with(hex_tail) {
                    return Err(format!(
                        "manifest_sha256 does not match review_ref snap_set prefix '{hex_tail}'"
                    ));
                }
            }

            // Verify optional review_artifact consistency.
            if let Some(ra_val) = obj.get("review_artifact")
                && !ra_val.is_null()
            {
                validate_review_artifact(
                    ra_val,
                    &snap_set,
                    &verification_sha256,
                    binding.candidate_sha256.as_deref(),
                    manifest_sha256.as_deref(),
                )?;
            }

            // Host-trusted verification.json check when --config <path> points to a root with artifacts/.
            verify_disk_verification_json(
                registry,
                &binding,
                &snap_set,
                &verification_sha256,
                !is_diagnostic,
            )?;
        }
    } else if obj.get("review_artifact").is_some_and(|v| !v.is_null()) {
        return Err("review_artifact present without review_ref".into());
    }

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
    let advisories = parse_advisories(obj.get("advisories"));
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

fn parse_notification_category(val: Option<&Value>) -> Result<Option<String>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            if matches!(s.as_str(), "awaiting_review" | "needs_evidence" | "blocked") {
                Ok(Some(s.clone()))
            } else {
                Err(format!("disallowed notification_category '{s}'"))
            }
        }
        Some(_) => Err("notification_category must be string or null".into()),
    }
}

fn validate_state_and_category(
    state: &str,
    category: Option<&str>,
    is_diagnostic: bool,
) -> Result<(), String> {
    let ls = state.to_ascii_lowercase();
    let state_ok = if is_diagnostic {
        matches!(
            ls.as_str(),
            "blocked"
                | "blocked_package"
                | "incomplete_package"
                | "conflict"
                | "needs_evidence"
                | "received"
                | "diagnostic"
        )
    } else {
        matches!(
            ls.as_str(),
            "ready_for_review"
                | "awaiting_independent_review"
                | "ready_for_independent_review"
                | "needs_evidence"
                | "checked"
                | "candidate_received"
                | "received"
        )
    };
    if !state_ok {
        return Err(format!("disallowed inbox state '{state}'"));
    }

    if let Some(cat) = category {
        match cat {
            "awaiting_review" => {
                if is_diagnostic
                    || matches!(
                        ls.as_str(),
                        "needs_evidence"
                            | "blocked"
                            | "blocked_package"
                            | "incomplete_package"
                            | "conflict"
                            | "diagnostic"
                    )
                {
                    return Err(format!(
                        "contradictory state '{state}' and notification_category '{cat}'"
                    ));
                }
            }
            "blocked" | "needs_evidence" => {
                if matches!(
                    ls.as_str(),
                    "ready_for_review"
                        | "awaiting_independent_review"
                        | "ready_for_independent_review"
                        | "checked"
                ) {
                    return Err(format!(
                        "contradictory state '{state}' and notification_category '{cat}'"
                    ));
                }
            }
            _ => return Err(format!("disallowed notification_category '{cat}'")),
        }
    }
    Ok(())
}

fn validate_review_artifact(
    ra_val: &Value,
    snap_set: &str,
    verification_sha256: &str,
    candidate_sha256: Option<&str>,
    manifest_sha256: Option<&str>,
) -> Result<(), String> {
    let ra = ra_val
        .as_object()
        .ok_or_else(|| "review_artifact must be a JSON object".to_string())?;
    let set = ra
        .get("set")
        .and_then(Value::as_str)
        .ok_or_else(|| "review_artifact missing string 'set'".to_string())?;
    if set != snap_set {
        return Err(format!(
            "review_artifact.set '{set}' does not match review_ref snap_set '{snap_set}'"
        ));
    }
    let sha = ra
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "review_artifact missing string 'sha256'".to_string())?;
    if sha != verification_sha256 {
        return Err("review_artifact.sha256 does not match review_ref verification SHA-256".into());
    }
    if let Some(patch_val) = ra.get("patch")
        && !patch_val.is_null()
    {
        let expected_patch = format!("{snap_set}.patch");
        let patch = patch_val
            .as_str()
            .ok_or_else(|| "review_artifact.patch must be a string".to_string())?;
        if patch != expected_patch {
            return Err(format!(
                "review_artifact.patch '{patch}' does not match '{expected_patch}'"
            ));
        }
    }
    if let Some(cand_val) = ra.get("candidate_sha256")
        && !cand_val.is_null()
    {
        let ra_cand = cand_val
            .as_str()
            .ok_or_else(|| "review_artifact.candidate_sha256 must be a string".to_string())?;
        if Some(ra_cand) != candidate_sha256 {
            return Err(
                "review_artifact.candidate_sha256 does not match binding.candidate_sha256".into(),
            );
        }
    }
    if let Some(man_val) = ra.get("manifest_sha256")
        && !man_val.is_null()
    {
        let ra_man = man_val
            .as_str()
            .ok_or_else(|| "review_artifact.manifest_sha256 must be a string".to_string())?;
        if Some(ra_man) != manifest_sha256 {
            return Err(
                "review_artifact.manifest_sha256 does not match outer manifest_sha256".into(),
            );
        }
    }
    Ok(())
}

fn extract_config_arg(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            return iter.next().cloned();
        }
        if let Some(rest) = arg.strip_prefix("--config=") {
            return Some(rest.to_string());
        }
    }
    None
}

fn verify_disk_verification_json(
    registry: &TrustedServiceRegistry,
    binding: &RunBinding,
    snap_set: &str,
    verification_sha256: &str,
    require_candidate: bool,
) -> Result<(), String> {
    let Some(handoff_cfg) = registry
        .handoff_for_project(&binding.project)
        .or(registry.governance_handoff.as_ref())
    else {
        return Ok(());
    };
    let Some(raw_cfg_path) = extract_config_arg(&handoff_cfg.args) else {
        return Ok(());
    };
    let cfg_path = {
        let p = PathBuf::from(&raw_cfg_path);
        if p.is_relative() {
            handoff_cfg.work_dir.join(p)
        } else {
            p
        }
    };
    let Ok(cfg_meta) = fs::symlink_metadata(&cfg_path) else {
        return Ok(());
    };
    if cfg_meta.file_type().is_symlink() || !cfg_meta.is_file() {
        return Err("handoff --config must be a regular non-symlink file".into());
    }
    let cfg_text = fs::read_to_string(&cfg_path).map_err(|e| {
        format!(
            "failed to read handoff config '{}': {e}",
            cfg_path.display()
        )
    })?;
    let cfg_val = parse_strict_json(&cfg_text).map_err(|e| e.to_string())?;
    let Some(root_str) = cfg_val.get("root").and_then(Value::as_str) else {
        return Ok(());
    };
    let artifacts_dir = Path::new(root_str).join("artifacts");
    let Ok(art_meta) = fs::symlink_metadata(&artifacts_dir) else {
        return Ok(());
    };
    if art_meta.file_type().is_symlink() || !art_meta.is_dir() {
        return Err("handoff artifacts directory must be a non-symlink directory".into());
    }
    if snap_set.is_empty()
        || snap_set.contains("..")
        || snap_set.contains('/')
        || snap_set.contains('\\')
        || snap_set.contains(':')
        || snap_set.contains('\0')
    {
        return Err(format!("invalid snap_set path segment '{snap_set}'"));
    }

    let snap_dir = artifacts_dir.join(snap_set);
    let snap_meta = fs::symlink_metadata(&snap_dir)
        .map_err(|e| format!("verification snapshot dir '{snap_set}' inaccessible: {e}"))?;
    if snap_meta.file_type().is_symlink() || !snap_meta.is_dir() {
        return Err("verification snapshot directory must be a non-symlink directory".into());
    }

    let verif_path = snap_dir.join("verification.json");
    let verif_meta = fs::symlink_metadata(&verif_path)
        .map_err(|e| format!("verification.json inaccessible for '{snap_set}': {e}"))?;
    if verif_meta.file_type().is_symlink() || !verif_meta.is_file() {
        return Err("verification.json must be a regular non-symlink file".into());
    }
    if verif_meta.len() > MAX_VERIFICATION_JSON_BYTES {
        return Err(format!(
            "verification.json exceeds {MAX_VERIFICATION_JSON_BYTES} bytes limit"
        ));
    }

    let file = File::open(&verif_path)
        .map_err(|e| format!("failed to open verification.json for '{snap_set}': {e}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_VERIFICATION_JSON_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("failed to read verification.json for '{snap_set}': {e}"))?;
    if bytes.len() as u64 > MAX_VERIFICATION_JSON_BYTES {
        return Err(format!(
            "verification.json exceeds {MAX_VERIFICATION_JSON_BYTES} bytes limit"
        ));
    }
    let actual_sha = sha256_hex(&bytes);
    if actual_sha != verification_sha256 {
        return Err(
            "verification.json raw bytes SHA-256 does not match review_ref verification_sha256"
                .into(),
        );
    }

    let text = std::str::from_utf8(&bytes)
        .map_err(|e| format!("verification.json is not valid UTF-8: {e}"))?;
    let vval = parse_strict_json(text).map_err(|e| e.to_string())?;
    let vobj = vval
        .as_object()
        .ok_or_else(|| "verification.json must be a JSON object".to_string())?;

    if vobj.get("project").and_then(Value::as_str) != Some(binding.project.as_str()) {
        return Err("verification.json project mismatch with binding.project".into());
    }
    if vobj.get("goal").and_then(Value::as_str) != Some(binding.goal_id.as_str()) {
        return Err("verification.json goal mismatch with binding.goal_id".into());
    }
    if require_candidate || binding.candidate_sha256.is_some() {
        let expected_cand = binding.candidate_sha256.as_deref().ok_or_else(|| {
            "missing binding.candidate_sha256 for verification.json check".to_string()
        })?;
        if vobj.get("sha256").and_then(Value::as_str) != Some(expected_cand) {
            return Err("verification.json sha256 mismatch with binding.candidate_sha256".into());
        }
    }
    Ok(())
}

fn canonicalize_json(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, canonicalize_json(v))).collect();
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k.clone(), v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

fn parse_advisories(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        match item {
            Value::Null => {}
            Value::String(s) => out.push(s.clone()),
            Value::Object(map) => {
                if let Some(code) = map
                    .get("code")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    out.push(code.to_string());
                } else if let Ok(s) = serde_json::to_string(&canonicalize_json(item)) {
                    out.push(s);
                }
            }
            other => {
                if let Ok(s) = serde_json::to_string(other) {
                    out.push(s);
                }
            }
        }
    }
    out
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
                    && validate_review_ref(s, inbox_schema, legacy_compat).is_ok()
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
        return if ls == "needs_evidence" || lc == "needs_evidence" || !evidence_gaps.is_empty() {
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
    ) || (lc == "awaiting_review"
        && matches!(ls.as_str(), "candidate_received" | "received" | "checked"))
    {
        return "awaiting_independent_review";
    }
    if ls == "checked" && evidence_gaps.is_empty() {
        return "checked";
    }
    "received"
}
