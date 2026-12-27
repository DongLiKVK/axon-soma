//! Deterministic workspace snapshots (small full list & large directory skeleton).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) const SMALL_WORKSPACE_SNAPSHOT_MAX_FILES: usize = 25;
pub(crate) const SMALL_WORKSPACE_SNAPSHOT_MAX_DEPTH: usize = 4;
pub(crate) const SMALL_WORKSPACE_SNAPSHOT_MAX_BYTES: usize = 900;
const LARGE_SKELETON_MAX_FILES: usize = 1_200;
const LARGE_SKELETON_MAX_DEPTH: usize = 4;
const LARGE_SKELETON_MAX_BYTES: usize = 900;
const LARGE_SKELETON_MAX_ROOT_FILES: usize = 8;
const LARGE_SKELETON_MAX_ACTIVE_DIRS: usize = 10;
const LARGE_SKELETON_MAX_SAMPLE_FILES: usize = 3;

pub(crate) const SNAPSHOT_SKIP_DIRS: &[&str] = &[
    ".git",
    ".soma",
    "target",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "dist",
    "build",
    ".next",
    ".cache",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "vendor",
];

const PRIORITY_ENTRY_FILES: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "setup.py",
    "go.mod",
    "Makefile",
    "CMakeLists.txt",
    "README.md",
    "index.js",
    "index.ts",
    "main.py",
    "app.py",
    "src/lib.rs",
    "src/main.rs",
];

const LOW_PRIORITY_DIR_NAMES: &[&str] = &[
    "legacy",
    "deprecated",
    "old",
    "archive",
    "v1",
    "docs",
    "fixtures",
    "fixture",
    "examples",
    "benches",
    "changelog",
    "changelogs",
];

fn should_skip_dir(name: &str) -> bool {
    SNAPSHOT_SKIP_DIRS
        .iter()
        .any(|skip| skip.eq_ignore_ascii_case(name))
}

fn is_low_priority_dir(dir_key: &str) -> bool {
    dir_key.split('/').any(|seg| {
        LOW_PRIORITY_DIR_NAMES
            .iter()
            .any(|low| low.eq_ignore_ascii_case(seg))
    })
}

fn is_source_file(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    [
        ".rs", ".py", ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".go", ".java", ".c", ".cpp",
        ".h", ".hpp",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn collect_workspace_rel_files(
    workspace_root: &Path,
    max_depth: usize,
    max_files: usize,
) -> (Vec<String>, bool) {
    let mut stack: Vec<(PathBuf, usize)> = vec![(workspace_root.to_path_buf(), 0)];
    let mut files: Vec<String> = Vec::new();
    let mut capped = false;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if ft.is_dir() {
                if depth < max_depth && !should_skip_dir(name_str) {
                    stack.push((entry.path(), depth + 1));
                }
            } else if ft.is_file() {
                if name_str.eq_ignore_ascii_case(".DS_Store") {
                    continue;
                }
                let path = entry.path();
                let Ok(rel) = path.strip_prefix(workspace_root) else {
                    continue;
                };
                files.push(rel.to_string_lossy().replace('\\', "/"));
                if files.len() > max_files {
                    capped = true;
                    files.truncate(max_files);
                    files.sort();
                    return (files, capped);
                }
            }
        }
    }
    files.sort();
    (files, capped)
}

/// Scans a small workspace (up to 25 regular files, max depth 4, max 900 bytes joined)
/// and returns a compact sorted relative-path snapshot such as `"(3) README.md, src/a.py, src/b.py"`.
/// Returns `None` for empty workspaces, large repos, or unreadable roots.
#[must_use]
pub fn scan_small_workspace_snapshot(workspace_root: &Path) -> Option<String> {
    let (files, capped) = collect_workspace_rel_files(
        workspace_root,
        SMALL_WORKSPACE_SNAPSHOT_MAX_DEPTH,
        SMALL_WORKSPACE_SNAPSHOT_MAX_FILES,
    );
    if capped || files.is_empty() {
        return None;
    }
    let joined = files.join(", ");
    if joined.len() > SMALL_WORKSPACE_SNAPSHOT_MAX_BYTES {
        return None;
    }
    Some(format!("({}) {joined}", files.len()))
}

fn dir_key_for_file(rel: &str, expand_top: Option<&str>) -> Option<String> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() <= 1 {
        return None;
    }
    if let Some(top) = expand_top
        && parts[0] == top
        && parts.len() >= 3
    {
        return Some(format!("{}/{}", parts[0], parts[1]));
    }
    Some(parts[0].to_string())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let limit = max_bytes.saturating_sub(3);
    let mut end = limit.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// Scans a large workspace (up to 1,200 regular files, max depth 4) and builds a
/// deterministic compact skeleton (`<= 900` bytes) distinguishing root entry files,
/// active directories, and low-priority directories (`legacy`, `docs`, etc.).
/// Returns `None` for empty or unreadable directories.
#[must_use]
pub fn scan_large_workspace_skeleton(workspace_root: &Path) -> Option<String> {
    let (files, capped) = collect_workspace_rel_files(
        workspace_root,
        LARGE_SKELETON_MAX_DEPTH,
        LARGE_SKELETON_MAX_FILES,
    );
    if files.is_empty() {
        return None;
    }

    let file_set: BTreeSet<&str> = files.iter().map(String::as_str).collect();
    let mut root_files: Vec<String> = Vec::new();
    let mut root_seen: BTreeSet<String> = BTreeSet::new();
    for entry in PRIORITY_ENTRY_FILES {
        if file_set.contains(*entry) && root_seen.insert((*entry).to_string()) {
            root_files.push((*entry).to_string());
        }
        if root_files.len() >= LARGE_SKELETON_MAX_ROOT_FILES {
            break;
        }
    }
    if root_files.len() < LARGE_SKELETON_MAX_ROOT_FILES {
        for f in &files {
            if !f.contains('/') && root_seen.insert(f.clone()) {
                root_files.push(f.clone());
                if root_files.len() >= LARGE_SKELETON_MAX_ROOT_FILES {
                    break;
                }
            }
        }
    }

    // Decide whether to expand a single dominant container directory (`src`, `packages`, `crates`).
    let mut active_tops: BTreeSet<&str> = BTreeSet::new();
    for f in &files {
        if let Some((top, _)) = f.split_once('/')
            && !is_low_priority_dir(top)
        {
            active_tops.insert(top);
        }
    }
    let expand_top: Option<&str> = if active_tops.len() == 1 {
        let only = active_tops.iter().next().copied()?;
        let is_container = matches!(only, "src" | "packages" | "crates");
        let has_subdir = files
            .iter()
            .any(|f| f.starts_with(&format!("{only}/")) && f.matches('/').count() >= 2);
        (is_container && has_subdir).then_some(only)
    } else {
        None
    };

    let mut groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for f in &files {
        if let Some(key) = dir_key_for_file(f, expand_top) {
            groups.entry(key).or_default().push(f.as_str());
        }
    }

    let mut active_dirs: Vec<(String, Vec<&str>)> = Vec::new();
    let mut low_dirs: Vec<(String, usize)> = Vec::new();
    for (dir, items) in groups {
        if is_low_priority_dir(&dir) {
            low_dirs.push((dir, items.len()));
        } else {
            active_dirs.push((dir, items));
        }
    }
    active_dirs.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    low_dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let count_tag = if capped { "+" } else { "" };
    let mut parts: Vec<String> = Vec::new();
    if !root_files.is_empty() {
        parts.push(format!("root: [{}]", root_files.join(", ")));
    }
    if !active_dirs.is_empty() {
        let shown = active_dirs.len().min(LARGE_SKELETON_MAX_ACTIVE_DIRS);
        let mut rendered = Vec::with_capacity(shown + 1);
        for (dir, items) in active_dirs.iter().take(shown) {
            let mut src_names: Vec<&str> = items
                .iter()
                .filter(|p| is_source_file(p))
                .filter_map(|p| p.rsplit('/').next())
                .collect();
            src_names.sort();
            src_names.dedup();
            if src_names.is_empty() {
                src_names = items.iter().filter_map(|p| p.rsplit('/').next()).collect();
                src_names.sort();
                src_names.dedup();
            }
            let sample: Vec<&str> = src_names
                .iter()
                .take(LARGE_SKELETON_MAX_SAMPLE_FILES)
                .copied()
                .collect();
            let more = if items.len() > sample.len() {
                ", ..."
            } else {
                ""
            };
            rendered.push(format!(
                "{dir} ({}: {}{more})",
                items.len(),
                sample.join(", ")
            ));
        }
        if active_dirs.len() > shown {
            rendered.push(format!("+{} dirs", active_dirs.len() - shown));
        }
        parts.push(format!("active dirs: {}", rendered.join(", ")));
    }
    if !low_dirs.is_empty() {
        let rendered: Vec<String> = low_dirs
            .iter()
            .take(8)
            .map(|(d, n)| format!("{d} ({n})"))
            .collect();
        parts.push(format!("low-priority dirs: [{}]", rendered.join(", ")));
    }

    let head = format!("(~{}{count_tag} files)", files.len());
    let full = if parts.is_empty() {
        head
    } else {
        format!("{head} {}", parts.join("; "))
    };
    Some(truncate_utf8(&full, LARGE_SKELETON_MAX_BYTES))
}
