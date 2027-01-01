use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::SomaError;

use super::path_guard::{build_unified_diff, resolve_safe_path};
use super::truncation::floor_char_boundary;
use super::types::{
    ApplyWorktreeRequest, GitCommitRequest, LocalWorkspaceOps, PrDraftRequest, PrDraftResponse,
    WorkspaceActionResponse, WorkspaceGitStatus,
};

pub(super) fn workspace_git(root: &Path, args: &[&str]) -> Result<String, SomaError> {
    let output = Command::new("git")
        .current_dir(root)
        // Avoid index refresh writes on review and treat file arguments literally.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(args)
        .output()
        .map_err(|err| SomaError::Io(format!("run git: {err}")))?;
    if !output.status.success() {
        return Err(SomaError::Io(format!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn current_branch(root: &Path) -> Result<String, SomaError> {
    // An unborn branch has a symbolic HEAD but no commit to resolve.
    workspace_git(root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .or_else(|_| workspace_git(root, &["symbolic-ref", "--short", "HEAD"]))
        .map(|branch| branch.trim().to_owned())
}

fn changed_paths(root: &Path) -> Result<Vec<String>, SomaError> {
    let status = workspace_git(root, &["status", "--porcelain", "-z", "-uall"])?;
    let mut entries = status.split_terminator('\0');
    let mut paths = Vec::new();
    while let Some(entry) = entries.next() {
        if let Some(path) = entry.get(3..) {
            paths.push(path.to_owned());
            // With -z the old rename/copy path follows the destination.
            if entry[..2].contains(['R', 'C']) {
                entries.next();
            }
        }
    }
    Ok(paths)
}

fn action_path(root: &Path, rel: &str) -> Result<PathBuf, SomaError> {
    if rel.trim() != rel
        || rel.starts_with('\\')
        || rel.contains(['\0', ':'])
        || rel
            .split(['/', '\\'])
            .any(|part| part == ".." || part.eq_ignore_ascii_case(".git"))
        || Path::new(rel).file_name().is_none()
    {
        return Err(SomaError::InvalidRequest(format!(
            "unsafe file path: {rel}"
        )));
    }
    let resolved = resolve_safe_path(root, rel, true)?;
    // Do not redirect an owned file to another file, even via a dangling link.
    if root
        .join(rel)
        .ancestors()
        .take_while(|p| *p != root)
        .any(Path::is_symlink)
    {
        return Err(SomaError::InvalidRequest(format!(
            "symlink in file path: {rel}"
        )));
    }
    Ok(resolved)
}

pub(super) fn is_git_worktree(root: &Path) -> bool {
    let output = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["rev-parse", "--is-inside-work-tree"])
        .output();
    matches!(
        output,
        Ok(out) if out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "true"
    )
}

impl LocalWorkspaceOps {
    pub fn git_review_diff(&self) -> Result<WorkspaceGitStatus, SomaError> {
        let root = self.workspace_root();
        if !is_git_worktree(&root) {
            return Ok(WorkspaceGitStatus {
                workspace_root: root.display().to_string(),
                is_git: false,
                branch: String::new(),
                head_sha: String::new(),
                clean: true,
                changed_files: Vec::new(),
                diff_text: String::new(),
                summary: super::diff_parse::DiffSummary::default(),
                parsed_files: Vec::new(),
            });
        }
        let changed_files = changed_paths(&root)?;
        let diff_text = workspace_git(&root, &["diff"])?;
        let (summary, parsed_files) = super::diff_parse::parse_unified_diff(&diff_text);
        Ok(WorkspaceGitStatus {
            workspace_root: root.display().to_string(),
            is_git: true,
            branch: current_branch(&root)?,
            head_sha: workspace_git(&root, &["rev-parse", "--short", "HEAD"])
                .unwrap_or_default()
                .trim()
                .to_owned(),
            clean: changed_files.is_empty(),
            changed_files,
            diff_text,
            summary,
            parsed_files,
        })
    }

    pub fn apply_worktree_files(
        &self,
        req: &ApplyWorktreeRequest,
    ) -> Result<WorkspaceActionResponse, SomaError> {
        let root = self.workspace_root();
        let source = Path::new(&req.worktree_path);
        if !source.is_dir() || !(1..=32).contains(&req.owned_files.len()) {
            return Err(SomaError::InvalidRequest(
                "expected a worktree directory and 1..=32 owned files".into(),
            ));
        }
        let source = source
            .canonicalize()
            .map_err(|e| SomaError::Io(e.to_string()))?;
        let mut copies = Vec::new();
        let mut diffs = Vec::new();
        for rel in &req.owned_files {
            let from = action_path(&source, rel)?;
            let to = action_path(&root, rel)?;
            if !from.is_file() {
                continue;
            }
            let old = match fs::read(&to) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(SomaError::Io(e.to_string())),
            };
            let new = fs::read(&from).map_err(|e| SomaError::Io(e.to_string()))?;
            diffs.push(build_unified_diff(
                rel,
                &String::from_utf8_lossy(&old),
                &String::from_utf8_lossy(&new),
            ));
            copies.push((rel.clone(), to, new));
        }
        // Validate the entire batch before creating even the first directory.
        let mut files = Vec::new();
        for (rel, to, bytes) in copies {
            if req.confirmed {
                if let Some(parent) = to.parent() {
                    fs::create_dir_all(parent).map_err(|e| SomaError::Io(e.to_string()))?;
                }
                fs::write(to, bytes).map_err(|e| SomaError::Io(e.to_string()))?;
            }
            files.push(rel);
        }
        let (status, message) = if req.confirmed {
            ("applied", "Applied worktree files.")
        } else {
            ("preview", "Worktree preview; no files written.")
        };
        Ok(WorkspaceActionResponse {
            status: status.into(),
            confirmed: req.confirmed,
            message: message.into(),
            files,
            diff_preview: Some(diffs.join("\n")),
            commit_sha: None,
        })
    }

    pub fn git_commit_confirmed(
        &self,
        req: &GitCommitRequest,
    ) -> Result<WorkspaceActionResponse, SomaError> {
        if req.message.trim().is_empty() || req.message.contains('\0') {
            return Err(SomaError::InvalidRequest("invalid commit message".into()));
        }
        let root = self.workspace_root();
        if !is_git_worktree(&root) {
            return Err(SomaError::InvalidRequest("not a git repository".into()));
        }
        for file in &req.files {
            action_path(&root, file)?;
        }
        let mut response = WorkspaceActionResponse {
            status: "preview".into(),
            confirmed: req.confirmed,
            message: req.message.clone(),
            files: req.files.clone(),
            diff_preview: None,
            commit_sha: None,
        };
        if !req.confirmed {
            response.diff_preview = Some(workspace_git(&root, &["status", "--porcelain"])?);
            return Ok(response);
        }
        if req.files.is_empty() {
            workspace_git(&root, &["add", "-A"])?;
        } else {
            let mut args = vec!["add", "--"];
            args.extend(req.files.iter().map(String::as_str));
            workspace_git(&root, &args)?;
        }
        workspace_git(&root, &["commit", "-m", &req.message])?;
        let sha = workspace_git(&root, &["rev-parse", "--short", "HEAD"])?;
        response.status = "committed".into();
        response.commit_sha = Some(sha.trim().to_owned());
        Ok(response)
    }

    pub fn build_pr_draft(&self, req: &PrDraftRequest) -> Result<PrDraftResponse, SomaError> {
        let root = self.workspace_root();
        if !is_git_worktree(&root) {
            return Err(SomaError::InvalidRequest("not a git repository".into()));
        }
        let head_branch = current_branch(&root)?;
        let base_branch = req.base_branch.as_deref().unwrap_or("main").to_owned();
        let mut changed_files = changed_paths(&root)?;
        let mut diff_stat = workspace_git(&root, &["diff", "--stat"])?;
        if changed_files.is_empty() {
            let range = format!("{base_branch}..HEAD");
            if let Ok(names) = workspace_git(
                &root,
                &[
                    "diff",
                    "--name-only",
                    "-z",
                    "--end-of-options",
                    &range,
                    "--",
                ],
            ) {
                changed_files = names.split_terminator('\0').map(str::to_owned).collect();
                diff_stat =
                    workspace_git(&root, &["diff", "--stat", "--end-of-options", &range, "--"])?;
            }
        }
        let title = req
            .title
            .clone()
            .unwrap_or_else(|| format!("Merge {head_branch} into {base_branch}"));
        let mut body_markdown = format!("## Summary\n\n{title}\n\n## Changes\n\n");
        for path in &changed_files {
            body_markdown.push_str(&format!("- `{path}`\n"));
        }
        body_markdown.push_str("\n## Verification\n\n- [ ] Run tests and review the diff.\n");
        Ok(PrDraftResponse {
            title,
            base_branch,
            head_branch,
            changed_files,
            diff_stat,
            body_markdown,
            push_executed: false,
            notice: "Draft generated locally; no git push was executed.".into(),
        })
    }

    pub(super) fn exec_git_status(&self) -> Result<String, SomaError> {
        let status = self.git_review_diff()?;
        if !status.is_git {
            return Err(SomaError::Io(
                "git status failed: not a git repository".into(),
            ));
        }
        let mut out = format!(
            "branch: {}\nhead: {}\nclean: {}",
            status.branch,
            if status.head_sha.is_empty() {
                "(unborn)"
            } else {
                &status.head_sha
            },
            status.clean
        );
        if !status.changed_files.is_empty() {
            out.push_str("\nchanged_files:\n");
            for file in &status.changed_files {
                out.push_str(&format!("- {file}\n"));
            }
        }
        Ok(out.trim_end().to_string())
    }

    pub(super) fn exec_git_diff(&self, args: &Value) -> Result<String, SomaError> {
        let staged = args.get("staged").and_then(Value::as_bool).unwrap_or(false);
        let max_bytes = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .map_or(32 * 1024, |n| (n as usize).clamp(256, 128 * 1024));
        let path_filter = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let diff_text = if !staged && path_filter.is_none() {
            let status = self.git_review_diff()?;
            if !status.is_git {
                return Err(SomaError::Io(
                    "git status failed: not a git repository".into(),
                ));
            }
            status.diff_text
        } else {
            let root = self.workspace_root();
            let mut git_args = vec!["diff"];
            if staged {
                git_args.push("--cached");
            }
            if let Some(rel) = path_filter {
                let _ = resolve_safe_path(&root, rel, true)?;
                git_args.push("--");
                git_args.push(rel);
            }
            workspace_git(&root, &git_args)?
        };

        if diff_text.trim().is_empty() {
            return Ok("(no diff)".to_string());
        }
        if diff_text.len() > max_bytes {
            let end = floor_char_boundary(&diff_text, max_bytes);
            Ok(format!(
                "{}\n... [diff truncated at {max_bytes} bytes]",
                &diff_text[..end]
            ))
        } else {
            Ok(diff_text.trim_end().to_string())
        }
    }
}
