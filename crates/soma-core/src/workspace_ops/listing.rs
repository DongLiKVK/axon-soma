use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::path_guard::{path_explicitly_targets_soma, require_string_arg, resolve_safe_path};
use super::symbols::gather_target_files;
use super::types::{DEFAULT_MAX_LIST_ENTRIES, SKIP_DIRS};
use crate::SomaError;

pub(super) fn exec_glob_files(root: &Path, args: &Value) -> Result<String, SomaError> {
    let pattern = require_string_arg(args, "pattern")?;
    let trimmed_pattern = pattern.trim();
    if trimmed_pattern.is_empty() {
        return Err(SomaError::InvalidRequest(
            "glob pattern must not be empty".to_string(),
        ));
    }
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let respect_gitignore = args
        .get("respect_gitignore")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let sort_by = args
        .get("sort_by")
        .and_then(Value::as_str)
        .unwrap_or("path")
        .trim()
        .to_ascii_lowercase();
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_LIST_ENTRIES, |v| (v as usize).clamp(1, 500));

    let include_soma = path_explicitly_targets_soma(rel, Some(trimmed_pattern));
    let dir = resolve_safe_path(root, rel, false)?;
    let canon_root = fs::canonicalize(root).map_err(|e| SomaError::Io(e.to_string()))?;
    let mut matches = gather_target_files(
        &canon_root,
        &dir,
        respect_gitignore,
        Some(trimmed_pattern),
        None,
        include_soma,
    );

    if sort_by == "mtime" {
        let mut keyed: Vec<(std::time::SystemTime, String)> = matches
            .into_iter()
            .map(|p| {
                let mtime = fs::metadata(canon_root.join(&p))
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (mtime, p)
            })
            .collect();
        keyed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        matches = keyed.into_iter().map(|(_, p)| p).collect();
    } else {
        matches.sort();
    }

    if matches.is_empty() {
        return Ok("(no matches)".to_string());
    }
    let total = matches.len();
    let truncated = total > max_results;
    matches.truncate(max_results);
    let mut out = matches.join("\n");
    if truncated {
        out.push_str(&format!(
            "\n... [truncated: showing {max_results} of {total} matches]"
        ));
    }
    Ok(out)
}

pub(super) fn exec_list_files(root: &Path, args: &Value) -> Result<String, SomaError> {
    let rel = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let max_entries = args
        .get("max_entries")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_MAX_LIST_ENTRIES, |v| {
            (v as usize).clamp(1, DEFAULT_MAX_LIST_ENTRIES)
        });
    let include_soma = path_explicitly_targets_soma(rel, None);
    let dir = resolve_safe_path(root, rel, false)?;
    let canon_root = fs::canonicalize(root).map_err(|e| SomaError::Io(e.to_string()))?;
    let mut visited = HashSet::new();
    visited.insert(dir.clone());
    let mut out = Vec::new();
    collect_files(
        &canon_root,
        &dir,
        max_entries,
        include_soma,
        &mut visited,
        &mut out,
    );
    Ok(if out.is_empty() {
        "(empty)".to_string()
    } else {
        out.join("\n")
    })
}

fn collect_files(
    canon_root: &Path,
    dir: &Path,
    limit: usize,
    include_soma: bool,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<String>,
) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= limit {
            break;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let Ok(canon_entry) = fs::canonicalize(&path) else {
            // Skip dangling symlinks or unreadable entries.
            continue;
        };
        if !canon_entry.starts_with(canon_root) {
            continue;
        }
        let is_dir = if meta.file_type().is_symlink() {
            canon_entry.is_dir()
        } else {
            meta.is_dir()
        };
        if is_dir {
            if SKIP_DIRS.contains(&name)
                || (name == ".soma" && !include_soma)
                || !visited_dirs.insert(canon_entry.clone())
            {
                continue;
            }
            collect_files(
                canon_root,
                &canon_entry,
                limit,
                include_soma,
                visited_dirs,
                out,
            );
        } else if let Ok(rel) = path.strip_prefix(canon_root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// One workspace file or directory entry returned by file autocomplete indexing.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceFileItem {
    pub path: String,
    pub is_dir: bool,
}

/// Workspace file autocomplete payload returned by `GET /v1/workspace/files`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceFilesResponse {
    pub workspace_root: String,
    pub files: Vec<WorkspaceFileItem>,
    pub truncated: bool,
}

fn is_ignored_autocomplete_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "target"
            | "node_modules"
            | ".soma"
            | ".local"
            | "dist"
            | "build"
            | "__pycache__"
            | ".venv"
            | ".next"
            | ".turbo"
    )
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = needle.chars();
    let Some(mut target) = chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == target {
            if let Some(next) = chars.next() {
                target = next;
            } else {
                return true;
            }
        }
    }
    false
}

fn score_workspace_entry(item: &WorkspaceFileItem, q_lower: &str) -> Option<(u8, usize, String)> {
    if q_lower.is_empty() {
        let dir_rank = u8::from(item.is_dir);
        return Some((dir_rank, item.path.len(), item.path.clone()));
    }
    let path_lower = item.path.to_lowercase();
    let base_lower = path_lower.rsplit('/').next().unwrap_or(&path_lower);
    let rank = if base_lower == q_lower {
        0
    } else if base_lower.starts_with(q_lower) {
        1
    } else if base_lower.contains(q_lower) {
        2
    } else if path_lower.contains(q_lower) {
        3
    } else if is_subsequence(q_lower, &path_lower) {
        4
    } else {
        return None;
    };
    Some((rank, item.path.len(), item.path.clone()))
}

/// Scans `root` (bounded depth/entries) and returns ranked file/directory autocomplete matches.
#[must_use]
pub fn collect_workspace_files(
    root: &Path,
    query: &str,
    limit: usize,
) -> (Vec<WorkspaceFileItem>, bool) {
    const MAX_DEPTH: usize = 6;
    const MAX_SCANNED: usize = 2_500;

    let mut queue = std::collections::VecDeque::new();
    queue.push_back((root.to_path_buf(), 0usize));
    let mut scanned: usize = 0;
    let mut truncated = false;
    let mut collected = Vec::new();

    while let Some((dir, depth)) = queue.pop_front() {
        if depth > MAX_DEPTH {
            continue;
        }
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry_res in read_dir {
            let Ok(entry) = entry_res else {
                continue;
            };
            scanned += 1;
            if scanned > MAX_SCANNED {
                truncated = true;
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let is_dir = ft.is_dir();
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_dir && is_ignored_autocomplete_dir(&name) {
                continue;
            }
            let entry_path = entry.path();
            let Ok(rel) = entry_path.strip_prefix(root) else {
                continue;
            };
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            if rel_str.is_empty() {
                continue;
            }
            collected.push(WorkspaceFileItem {
                path: rel_str,
                is_dir,
            });
            if is_dir && depth < MAX_DEPTH {
                queue.push_back((entry_path, depth + 1));
            }
        }
        if truncated {
            break;
        }
    }

    let q_lower = query.to_lowercase();
    let mut scored: Vec<((u8, usize, String), WorkspaceFileItem)> = collected
        .into_iter()
        .filter_map(|item| score_workspace_entry(&item, &q_lower).map(|key| (key, item)))
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0));
    let files = scored
        .into_iter()
        .take(limit)
        .map(|(_, item)| item)
        .collect();
    (files, truncated)
}
