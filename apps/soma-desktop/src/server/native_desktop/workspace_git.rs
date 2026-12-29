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
    if !root.is_dir() {
        return None;
    }
    let cleaned = clean_display_path(root);
    let cwd = if cfg!(windows) && cleaned.len() < 250 {
        PathBuf::from(&cleaned)
    } else {
        root.to_path_buf()
    };
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .args(args);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(super::win_capture_cs::CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_worktrees_porcelain(raw: &str) -> Vec<WorkspaceWorktreeEntry> {
    let mut list = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_head: Option<String> = None;
    let mut cur_branch: Option<String> = None;

    let flush = |list: &mut Vec<WorkspaceWorktreeEntry>,
                 p: &mut Option<String>,
                 h: &mut Option<String>,
                 b: &mut Option<String>| {
        if let Some(path) = p.take() {
            // `git worktree list --porcelain` always emits the main worktree first.
            let is_main = list.is_empty();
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
    let status_ok = if let Some(status) =
        run_git_readonly(root, &["status", "--porcelain", "--untracked-files=all"])
    {
        for line in status.lines() {
            if line.len() < 2 {
                continue;
            }
            changed_count += 1;
            let bytes = line.as_bytes();
            let code = [bytes[0], bytes[1]];
            if code == *b"??" {
                untracked_count += 1;
            } else if bytes[0] != b' '
                && !matches!(&code, b"UU" | b"AA" | b"DD" | b"AU" | b"UA" | b"DU" | b"UD")
            {
                staged_count += 1;
            }
        }
        true
    } else {
        false
    };

    let worktrees = run_git_readonly(root, &["worktree", "list", "--porcelain"])
        .map(|raw| parse_worktrees_porcelain(&raw))
        .unwrap_or_default();

    WorkspaceGitInfoResponse {
        ok: status_ok,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_worktrees_marks_first_entry_as_main() {
        let raw = "worktree /repo/main\nHEAD 1111111\nbranch refs/heads/main\n\nworktree /repo/feat\nHEAD 2222222\nbranch refs/heads/feat\n";
        let list = parse_worktrees_porcelain(raw);
        assert_eq!(list.len(), 2);
        assert!(list[0].is_main);
        assert!(!list[1].is_main);
    }

    #[test]
    fn probe_git_info_handles_nonexistent_and_non_git_dirs() {
        let missing = Path::new(r"Z:\definitely-nonexistent-axon-soma-dir-xyz\测试 空格");
        let resp = probe_git_info_blocking(missing);
        assert!(resp.ok);
        assert!(!resp.is_git);
        assert!(resp.worktrees.is_empty());

        let tmp = tempfile::TempDir::new().expect("tempdir");
        let plain = tmp.path().join("非 git 目录 空格");
        std::fs::create_dir_all(&plain).expect("create plain dir");
        let resp = probe_git_info_blocking(&plain);
        assert!(resp.ok);
        assert!(!resp.is_git);
        assert_eq!(resp.changed_count, 0);
    }
}
