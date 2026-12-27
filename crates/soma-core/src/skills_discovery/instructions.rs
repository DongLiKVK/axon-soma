use std::fs;
use std::path::{Path, PathBuf};

use super::catalog::truncate_utf8;
use super::types::{
    INSTRUCTION_FILENAMES, MAX_INSTRUCTION_WALK_DEPTH, SKIPPED_DIRS, WorkspaceInstructionEntry,
    WorkspaceInstructionsReport,
};

/// Discovers multi-level `AGENTS.md` / `CLAUDE.md` instructions in deterministic order:
/// `global_dir` -> `workspace_root` -> subdirectories (sorted walk, max depth 4, skipping
/// `.git`, `target`, `node_modules`, and `.soma`).
///
/// In each directory, `AGENTS.md` takes precedence over `CLAUDE.md`. Total content bytes across
/// all returned entries are capped at `max_bytes` using UTF-8-safe truncation.
#[must_use]
pub fn discover_workspace_instructions(
    workspace_root: &Path,
    global_dir: Option<&Path>,
    max_bytes: usize,
) -> WorkspaceInstructionsReport {
    let mut candidates: Vec<(String, PathBuf)> = Vec::new();

    if let Some(global) = global_dir
        && global.is_dir()
    {
        candidates.push(("global".to_string(), global.to_path_buf()));
    }

    if workspace_root.is_dir() {
        candidates.push(("workspace".to_string(), workspace_root.to_path_buf()));
        collect_sorted_subdirs(workspace_root, 0, &mut candidates);
    }

    let mut entries = Vec::new();
    let mut total_bytes = 0usize;
    let mut report_truncated = false;

    for (scope, dir) in candidates {
        let Some((filename, file_path)) = find_instruction_file(&dir) else {
            continue;
        };
        let Ok(raw_content) = fs::read_to_string(&file_path) else {
            continue;
        };

        let remaining = max_bytes.saturating_sub(total_bytes);
        if remaining == 0 {
            if !raw_content.is_empty() {
                report_truncated = true;
            }
            break;
        }

        let (slice, was_truncated) = truncate_utf8(&raw_content, remaining);
        if was_truncated {
            report_truncated = true;
            if slice.is_empty() {
                break;
            }
        }

        let content = slice.to_string();
        total_bytes += content.len();
        entries.push(WorkspaceInstructionEntry {
            source_path: file_path.display().to_string(),
            scope,
            filename,
            content,
            truncated: was_truncated,
        });

        if was_truncated {
            break;
        }
    }

    let combined_prompt = format_combined_instructions(&entries);

    WorkspaceInstructionsReport {
        entries,
        combined_prompt,
        total_bytes,
        truncated: report_truncated,
    }
}

fn collect_sorted_subdirs(dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    if depth >= MAX_INSTRUCTION_WALK_DEPTH {
        return;
    }

    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };

    let mut children: Vec<(String, PathBuf)> = read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            if file_type.is_symlink() || !file_type.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if SKIPPED_DIRS.contains(&name.as_str()) {
                return None;
            }
            Some((name, entry.path()))
        })
        .collect();

    children.sort_by(|a, b| a.0.cmp(&b.0));

    for (_, child_path) in children {
        out.push(("subdir".to_string(), child_path.clone()));
        collect_sorted_subdirs(&child_path, depth + 1, out);
    }
}

fn find_instruction_file(dir: &Path) -> Option<(String, PathBuf)> {
    for &filename in INSTRUCTION_FILENAMES {
        let candidate = dir.join(filename);
        if candidate.is_file() {
            return Some((filename.to_string(), candidate));
        }
    }
    None
}

fn format_combined_instructions(entries: &[WorkspaceInstructionEntry]) -> String {
    if entries.is_empty() {
        return String::new();
    }

    entries
        .iter()
        .map(|entry| {
            format!(
                "<!-- instructions: {} ({}) -->\n{}",
                entry.scope, entry.source_path, entry.content
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}
