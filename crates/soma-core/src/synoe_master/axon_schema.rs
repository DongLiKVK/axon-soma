//! `axon.checked.phase/1` status binding verification (canonical UTF-8 SHA-256 fingerprint),
//! dynamic `oneOf` auto-plan branch negotiation, and lossless constraint mapping.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use axon_protocol::sha256_hex;
use serde_json::{Map, Value};

use crate::synoe_master::types::MasterError;

/// Verified session binding and capability guarantees returned by empty-arg `axon_status`.
#[derive(Debug, Clone, PartialEq)]
pub struct AxonStatusBinding {
    pub contract_version: String,
    pub project: String,
    pub root_fingerprint: String,
    pub current_head: String,
    pub writer_enabled: bool,
    pub worktree_only: bool,
    pub allow_recursion: bool,
    pub max_cost_tier: String,
    pub hard_token_cap_guaranteed: Option<bool>,
    pub async_phase_supported: Option<bool>,
    pub sync_direct_return_supported: Option<bool>,
    pub phase_field_map: BTreeMap<String, String>,
    pub unsupported_fields: BTreeSet<String>,
}

/// Computes SHA-256 over raw UTF-8 bytes of a canonical path string (no case folding or rewriting).
#[must_use]
pub fn compute_canonical_utf8_sha256(canonical_utf8: &str) -> String {
    sha256_hex(canonical_utf8.as_bytes())
}

/// Computes the canonical root fingerprint using `axon.checked.phase/1` raw UTF-8 canonicalize
/// bytes when no algorithm is declared, or rejects unknown algorithms immediately.
pub fn compute_root_fingerprint(
    expected_root: &Path,
    algorithm: Option<&str>,
) -> Result<String, MasterError> {
    match algorithm {
        None | Some("sha256_canonical_utf8") => {
            let canon = fs::canonicalize(expected_root).map_err(|e| {
                MasterError::Unauthorized(format!("canonicalize expected_root failed: {e}"))
            })?;
            let text = canon.to_str().ok_or_else(|| {
                MasterError::Unauthorized("canonical expected_root is not valid UTF-8".into())
            })?;
            Ok(compute_canonical_utf8_sha256(text))
        }
        Some(algo)
            if matches!(
                algo.to_ascii_lowercase().as_str(),
                "sha256" | "sha256_normalized_path" | "path_sha256" | "sha256-path-v1"
            ) =>
        {
            let norm = expected_root
                .to_string_lossy()
                .replace('\\', "/")
                .trim_end_matches('/')
                .to_string();
            #[cfg(windows)]
            let canonical = norm.to_ascii_lowercase();
            #[cfg(not(windows))]
            let canonical = norm;
            Ok(sha256_hex(canonical.as_bytes()))
        }
        Some(other) => Err(MasterError::Unauthorized(format!(
            "unsupported axon rootFingerprint algorithm '{other}'"
        ))),
    }
}

/// Validates an empty-arg `axon_status` payload strictly under `axon.checked.phase/1`.
pub fn verify_axon_status_binding(
    status_val: &Value,
    expected_project: &str,
    expected_root: &Path,
    expected_baseline: &str,
) -> Result<AxonStatusBinding, MasterError> {
    let sb = status_val
        .get("sessionBinding")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            MasterError::Unauthorized("axon_status missing sessionBinding object".into())
        })?;
    let caps = status_val
        .get("capabilities")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            MasterError::Unauthorized("axon_status missing capabilities object".into())
        })?;

    let contract_version = caps
        .get("contractVersion")
        .and_then(Value::as_str)
        .unwrap_or("");
    if contract_version != "axon.checked.phase/1" {
        return Err(MasterError::Unauthorized(format!(
            "unsupported axon contractVersion '{contract_version}' (expected 'axon.checked.phase/1')"
        )));
    }

    let project = sb.get("project").and_then(Value::as_str).unwrap_or("");
    if project != expected_project {
        return Err(MasterError::Unauthorized(format!(
            "axon sessionBinding.project mismatch: expected '{expected_project}', got '{project}'"
        )));
    }
    let algo = sb
        .get("rootFingerprintAlgorithm")
        .or_else(|| sb.get("fingerprintAlgorithm"))
        .or_else(|| caps.get("rootFingerprintAlgorithm"))
        .and_then(Value::as_str);
    let reported_fp = sb
        .get("rootFingerprint")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            MasterError::Unauthorized("axon sessionBinding missing rootFingerprint".into())
        })?;
    let expected_fp = compute_root_fingerprint(expected_root, algo)?;
    if reported_fp.to_ascii_lowercase() != expected_fp {
        return Err(MasterError::Unauthorized(format!(
            "axon sessionBinding.rootFingerprint mismatch for '{expected_project}'"
        )));
    }

    let current_head = sb.get("currentHead").and_then(Value::as_str).unwrap_or("");
    if current_head != expected_baseline {
        return Err(MasterError::Conflict(format!(
            "axon sessionBinding.currentHead mismatch: expected '{expected_baseline}', got '{current_head}'"
        )));
    }
    if sb.get("headDrifted").and_then(Value::as_bool) != Some(false) {
        return Err(MasterError::Blocked(
            "axon sessionBinding.headDrifted must be false".into(),
        ));
    }
    if sb.get("authExpired").and_then(Value::as_bool) != Some(false) {
        return Err(MasterError::Expired(
            "axon sessionBinding.authExpired must be false".into(),
        ));
    }
    if sb.get("canonicalRootVerified").and_then(Value::as_bool) == Some(false) {
        return Err(MasterError::Unauthorized(
            "axon sessionBinding.canonicalRootVerified is false".into(),
        ));
    }
    if sb.get("gitRootVerified").and_then(Value::as_bool) == Some(false) {
        return Err(MasterError::Unauthorized(
            "axon sessionBinding.gitRootVerified is false".into(),
        ));
    }
    if sb.get("isUmbrellaRoot").and_then(Value::as_bool) == Some(true) {
        return Err(MasterError::Unauthorized(
            "axon sessionBinding.isUmbrellaRoot is true; single repo root required".into(),
        ));
    }

    let writer_enabled = sb
        .get("writerEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let worktree_only = sb
        .get("worktreeOnly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let allow_recursion = sb
        .get("allowRecursion")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let max_cost_tier = sb
        .get("maxCostTier")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let limits = caps.get("limits").and_then(Value::as_object);
    let hard_token_cap_guaranteed = limits
        .and_then(|l| l.get("hardTokenCapGuaranteed"))
        .and_then(Value::as_bool);
    let async_phase_supported = limits
        .and_then(|l| l.get("asyncPhaseSupported"))
        .and_then(Value::as_bool);
    let sync_direct_return_supported = limits
        .and_then(|l| l.get("syncDirectReturnSupported"))
        .and_then(Value::as_bool);

    let phase_field_map: BTreeMap<String, String> = caps
        .get("phaseFieldMap")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let unsupported_fields: BTreeSet<String> = caps
        .get("unsupportedFields")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    Ok(AxonStatusBinding {
        contract_version: contract_version.to_string(),
        project: project.to_string(),
        root_fingerprint: reported_fp.to_ascii_lowercase(),
        current_head: current_head.to_string(),
        writer_enabled,
        worktree_only,
        allow_recursion,
        max_cost_tier,
        hard_token_cap_guaranteed,
        async_phase_supported,
        sync_direct_return_supported,
        phase_field_map,
        unsupported_fields,
    })
}

/// Dynamically selects the auto-plan branch from `axon_phase` `inputSchema.oneOf` (or root).
pub fn select_auto_plan_schema(schema: &Value) -> Result<&Map<String, Value>, MasterError> {
    if let Some(branches) = schema.get("oneOf").and_then(Value::as_array) {
        let mut matched = Vec::new();
        for branch in branches {
            let Some(b_obj) = branch.as_object() else {
                continue;
            };
            let Some(props) = b_obj.get("properties").and_then(Value::as_object) else {
                continue;
            };
            let req: Vec<&str> = b_obj
                .get("required")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if req.contains(&"tasks") {
                continue;
            }
            if !props.contains_key("goal") || !props.contains_key("acceptanceCriteria") {
                continue;
            }
            if let Some(mode_enum) = props
                .get("mode")
                .and_then(|m| m.get("enum"))
                .and_then(Value::as_array)
            {
                let has_plan = mode_enum.iter().any(|v| v.as_str() == Some("plan"));
                if !has_plan {
                    continue;
                }
            }
            matched.push(b_obj);
        }
        return match matched.as_slice() {
            [only] => Ok(only),
            [] => Err(MasterError::Blocked(
                "axon_phase oneOf has no matching auto-plan branch".into(),
            )),
            _ => Err(MasterError::Blocked(
                "axon_phase oneOf has ambiguous auto-plan branches".into(),
            )),
        };
    }
    schema
        .as_object()
        .ok_or_else(|| MasterError::Blocked("axon_phase inputSchema must be object".into()))
}

/// Losslessly maps a validated phase intent onto the selected `axon_phase` branch schema.
/// Blocks before send if writes lack `writerEnabled`, hard token cap is not guaranteed, or
/// any required constraint lacks schema or `sessionBinding` invariant coverage.
pub fn map_phase_intent_to_schema(
    validated_intent: &Value,
    axon_phase_schema: Option<&Value>,
    sb: &AxonStatusBinding,
) -> Result<Value, MasterError> {
    let intent = validated_intent
        .as_object()
        .ok_or_else(|| MasterError::Blocked("validated phase intent must be object".into()))?;
    let schema = axon_phase_schema
        .ok_or_else(|| MasterError::Blocked("missing negotiated axon_phase inputSchema".into()))?;
    let branch = select_auto_plan_schema(schema)?;
    let props = branch
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            MasterError::Blocked("selected axon_phase branch missing properties".into())
        })?;
    let additional_allowed = branch
        .get("additionalProperties")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let wants_write = intent
        .get("writableFiles")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if wants_write && !sb.writer_enabled {
        return Err(MasterError::Blocked(
            "axon sessionBinding.writerEnabled=false; refusing mutating phase dispatch".into(),
        ));
    }

    let max_tok = intent
        .get("hardBudget")
        .and_then(|b| b.get("maxTotalTokens"))
        .and_then(Value::as_u64)
        .ok_or_else(|| MasterError::Blocked("intent missing hardBudget.maxTotalTokens".into()))?;
    if sb.hard_token_cap_guaranteed != Some(true) {
        return Err(MasterError::Blocked(
            "axon capabilities.limits.hardTokenCapGuaranteed is not true; stopping before send"
                .into(),
        ));
    }

    let mut out = Map::new();
    let mut unmapped = Vec::new();
    for (src_key, invariant_ok) in [
        ("mode", false),
        ("goal", false),
        ("acceptanceCriteria", false),
        ("contextFiles", false),
        ("writableFiles", false),
        ("stopConditions", false),
        ("maxCostTier", sb.max_cost_tier == "free_pool"),
        ("isolation", sb.worktree_only),
        ("forbidRecursion", !sb.allow_recursion),
        ("maxRetries", true),
        ("project", true),
        ("goalId", true),
        ("runId", true),
        ("attemptId", true),
        ("epoch", true),
        ("expectedHead", true),
        ("idempotencyKey", true),
        ("expiresAt", true),
        ("async", true),
        ("executionSource", true),
    ] {
        let Some(val) = intent.get(src_key) else {
            if !invariant_ok {
                unmapped.push(src_key.to_string());
            }
            continue;
        };
        let target_key = sb
            .phase_field_map
            .get(src_key)
            .map(String::as_str)
            .unwrap_or(src_key);
        if sb.unsupported_fields.contains(target_key) {
            if !invariant_ok {
                unmapped.push(target_key.to_string());
            }
            continue;
        }
        if props.contains_key(target_key) {
            out.insert(target_key.to_string(), val.clone());
        } else if !invariant_ok {
            unmapped.push(target_key.to_string());
        }
    }

    if props.contains_key("maxTotalTokens") {
        out.insert("maxTotalTokens".into(), Value::Number(max_tok.into()));
        if props.contains_key("requireHardTokenCap") {
            out.insert("requireHardTokenCap".into(), Value::Bool(true));
        }
    } else if props.contains_key("hardBudget") {
        out.insert("hardBudget".into(), intent["hardBudget"].clone());
    } else {
        unmapped.push("maxTotalTokens|hardBudget".into());
    }

    if !unmapped.is_empty() {
        return Err(MasterError::Blocked(format!(
            "axon_phase schema cannot losslessly represent constraints: {}",
            unmapped.join(", ")
        )));
    }
    if !additional_allowed {
        for key in out.keys() {
            if !props.contains_key(key) {
                return Err(MasterError::Blocked(format!(
                    "refusing undeclared axon_phase field '{key}' (additionalProperties=false)"
                )));
            }
        }
    }
    Ok(Value::Object(out))
}
