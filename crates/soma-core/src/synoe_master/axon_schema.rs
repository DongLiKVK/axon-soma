//! Real Axon protocol binding verification (`sessionBinding` with `rootFingerprint`),
//! lossless `axon_phase` schema mapping, and `axon_job_status` terminal/usage parsing.

use std::path::Path;

use axon_protocol::sha256_hex;
use serde_json::{Map, Value};

use crate::synoe_master::types::MasterError;

/// Verified session binding and capability guarantees returned by empty-arg `axon_status`.
#[derive(Debug, Clone, PartialEq)]
pub struct AxonStatusBinding {
    pub project: String,
    pub root_fingerprint: String,
    pub fingerprint_algorithm: String,
    pub current_head: String,
    pub writer_enabled: bool,
    pub hard_token_cap_supported: Option<bool>,
    pub worktree_isolation_enforced: Option<bool>,
    pub recursion_forbidden: Option<bool>,
    pub free_pool_enforced: Option<bool>,
}

/// Computes the normalized local path fingerprint using the backend-declared algorithm.
pub fn compute_root_fingerprint(
    expected_root: &Path,
    algorithm: &str,
) -> Result<String, MasterError> {
    let norm = expected_root
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_string();
    #[cfg(windows)]
    let canonical = norm.to_ascii_lowercase();
    #[cfg(not(windows))]
    let canonical = norm;

    let algo_lower = algorithm.to_ascii_lowercase();
    match algo_lower.as_str() {
        "sha256" | "sha256_normalized_path" | "path_sha256" | "sha256-path-v1" => {
            Ok(sha256_hex(canonical.as_bytes()))
        }
        other => Err(MasterError::Unauthorized(format!(
            "unsupported axon rootFingerprint algorithm '{other}'"
        ))),
    }
}

/// Validates an empty-arg `axon_status` payload strictly against locked project/root/baseline.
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

    let project = sb.get("project").and_then(Value::as_str).unwrap_or("");
    if project != expected_project {
        return Err(MasterError::Unauthorized(format!(
            "axon sessionBinding.project mismatch: expected '{expected_project}', got '{project}'"
        )));
    }
    let algo = sb
        .get("rootFingerprintAlgorithm")
        .or_else(|| sb.get("fingerprintAlgorithm"))
        .or_else(|| status_val.get("rootFingerprintAlgorithm"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            MasterError::Unauthorized("axon sessionBinding missing rootFingerprintAlgorithm".into())
        })?;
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
    let writer_enabled = sb
        .get("writerEnabled")
        .or_else(|| status_val.get("writerEnabled"))
        .or_else(|| {
            status_val
                .get("pool")
                .and_then(|p| p.get("summary"))
                .and_then(|s| s.get("writerEnabled"))
        })
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !writer_enabled {
        return Err(MasterError::Blocked(
            "axon writerEnabled is false; refusing phase dispatch".into(),
        ));
    }

    let caps = sb
        .get("capabilities")
        .or_else(|| status_val.get("capabilities"))
        .unwrap_or(&Value::Null);
    let hard_token_cap_supported = sb
        .get("hardTokenCapSupported")
        .or_else(|| caps.get("hardTokenCapSupported"))
        .or_else(|| status_val.get("hardTokenCapSupported"))
        .and_then(Value::as_bool);
    let worktree_isolation_enforced = sb
        .get("worktreeIsolationEnforced")
        .or_else(|| caps.get("worktreeIsolationEnforced"))
        .and_then(Value::as_bool)
        .or_else(|| {
            sb.get("isolation")
                .and_then(Value::as_str)
                .map(|s| s == "worktree")
        });
    let recursion_forbidden = sb
        .get("recursionForbidden")
        .or_else(|| caps.get("recursionForbidden"))
        .and_then(Value::as_bool);
    let free_pool_enforced = sb
        .get("freePoolEnforced")
        .or_else(|| caps.get("freePoolEnforced"))
        .and_then(Value::as_bool)
        .or_else(|| {
            sb.get("maxCostTier")
                .and_then(Value::as_str)
                .map(|s| s == "free_pool")
        });

    Ok(AxonStatusBinding {
        project: project.to_string(),
        root_fingerprint: reported_fp.to_ascii_lowercase(),
        fingerprint_algorithm: algo.to_string(),
        current_head: current_head.to_string(),
        writer_enabled,
        hard_token_cap_supported,
        worktree_isolation_enforced,
        recursion_forbidden,
        free_pool_enforced,
    })
}

/// Losslessly maps a validated master phase intent onto the negotiated `axon_phase` schema.
/// Blocks before send if any required constraint cannot be represented or guaranteed.
pub fn map_phase_intent_to_schema(
    validated_intent: &Value,
    axon_phase_schema: Option<&Value>,
    status_binding: &AxonStatusBinding,
) -> Result<Value, MasterError> {
    let intent = validated_intent
        .as_object()
        .ok_or_else(|| MasterError::Blocked("validated phase intent must be object".into()))?;
    let schema = axon_phase_schema
        .ok_or_else(|| MasterError::Blocked("missing negotiated axon_phase inputSchema".into()))?;
    let props = schema
        .get("properties")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            MasterError::Blocked("axon_phase inputSchema missing properties map".into())
        })?;
    let additional_allowed = schema
        .get("additionalProperties")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mut out = Map::new();
    let mut unmapped = Vec::new();

    // Direct / invariant-backed fields.
    for (field, invariant_ok) in [
        ("mode", false),
        ("goal", false),
        ("acceptanceCriteria", false),
        ("contextFiles", false),
        ("writableFiles", false),
        (
            "stopConditions",
            status_binding.hard_token_cap_supported == Some(true),
        ),
        (
            "maxCostTier",
            status_binding.free_pool_enforced == Some(true),
        ),
        (
            "isolation",
            status_binding.worktree_isolation_enforced == Some(true),
        ),
        (
            "forbidRecursion",
            status_binding.recursion_forbidden == Some(true),
        ),
    ] {
        if props.contains_key(field) {
            if let Some(v) = intent.get(field) {
                out.insert(field.to_string(), v.clone());
            }
        } else if !invariant_ok {
            unmapped.push(field.to_string());
        }
    }

    // Hard token cap lossless mapping (prefer top-level maxTotalTokens / requireHardTokenCap).
    let max_tok = intent
        .get("hardBudget")
        .and_then(|b| b.get("maxTotalTokens"))
        .and_then(Value::as_u64)
        .ok_or_else(|| MasterError::Blocked("intent missing hardBudget.maxTotalTokens".into()))?;
    if props.contains_key("maxTotalTokens") || props.contains_key("requireHardTokenCap") {
        if status_binding.hard_token_cap_supported == Some(false) {
            return Err(MasterError::Blocked(
                "axon backend reports hardTokenCapSupported=false".into(),
            ));
        }
        if props.contains_key("maxTotalTokens") {
            out.insert("maxTotalTokens".into(), Value::Number(max_tok.into()));
        } else {
            unmapped.push("maxTotalTokens".into());
        }
        if props.contains_key("requireHardTokenCap") {
            out.insert("requireHardTokenCap".into(), Value::Bool(true));
        }
    } else if props.contains_key("hardBudget") {
        out.insert("hardBudget".into(), intent["hardBudget"].clone());
    } else {
        unmapped.push("hardBudget.maxTotalTokens|maxTotalTokens".into());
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

/// Parses `axon_job_status` supporting both real nested `job.{status, usage}` and flat fields.
/// Returns `(is_terminal, tokens_used, usage_explicitly_unknown)`.
#[must_use]
pub fn parse_axon_job_terminal(status_val: &Value) -> (bool, Option<u64>, bool) {
    if let Some(job) = status_val.get("job").and_then(Value::as_object) {
        let st = job.get("status").and_then(Value::as_str).unwrap_or("");
        let terminal = matches!(st, "completed" | "failed" | "cancelled");
        let usage = job.get("usage").and_then(Value::as_object);
        let usage_known = usage
            .and_then(|u| u.get("usageKnown"))
            .and_then(Value::as_bool);
        let tokens = usage
            .and_then(|u| u.get("totalTokens"))
            .and_then(Value::as_u64);
        let explicitly_unknown = usage_known == Some(false) || (terminal && tokens.is_none());
        let known_tokens = if usage_known == Some(false) {
            None
        } else {
            tokens
        };
        return (terminal, known_tokens, explicitly_unknown);
    }
    let terminal = status_val.get("terminal").and_then(Value::as_bool) == Some(true)
        || status_val.get("status").and_then(Value::as_str) == Some("terminal");
    let tokens = status_val.get("tokens_used").and_then(Value::as_u64);
    (terminal, tokens, terminal && tokens.is_none())
}
