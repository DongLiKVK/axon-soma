use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::SomaError;
use crate::text_match::build_multi_hunk_unified_diff;

/// Resolves a relative or workspace-internal absolute path strictly inside `root`, rejecting
/// escapes, traversal, ADS, DOS device names, UNC/device paths, and symlink/junction escapes.
pub fn resolve_safe_path(
    root: &Path,
    rel: &str,
    allow_missing: bool,
) -> Result<PathBuf, SomaError> {
    if rel.contains('\0') {
        return Err(SomaError::InvalidRequest(
            "path contains NUL byte".to_string(),
        ));
    }
    let normalized = rel.trim();
    match crate::sandbox::validate_workspace_path(root, Path::new(normalized), allow_missing) {
        Ok(path) => Ok(path),
        Err(violation) => match violation.kind {
            crate::sandbox::SandboxViolationKind::AbsolutePathOutsideWorkspace => {
                Err(SomaError::InvalidRequest(format!(
                    "path outside workspace sandbox: {rel} (use a workspace-relative path instead)"
                )))
            }
            crate::sandbox::SandboxViolationKind::InvalidWorkspace
                if violation.detail.contains("path not found") =>
            {
                Err(SomaError::InvalidRequest(format!("path not found: {rel}")))
            }
            _ => Err(SomaError::InvalidRequest(violation.to_string())),
        },
    }
}

/// Normalizes a workspace-relative or workspace-internal absolute path into a forward-slash
/// workspace-relative path for glob/allowlist policy matching.
pub(crate) fn normalize_workspace_rel_for_policy(root: &Path, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ".".to_string();
    }
    if let Ok(resolved) = crate::sandbox::validate_workspace_path(root, Path::new(trimmed), true)
        && let Ok(canon_root) = fs::canonicalize(root)
        && let Ok(rel) = resolved.strip_prefix(&canon_root)
    {
        let s = rel.to_string_lossy().replace('\\', "/");
        return if s.is_empty() { ".".to_string() } else { s };
    }
    trimmed.replace('\\', "/")
}

/// Generates a compact, readable unified diff between `old_text` and `new_text`.
#[must_use]
pub fn build_unified_diff(path: &str, old_text: &str, new_text: &str) -> String {
    build_multi_hunk_unified_diff(path, old_text, new_text, 3)
}

pub(super) fn extract_multi_replace_paths(args: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(p) = args
        .get("path")
        .or_else(|| args.get("file_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        paths.push(p.to_string());
    }
    if let Some(files) = args.get("files").and_then(Value::as_array) {
        for item in files {
            if let Some(p) = item
                .get("path")
                .or_else(|| item.get("file_path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                paths.push(p.to_string());
            }
        }
    }
    paths
}

pub(super) fn require_string_arg(args: &Value, key: &str) -> Result<String, SomaError> {
    args.get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| SomaError::InvalidRequest(format!("missing string argument '{key}'")))
}

pub(super) fn optional_usize_arg(args: &Value, key: &str) -> Result<Option<usize>, SomaError> {
    let Some(val) = args.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Some(n) = val.as_u64() else {
        return Err(SomaError::InvalidRequest(format!(
            "argument '{key}' must be a non-negative integer"
        )));
    };
    Ok(Some(n as usize))
}

pub(super) fn path_explicitly_targets_soma(rel: &str, pattern: Option<&str>) -> bool {
    let seg_is_soma = |s: &str| s.split(['/', '\\']).any(|seg| seg == ".soma");
    if seg_is_soma(rel) {
        return true;
    }
    if let Some(pat) = pattern {
        let norm = pat.replace('\\', "/");
        if norm.contains(".soma/") || seg_is_soma(&norm) {
            return true;
        }
    }
    false
}
