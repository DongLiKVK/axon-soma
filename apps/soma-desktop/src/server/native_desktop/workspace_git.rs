use std::path::{Path, PathBuf};

use http::{Response, StatusCode};
use serde::Serialize;

use crate::DesktopError;

use super::super::{DesktopBody, error_response, json_response};
use super::clean_display_path;

#[derive(Debug, Serialize)]
struct WorkspaceWorktreeEntry {
    path: String,
    head: Option<String>,
    branch: Option<String>,
    is_main: bool,
}

#[derive(Debug, Serialize)]
struct WorkspaceGitInfoResponse {
    ok: bool,
    workspace_root: String,
    is_git: bool,
    branch: Option<String>,
    head_sha: Option<String>,
    changed_count: usize,
    staged_count: usize,
    untracked_count: usize,
    worktrees: Vec<WorkspaceWorktreeEntry>,
}

fn run_git_readonly(root: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_worktrees_porcelain(raw: &str, main_root: &Path) -> Vec<WorkspaceWorktreeEntry> {
    let main_norm = clean_display_path(
        &std::fs::canonicalize(main_root).unwrap_or_else(|_| main_root.to_path_buf()),
    )
    .replace('\\', "/")
    .to_lowercase();
    let mut list = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_head: Option<String> = None;
    let mut cur_branch: Option<String> = None;

    let flush = |list: &mut Vec<WorkspaceWorktreeEntry>,
                 p: &mut Option<String>,
                 h: &mut Option<String>,
                 b: &mut Option<String>| {
        if let Some(path) = p.take() {
            let norm = path.replace('\\', "/").to_lowercase();
            let is_main = norm.trim_end_matches('/') == main_norm.trim_end_matches('/');
            list.push(WorkspaceWorktreeEntry {
                path,
                head: h.take(),
                branch: b.take(),
                is_main,
            });
        } else {
            *h = None;
            *b = None;
        }
    };

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush(&mut list, &mut cur_path, &mut cur_head, &mut cur_branch);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("worktree ") {
            flush(&mut list, &mut cur_path, &mut cur_head, &mut cur_branch);
            cur_path = Some(rest.trim().to_string());
        } else if let Some(rest) = trimmed.strip_prefix("HEAD ") {
            let sha = rest.trim();
            cur_head = Some(sha.chars().take(7).collect());
        } else if let Some(rest) = trimmed.strip_prefix("branch ") {
            let b = rest.trim();
            cur_branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        }
    }
    flush(&mut list, &mut cur_path, &mut cur_head, &mut cur_branch);
    list
}

pub(in crate::server) async fn handle_workspace_git_info(
    workspace_root: PathBuf,
) -> Response<DesktopBody> {
    match tokio::task::spawn_blocking(move || probe_git_info_blocking(&workspace_root)).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(_) => error_response(DesktopError::Io(
            "workspace git info task failed".to_string(),
        )),
    }
}

fn probe_git_info_blocking(root: &Path) -> WorkspaceGitInfoResponse {
    let ws_display = clean_display_path(root);
    let is_git = run_git_readonly(root, &["rev-parse", "--is-inside-work-tree"])
        .is_some_and(|s| s.trim() == "true");
    if !is_git {
        return WorkspaceGitInfoResponse {
            ok: true,
            workspace_root: ws_display,
            is_git: false,
            branch: None,
            head_sha: None,
            changed_count: 0,
            staged_count: 0,
            untracked_count: 0,
            worktrees: Vec::new(),
        };
    }

    let branch = run_git_readonly(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .or_else(|| run_git_readonly(root, &["symbolic-ref", "--short", "HEAD"]))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let head_sha = run_git_readonly(root, &["rev-parse", "--short", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut changed_count = 0usize;
    let mut staged_count = 0usize;
    let mut untracked_count = 0usize;
    if let Some(status) = run_git_readonly(root, &["status", "--porcelain"]) {
        for line in status.lines() {
            if line.len() < 2 {
                continue;
            }
            changed_count += 1;
            let bytes = line.as_bytes();
            if bytes[0] == b'?' && bytes[1] == b'?' {
                untracked_count += 1;
            } else if bytes[0] != b' ' {
                staged_count += 1;
            }
        }
    }

    let worktrees = run_git_readonly(root, &["worktree", "list", "--porcelain"])
        .map(|raw| parse_worktrees_porcelain(&raw, root))
        .unwrap_or_default();

    WorkspaceGitInfoResponse {
        ok: true,
        workspace_root: ws_display,
        is_git: true,
        branch,
        head_sha,
        changed_count,
        staged_count,
        untracked_count,
        worktrees,
    }
}
