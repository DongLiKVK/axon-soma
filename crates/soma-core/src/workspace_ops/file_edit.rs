use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::SomaError;
use crate::text_match::{
    ReplaceHunk, apply_multi_replace, build_multi_hunk_unified_diff, format_edited_context_preview,
};

use super::path_guard::{
    build_unified_diff, normalize_workspace_rel_for_policy, optional_usize_arg, require_string_arg,
    resolve_safe_path,
};
use super::types::{EDIT_CONTEXT_ECHO_LINES, EDIT_CONTEXT_ECHO_MAX_BYTES};

pub(super) struct PreparedEdit {
    pub(super) rel: String,
    pub(super) target: PathBuf,
    pub(super) old_text: String,
    pub(super) new_text: String,
    pub(super) edit_count: usize,
    pub(super) normalized_indent_matches: usize,
    pub(super) edited_ranges: Vec<(usize, usize)>,
}

fn parse_replace_hunk(item: &Value, context: &str) -> Result<ReplaceHunk, SomaError> {
    let old_str = require_string_arg(item, "old_str")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let new_str = require_string_arg(item, "new_str")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let start_line = optional_usize_arg(item, "start_line")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let line_hint = optional_usize_arg(item, "line_hint")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let end_line = optional_usize_arg(item, "end_line")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let expected_occurrences = optional_usize_arg(item, "expected_occurrences")
        .map_err(|err| SomaError::InvalidRequest(format!("{context}: {err}")))?;
    let replace_all = item
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(ReplaceHunk {
        old_str,
        new_str,
        start_line: start_line.or(line_hint),
        end_line,
        expected_occurrences,
        replace_all,
    })
}

fn parse_hunks_array(edits_val: &Value, context: &str) -> Result<Vec<ReplaceHunk>, SomaError> {
    let Some(edits_arr) = edits_val.as_array() else {
        return Err(SomaError::InvalidRequest(format!(
            "{context} 'edits' must be an array"
        )));
    };
    if edits_arr.is_empty() {
        return Err(SomaError::InvalidRequest(format!(
            "{context} 'edits' array must not be empty"
        )));
    }
    let mut hunks = Vec::with_capacity(edits_arr.len());
    for (idx, item) in edits_arr.iter().enumerate() {
        hunks.push(parse_replace_hunk(item, &format!("{context}edits[{idx}]"))?);
    }
    Ok(hunks)
}

fn prepare_single_file_hunks(
    root: &Path,
    rel: String,
    hunks: &[ReplaceHunk],
) -> Result<PreparedEdit, SomaError> {
    let target = resolve_safe_path(root, &rel, false)?;
    if !target.is_file() {
        return Err(SomaError::InvalidRequest(format!(
            "edit target is not a file: {rel}"
        )));
    }
    let old_text = fs::read_to_string(&target)
        .map_err(|err| SomaError::Io(format!("read '{rel}' failed: {err}")))?;
    let result = apply_multi_replace(&rel, &old_text, hunks).map_err(SomaError::InvalidRequest)?;
    Ok(PreparedEdit {
        rel,
        target,
        old_text,
        new_text: result.new_text,
        edit_count: result.applied_replacements,
        normalized_indent_matches: result.normalized_indent_matches,
        edited_ranges: result.edited_ranges,
    })
}

pub(super) fn prepare_edit_file(root: &Path, args: &Value) -> Result<PreparedEdit, SomaError> {
    let rel = require_string_arg(args, "path")?;
    let hunks = if let Some(edits_val) = args.get("edits").filter(|v| !v.is_null()) {
        parse_hunks_array(edits_val, "edit_file ")?
    } else {
        vec![parse_replace_hunk(args, "edit_file")?]
    };
    prepare_single_file_hunks(root, rel, &hunks)
}

pub(super) fn prepare_multi_replace(
    root: &Path,
    args: &Value,
) -> Result<Vec<PreparedEdit>, SomaError> {
    if let Some(files_val) = args.get("files").filter(|v| !v.is_null()) {
        let Some(files_arr) = files_val.as_array() else {
            return Err(SomaError::InvalidRequest(
                "multi_replace 'files' must be an array".to_string(),
            ));
        };
        if files_arr.is_empty() {
            return Err(SomaError::InvalidRequest(
                "multi_replace 'files' array must not be empty".to_string(),
            ));
        }

        let mut seen_targets = HashSet::new();
        let mut prepared = Vec::with_capacity(files_arr.len());
        for (idx, item) in files_arr.iter().enumerate() {
            let rel = require_string_arg(item, "path")
                .map_err(|err| SomaError::InvalidRequest(format!("files[{idx}]: {err}")))?;
            let edits_val = item.get("edits").ok_or_else(|| {
                SomaError::InvalidRequest(format!("files[{idx}]: missing 'edits' array"))
            })?;
            let hunks = parse_hunks_array(edits_val, &format!("files[{idx}]."))?;
            let edit = prepare_single_file_hunks(root, rel.clone(), &hunks)?;
            if !seen_targets.insert(edit.target.clone()) {
                return Err(SomaError::InvalidRequest(format!(
                    "multi_replace duplicate target file '{rel}' in 'files' batch"
                )));
            }
            prepared.push(edit);
        }
        return Ok(prepared);
    }

    let rel = require_string_arg(args, "path")?;
    let edits_val = args.get("edits").ok_or_else(|| {
        SomaError::InvalidRequest(
            "multi_replace requires either 'files' or 'path' + 'edits'".to_string(),
        )
    })?;
    let hunks = parse_hunks_array(edits_val, "multi_replace ")?;
    Ok(vec![prepare_single_file_hunks(root, rel, &hunks)?])
}

pub(super) fn exec_edit_file(root: &Path, args: &Value) -> Result<(String, String), SomaError> {
    let prepared = prepare_edit_file(root, args)?;
    fs::write(&prepared.target, prepared.new_text.as_bytes())
        .map_err(|err| SomaError::Io(format!("write '{}' failed: {err}", prepared.rel)))?;
    let diff =
        build_multi_hunk_unified_diff(&prepared.rel, &prepared.old_text, &prepared.new_text, 3);
    let range_suffix = if let (Some(&(s, _)), Some(&(_, e))) = (
        prepared.edited_ranges.first(),
        prepared.edited_ranges.last(),
    ) {
        format!(" (L{s}..=L{e})")
    } else {
        String::new()
    };
    let mut summary = if prepared.normalized_indent_matches > 0 {
        format!(
            "Applied {} edit(s) to {}{range_suffix} [normalized_indent_match={}]",
            prepared.edit_count, prepared.rel, prepared.normalized_indent_matches
        )
    } else {
        format!(
            "Applied {} edit(s) to {}{range_suffix}",
            prepared.edit_count, prepared.rel
        )
    };
    let ctx = format_edited_context_preview(
        &prepared.new_text,
        &prepared.edited_ranges,
        EDIT_CONTEXT_ECHO_LINES,
        EDIT_CONTEXT_ECHO_MAX_BYTES,
    );
    if !ctx.is_empty() {
        summary.push('\n');
        summary.push_str(&ctx);
    }
    Ok((summary, diff))
}

pub(super) fn exec_multi_replace(root: &Path, args: &Value) -> Result<(String, String), SomaError> {
    // Validate and compute ALL files in memory before touching disk.
    let prepared = prepare_multi_replace(root, args)?;
    let mut total_replacements = 0usize;
    let mut total_normalized = 0usize;
    let mut diffs = Vec::with_capacity(prepared.len());
    let file_count = prepared.len();

    for edit in &prepared {
        fs::write(&edit.target, edit.new_text.as_bytes())
            .map_err(|err| SomaError::Io(format!("write '{}' failed: {err}", edit.rel)))?;
        total_replacements += edit.edit_count;
        total_normalized += edit.normalized_indent_matches;
        let diff = build_multi_hunk_unified_diff(&edit.rel, &edit.old_text, &edit.new_text, 3);
        if !diff.is_empty() {
            diffs.push(diff);
        }
    }

    let summary = if total_normalized > 0 {
        format!(
            "Applied {total_replacements} replacement(s) across {file_count} file(s) [normalized_indent_match={total_normalized}]"
        )
    } else {
        format!("Applied {total_replacements} replacement(s) across {file_count} file(s)")
    };
    Ok((summary, diffs.join("\n")))
}

pub(super) fn exec_write_file(root: &Path, args: &Value) -> Result<(String, String), SomaError> {
    let rel = require_string_arg(args, "path")?;
    let content = require_string_arg(args, "content")?;
    let target = resolve_safe_path(root, &rel, true)?;
    let old_text = if target.is_file() {
        fs::read_to_string(&target).unwrap_or_default()
    } else {
        String::new()
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|err| SomaError::Io(err.to_string()))?;
    }
    fs::write(&target, content.as_bytes())
        .map_err(|err| SomaError::Io(format!("write '{rel}' failed: {err}")))?;
    let diff = build_unified_diff(&rel, &old_text, &content);
    let summary = format!("Wrote {} bytes to {rel}", content.len());
    Ok((summary, diff))
}

fn is_protected_remove_rel_path(rel_norm: &str) -> bool {
    rel_norm
        .replace('\\', "/")
        .split('/')
        .any(|seg| seg.eq_ignore_ascii_case(".git") || seg.eq_ignore_ascii_case(".soma"))
}

#[cfg(windows)]
fn is_symlink_or_reparse_meta(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_symlink_or_reparse_meta(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

pub(super) fn exec_remove_file(root: &Path, args: &Value) -> Result<(String, String), SomaError> {
    let rel = require_string_arg(args, "path")?;
    let rel_norm = normalize_workspace_rel_for_policy(root, &rel);
    if is_protected_remove_rel_path(&rel) || is_protected_remove_rel_path(&rel_norm) {
        return Err(SomaError::InvalidRequest(format!(
            "remove_file refuses to delete protected path '{rel}'"
        )));
    }

    let canon_root = fs::canonicalize(root).map_err(|err| SomaError::Io(err.to_string()))?;
    // Inspect uncanonicalized entry inside canon_root first so symlinks/junctions are refused.
    let direct_path = canon_root.join(&rel_norm);
    if let Ok(direct_meta) = fs::symlink_metadata(&direct_path) {
        if is_symlink_or_reparse_meta(&direct_meta) {
            return Err(SomaError::InvalidRequest(format!(
                "remove_file refuses to delete symlink or reparse point '{rel_norm}'"
            )));
        }
        if !direct_meta.is_file() {
            return Err(SomaError::InvalidRequest(format!(
                "remove_file only deletes regular files, not directory '{rel_norm}'"
            )));
        }
    }

    let canon_target = resolve_safe_path(root, &rel, false)?;
    let canon_rel = canon_target
        .strip_prefix(&canon_root)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| rel_norm.clone());
    if is_protected_remove_rel_path(&canon_rel) {
        return Err(SomaError::InvalidRequest(format!(
            "remove_file refuses to delete protected path '{canon_rel}'"
        )));
    }

    let meta = fs::symlink_metadata(&canon_target)
        .map_err(|err| SomaError::Io(format!("stat '{rel_norm}' failed: {err}")))?;
    if is_symlink_or_reparse_meta(&meta) {
        return Err(SomaError::InvalidRequest(format!(
            "remove_file refuses to delete symlink or reparse point '{rel_norm}'"
        )));
    }
    if !meta.is_file() {
        return Err(SomaError::InvalidRequest(format!(
            "remove_file only deletes regular files, not directory '{rel_norm}'"
        )));
    }

    let file_len = meta.len();
    let old_text = if file_len <= 256 * 1024 {
        fs::read_to_string(&canon_target).unwrap_or_default()
    } else {
        String::new()
    };
    let diff = build_unified_diff(&canon_rel, &old_text, "");
    fs::remove_file(&canon_target)
        .map_err(|err| SomaError::Io(format!("remove '{canon_rel}' failed: {err}")))?;
    Ok((format!("Removed file {canon_rel} ({file_len} bytes)"), diff))
}
