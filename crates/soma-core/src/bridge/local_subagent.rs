//! Soma native in-process subagent runtime (fallback when `axon-rs :4771` is offline or disabled).

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use axon_ops_adapter::{PermissionMode, WorkspacePermissionRules};
use axon_protocol::ToolCallRequest;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::SessionBridge;
use crate::{
    BridgeConfig, BridgeEvent, CreateSessionRequest, HookEventV1, MAX_SUBAGENT_DEPTH, SomaError,
    SubmitTurnRequest,
};

/// Execution backend chosen for a delegated subagent job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentExecutionMode {
    AxonEngine,
    LocalInProcess,
}

/// Persistent status snapshot for a local or remote delegated subagent job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedSubagentJob {
    pub job_id: String,
    pub parent_session_id: String,
    pub mode: SubagentExecutionMode,
    pub role: String,
    pub status: String,
    pub prompt_preview: String,
    #[serde(default)]
    pub owned_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub total_tokens: u64,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default)]
    pub stop_hook_fired: bool,
}

impl TrackedSubagentJob {
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "completed" | "failed" | "cancelled" | "timed_out"
        )
    }
}

/// Parameters for creating an isolated git worktree for a local writer subagent or CI run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
}

/// Creates a new isolated git worktree at `target_dir` on a fresh branch `branch_name`.
///
/// Fails closed if `workspace_root` is not inside a git repository or if `git worktree add` fails.
pub fn create_isolated_git_worktree(
    workspace_root: &Path,
    target_dir: &Path,
    branch_name: &str,
) -> Result<CreatedWorktree, SomaError> {
    let repo_root_out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(workspace_root)
        .output()
        .map_err(|err| SomaError::Io(format!("failed to invoke git rev-parse: {err}")))?;
    if !repo_root_out.status.success() {
        let stderr = String::from_utf8_lossy(&repo_root_out.stderr);
        return Err(SomaError::InvalidRequest(format!(
            "isolated git worktree requires a git repository: {}",
            stderr.trim()
        )));
    }
    let repo_root = PathBuf::from(String::from_utf8_lossy(&repo_root_out.stdout).trim());
    if let Some(parent) = target_dir.parent() {
        std::fs::create_dir_all(parent).map_err(|err| {
            SomaError::Io(format!(
                "failed to create worktree parent dir '{}': {err}",
                parent.display()
            ))
        })?;
    }
    let target_str = target_dir.to_string_lossy().to_string();
    let add_out = Command::new("git")
        .args(["worktree", "add", "-b", branch_name, &target_str, "HEAD"])
        .current_dir(&repo_root)
        .output()
        .map_err(|err| SomaError::Io(format!("failed to invoke git worktree add: {err}")))?;
    if !add_out.status.success() {
        let stderr = String::from_utf8_lossy(&add_out.stderr);
        return Err(SomaError::InvalidRequest(format!(
            "git worktree add failed for branch '{branch_name}': {}",
            stderr.trim()
        )));
    }
    Ok(CreatedWorktree {
        repo_root,
        worktree_path: target_dir.to_path_buf(),
        branch: branch_name.to_string(),
    })
}

/// Captures git status, diff stat, unified diff preview, and optional `owned_files` violations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeDiffReview {
    pub worktree_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub clean: bool,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub untracked_files: Vec<String>,
    #[serde(default)]
    pub owned_files_violations: Vec<String>,
    pub diff_stat: String,
    pub diff_preview: String,
    pub diff_truncated: bool,
}

const MAX_REVIEW_DIFF_BYTES: usize = 32 * 1024;

/// Inspects an isolated worktree's changes and verifies compliance with optional `owned_files`.
pub fn inspect_worktree_diff(
    worktree_path: &Path,
    branch: Option<String>,
    owned_files: &[String],
) -> Result<WorktreeDiffReview, SomaError> {
    if !worktree_path.is_dir() {
        return Err(SomaError::InvalidRequest(format!(
            "worktree directory does not exist: {}",
            worktree_path.display()
        )));
    }
    let status_out = Command::new("git")
        .args(["status", "--porcelain", "-uall"])
        .current_dir(worktree_path)
        .output()
        .map_err(|err| SomaError::Io(format!("failed to invoke git status: {err}")))?;
    if !status_out.status.success() {
        return Err(SomaError::Io(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&status_out.stderr).trim()
        )));
    }
    let status_text = String::from_utf8_lossy(&status_out.stdout);
    let mut changed_files = Vec::new();
    let mut untracked_files = Vec::new();
    for line in status_text.lines() {
        if line.len() < 4 {
            continue;
        }
        let code = &line[..2];
        let raw_path = line[3..].trim();
        let path_norm = raw_path
            .split(" -> ")
            .last()
            .unwrap_or(raw_path)
            .replace('\\', "/");
        if code == "??" {
            untracked_files.push(path_norm);
        } else {
            changed_files.push(path_norm);
        }
    }

    let mut owned_files_violations = Vec::new();
    if !owned_files.is_empty() {
        let normalized_owned: Vec<String> = owned_files
            .iter()
            .map(|p| normalize_rel_for_match(p))
            .filter(|p| !p.is_empty())
            .collect();
        for p in changed_files.iter().chain(untracked_files.iter()) {
            let p_norm = normalize_rel_for_match(p);
            let allowed = normalized_owned
                .iter()
                .any(|pat| pat == &p_norm || crate::text_match::glob_matches(pat, &p_norm));
            if !allowed {
                owned_files_violations.push(p.clone());
            }
        }
    }

    let diff_stat = Command::new("git")
        .args(["diff", "--stat"])
        .current_dir(worktree_path)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    let diff_raw = Command::new("git")
        .args(["diff"])
        .current_dir(worktree_path)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let (diff_preview, diff_truncated) = truncate_utf8(&diff_raw, MAX_REVIEW_DIFF_BYTES);
    let clean = changed_files.is_empty() && untracked_files.is_empty();

    Ok(WorktreeDiffReview {
        worktree_path: worktree_path.display().to_string(),
        branch,
        clean,
        changed_files,
        untracked_files,
        owned_files_violations,
        diff_stat,
        diff_preview,
        diff_truncated,
    })
}

fn truncate_utf8(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (input[..end].to_string(), true)
}

fn normalize_rel_for_match(path: &str) -> String {
    let mut s = path.trim().replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    s
}

const MAX_VERIFY_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_UNTRACKED_DIFF_BYTES: u64 = 16 * 1024;
const VERIFY_POLL_INTERVAL_MS: u64 = 15;

/// Input descriptor for a single isolated git worktree candidate in Best-of-N racing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCandidateInput {
    pub candidate_id: String,
    pub worktree_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default)]
    pub owned_files: Vec<String>,
    #[serde(default)]
    pub generation_duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

/// Evaluation telemetry and elimination status for a single raced worktree candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeCandidateEvaluation {
    pub candidate_id: String,
    pub worktree_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub boundary_clean: bool,
    #[serde(default)]
    pub owned_files_violations: Vec<String>,
    pub verify_ran: bool,
    pub verify_ok: bool,
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub added_lines: u64,
    pub removed_lines: u64,
    pub total_changed_lines: u64,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub untracked_files: Vec<String>,
    pub verify_duration_ms: u64,
    pub total_duration_ms: u64,
    pub verify_output_preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elimination_reason: Option<String>,
    pub diff_preview: String,
    pub diff_truncated: bool,
}

/// Structured outcome produced by [`evaluate_worktree_candidates`].
///
/// Always sets `auto_merged = false`; callers must still confirm explicitly before merging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BestOfNSelectionReport {
    pub verify_command: String,
    pub timeout_ms: u64,
    pub evaluated_count: usize,
    pub auto_merged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner: Option<WorktreeCandidateEvaluation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner_unified_diff: Option<String>,
    #[serde(default)]
    pub eliminated: Vec<WorktreeCandidateEvaluation>,
    #[serde(default)]
    pub all_candidates: Vec<WorktreeCandidateEvaluation>,
}

fn kill_verify_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

fn read_bounded_stream<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        let rem = max_bytes.saturating_sub(out.len());
        if rem > 0 {
            let take = n.min(rem);
            out.extend_from_slice(&buf[..take]);
        }
    }
    out
}

fn count_diff_numstat_and_untracked(
    worktree_path: &Path,
    untracked_files: &[String],
) -> (u64, u64, String) {
    let mut added: u64 = 0;
    let mut removed: u64 = 0;

    if let Ok(out) = Command::new("git")
        .args(["diff", "--numstat"])
        .current_dir(worktree_path)
        .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let mut cols = line.split('\t');
            let (Some(a), Some(r)) = (cols.next(), cols.next()) else {
                continue;
            };
            if let Ok(n) = a.trim().parse::<u64>() {
                added = added.saturating_add(n);
            }
            if let Ok(n) = r.trim().parse::<u64>() {
                removed = removed.saturating_add(n);
            }
        }
    }

    let mut synthetic_untracked_diff = String::new();
    for rel in untracked_files {
        let full = worktree_path.join(rel);
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let read_res = std::fs::File::open(&full).and_then(|file| {
            let mut buf = Vec::new();
            file.take(MAX_UNTRACKED_DIFF_BYTES).read_to_end(&mut buf)?;
            Ok(buf)
        });
        let Ok(bytes) = read_res else {
            continue;
        };
        if bytes.contains(&0) {
            // Binary untracked file counts as 1 changed line marker.
            added = added.saturating_add(1);
            synthetic_untracked_diff.push_str(&format!(
                "diff --git a/{rel} b/{rel}\nnew file mode 100644\nBinary files /dev/null and b/{rel} differ\n"
            ));
            continue;
        }
        let content = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = content.lines().collect();
        let line_count = lines.len() as u64;
        added = added.saturating_add(line_count);
        synthetic_untracked_diff.push_str(&format!(
            "diff --git a/{rel} b/{rel}\nnew file mode 100644\n--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{line_count} @@\n"
        ));
        for line in lines {
            synthetic_untracked_diff.push('+');
            synthetic_untracked_diff.push_str(line);
            synthetic_untracked_diff.push('\n');
        }
    }

    (added, removed, synthetic_untracked_diff)
}

fn run_sandboxed_verify_command(
    worktree_path: &Path,
    verify_command: &str,
    timeout_ms: u64,
) -> Result<(bool, bool, Option<i32>, u64, String), SomaError> {
    let (mut prepared, _report) = crate::sandbox::prepare_sandboxed_command_checked(
        worktree_path,
        verify_command,
        crate::SandboxProfile::WorkspaceStandard,
    )?;
    let _script_guard = prepared.cleanup_guard;
    prepared
        .command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let started = Instant::now();
    let mut child = prepared.command.spawn().map_err(|err| {
        SomaError::Io(format!(
            "failed to spawn verify command in '{}': {err}",
            worktree_path.display()
        ))
    })?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        stdout.map_or_else(Vec::new, |s| {
            read_bounded_stream(s, MAX_VERIFY_OUTPUT_BYTES)
        })
    });
    let stderr_reader = std::thread::spawn(move || {
        stderr.map_or_else(Vec::new, |s| {
            read_bounded_stream(s, MAX_VERIFY_OUTPUT_BYTES)
        })
    });

    let limit = Duration::from_millis(timeout_ms);
    let poll = Duration::from_millis(VERIFY_POLL_INTERVAL_MS);
    let mut timed_out = false;
    let mut exit_status = None;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_status = Some(status);
                break;
            }
            Ok(None) => {
                if started.elapsed() >= limit {
                    timed_out = true;
                    break;
                }
                std::thread::sleep(poll);
            }
            Err(_) => {
                timed_out = false;
                break;
            }
        }
    }

    if timed_out {
        let pid = child.id();
        kill_verify_process_tree(pid);
        let _ = child.kill();
        let _ = child.wait();
    }

    let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let out_bytes = stdout_reader.join().unwrap_or_default();
    let err_bytes = stderr_reader.join().unwrap_or_default();

    let mut combined = String::new();
    let stdout_text = String::from_utf8_lossy(&out_bytes);
    let stderr_text = String::from_utf8_lossy(&err_bytes);
    if !stdout_text.trim().is_empty() {
        combined.push_str(stdout_text.trim_end());
    }
    if !stderr_text.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(stderr_text.trim_end());
    }
    let (preview, _) = truncate_utf8(&combined, 4096);
    let exit_code = exit_status.and_then(|s| s.code());
    let verify_ok = !timed_out && exit_status.is_some_and(|s| s.success());
    Ok((verify_ok, timed_out, exit_code, elapsed_ms, preview))
}

/// Evaluates 2..=3 isolated git worktree candidates and deterministically picks the best
/// passing minimal-diff candidate without auto-merging into the main workspace.
///
/// Selection priority:
/// `verify_ok && boundary_clean` > smallest `total_changed_lines` > shortest `total_duration_ms` > `candidate_id` ascending.
pub fn evaluate_worktree_candidates(
    candidates: &[WorktreeCandidateInput],
    verify_command: &str,
    timeout_ms: u64,
) -> Result<BestOfNSelectionReport, SomaError> {
    if !(2..=3).contains(&candidates.len()) {
        return Err(SomaError::InvalidRequest(format!(
            "best-of-n evaluation requires 2..=3 worktree candidates, got {}",
            candidates.len()
        )));
    }
    let trimmed_cmd = verify_command.trim();
    if trimmed_cmd.is_empty() {
        return Err(SomaError::InvalidRequest(
            "best-of-n verify_command must not be empty".to_string(),
        ));
    }
    if timeout_ms == 0 || timeout_ms > 600_000 {
        return Err(SomaError::InvalidRequest(format!(
            "best-of-n timeout_ms must be in 1..=600000, got {timeout_ms}"
        )));
    }

    let mut seen_ids = BTreeSet::new();
    for cand in candidates {
        let id = cand.candidate_id.trim();
        if id.is_empty() {
            return Err(SomaError::InvalidRequest(
                "best-of-n candidate_id must not be empty".to_string(),
            ));
        }
        if !seen_ids.insert(id.to_string()) {
            return Err(SomaError::InvalidRequest(format!(
                "duplicate best-of-n candidate_id '{id}'"
            )));
        }
    }

    // Fail-closed preflight sandbox validation on the verification command before running any worktree.
    let anchor_dir = candidates
        .iter()
        .find(|c| c.worktree_path.is_dir())
        .map(|c| c.worktree_path.as_path())
        .unwrap_or_else(|| Path::new("."));
    crate::sandbox::validate_command_policy(
        anchor_dir,
        trimmed_cmd,
        crate::SandboxProfile::WorkspaceStandard,
    )?;

    let mut evals = Vec::with_capacity(candidates.len());
    for cand in candidates {
        let id = cand.candidate_id.trim().to_string();
        let review = match inspect_worktree_diff(
            &cand.worktree_path,
            cand.branch.clone(),
            &cand.owned_files,
        ) {
            Ok(r) => r,
            Err(err) => {
                evals.push(WorktreeCandidateEvaluation {
                    candidate_id: id,
                    worktree_path: cand.worktree_path.display().to_string(),
                    branch: cand.branch.clone(),
                    slot_id: cand.slot_id.clone(),
                    model_id: cand.model_id.clone(),
                    boundary_clean: false,
                    owned_files_violations: Vec::new(),
                    verify_ran: false,
                    verify_ok: false,
                    timed_out: false,
                    exit_code: None,
                    added_lines: 0,
                    removed_lines: 0,
                    total_changed_lines: 0,
                    changed_files: Vec::new(),
                    untracked_files: Vec::new(),
                    verify_duration_ms: 0,
                    total_duration_ms: cand.generation_duration_ms,
                    verify_output_preview: String::new(),
                    elimination_reason: Some(format!("worktree inspection failed: {err}")),
                    diff_preview: String::new(),
                    diff_truncated: false,
                });
                continue;
            }
        };

        let (added_lines, removed_lines, synthetic_untracked) =
            count_diff_numstat_and_untracked(&cand.worktree_path, &review.untracked_files);
        let total_changed_lines = added_lines.saturating_add(removed_lines);
        let mut combined_diff = review.diff_preview.clone();
        if !synthetic_untracked.is_empty() {
            if !combined_diff.is_empty() && !combined_diff.ends_with('\n') {
                combined_diff.push('\n');
            }
            combined_diff.push_str(&synthetic_untracked);
        }
        let (diff_preview, diff_truncated) = truncate_utf8(&combined_diff, MAX_REVIEW_DIFF_BYTES);
        let boundary_clean = review.owned_files_violations.is_empty();

        if !boundary_clean {
            let viol = review.owned_files_violations.join(", ");
            evals.push(WorktreeCandidateEvaluation {
                candidate_id: id,
                worktree_path: review.worktree_path,
                branch: review.branch,
                slot_id: cand.slot_id.clone(),
                model_id: cand.model_id.clone(),
                boundary_clean: false,
                owned_files_violations: review.owned_files_violations,
                verify_ran: false,
                verify_ok: false,
                timed_out: false,
                exit_code: None,
                added_lines,
                removed_lines,
                total_changed_lines,
                changed_files: review.changed_files,
                untracked_files: review.untracked_files,
                verify_duration_ms: 0,
                total_duration_ms: cand.generation_duration_ms,
                verify_output_preview: String::new(),
                elimination_reason: Some(format!(
                    "owned_files boundary violation: modified unowned file(s) [{viol}]"
                )),
                diff_preview,
                diff_truncated,
            });
            continue;
        }

        let (verify_ok, timed_out, exit_code, verify_duration_ms, verify_output_preview) =
            match run_sandboxed_verify_command(&cand.worktree_path, trimmed_cmd, timeout_ms) {
                Ok(res) => res,
                Err(err) => (false, false, None, 0, err.to_string()),
            };
        let total_duration_ms = cand
            .generation_duration_ms
            .saturating_add(verify_duration_ms);
        let elimination_reason = if timed_out {
            Some(format!(
                "verify command timed out after {timeout_ms}ms and was terminated"
            ))
        } else if !verify_ok {
            let code_desc = exit_code.map_or_else(|| "none".to_string(), |c| c.to_string());
            Some(format!("verify command failed (exit_code={code_desc})"))
        } else {
            None
        };

        evals.push(WorktreeCandidateEvaluation {
            candidate_id: id,
            worktree_path: review.worktree_path,
            branch: review.branch,
            slot_id: cand.slot_id.clone(),
            model_id: cand.model_id.clone(),
            boundary_clean: true,
            owned_files_violations: Vec::new(),
            verify_ran: true,
            verify_ok,
            timed_out,
            exit_code,
            added_lines,
            removed_lines,
            total_changed_lines,
            changed_files: review.changed_files,
            untracked_files: review.untracked_files,
            verify_duration_ms,
            total_duration_ms,
            verify_output_preview,
            elimination_reason,
            diff_preview,
            diff_truncated,
        });
    }

    let mut ranked_eligible: Vec<usize> = evals
        .iter()
        .enumerate()
        .filter(|(_, e)| e.verify_ok && e.boundary_clean)
        .map(|(idx, _)| idx)
        .collect();
    ranked_eligible.sort_by(|&ia, &ib| {
        let a = &evals[ia];
        let b = &evals[ib];
        a.total_changed_lines
            .cmp(&b.total_changed_lines)
            .then_with(|| a.total_duration_ms.cmp(&b.total_duration_ms))
            .then_with(|| a.candidate_id.cmp(&b.candidate_id))
    });

    let winner_idx = ranked_eligible.first().copied();
    if let Some(w_idx) = winner_idx {
        let w_id = evals[w_idx].candidate_id.clone();
        let w_lines = evals[w_idx].total_changed_lines;
        let w_ms = evals[w_idx].total_duration_ms;
        for &idx in &ranked_eligible[1..] {
            let e = &mut evals[idx];
            let reason = if e.total_changed_lines > w_lines {
                format!(
                    "lost to winner '{w_id}': larger diff ({} vs {} changed lines)",
                    e.total_changed_lines, w_lines
                )
            } else if e.total_duration_ms > w_ms {
                format!(
                    "lost to winner '{w_id}': slower total duration ({}ms vs {}ms at equal {} changed lines)",
                    e.total_duration_ms, w_ms, w_lines
                )
            } else {
                format!(
                    "lost to winner '{w_id}': lexicographical candidate_id tie-break at equal {} changed lines and {}ms",
                    w_lines, w_ms
                )
            };
            e.elimination_reason = Some(reason);
        }
    }

    let winner = winner_idx.map(|idx| evals[idx].clone());
    let winner_unified_diff = winner.as_ref().map(|w| w.diff_preview.clone());
    let eliminated: Vec<WorktreeCandidateEvaluation> = evals
        .iter()
        .enumerate()
        .filter(|(idx, _)| Some(*idx) != winner_idx)
        .map(|(_, e)| e.clone())
        .collect();

    Ok(BestOfNSelectionReport {
        verify_command: trimmed_cmd.to_string(),
        timeout_ms,
        evaluated_count: evals.len(),
        auto_merged: false,
        winner,
        winner_unified_diff,
        eliminated,
        all_candidates: evals,
    })
}

fn build_child_rules(
    parent_rules: &WorkspacePermissionRules,
    role: &str,
    owned_files: &[String],
) -> WorkspacePermissionRules {
    let mut rules = parent_rules.clone();
    // Defense-in-depth against recursive subagent spawning.
    for tool in [
        "delegate_subagent",
        "wait_subagent",
        "subagent_status",
        "review_subagent_diff",
    ] {
        if !rules.deny_tools.iter().any(|t| t == tool) {
            rules.deny_tools.push(tool.to_string());
        }
    }
    if role == "writer" {
        rules.allow_write_globs = owned_files.to_vec();
    } else {
        rules.allow_write_globs.clear();
    }
    rules
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl SessionBridge {
    /// Spawns a Soma native in-process subagent in a clean child context and returns its tracked job.
    pub(super) async fn spawn_local_subagent(
        &self,
        parent_session_id: &str,
        prompt: String,
        role: String,
        owned_files: Vec<String>,
        async_mode: bool,
    ) -> Result<TrackedSubagentJob, SomaError> {
        if self.subagent_depth >= MAX_SUBAGENT_DEPTH {
            return Err(SomaError::InvalidRequest(format!(
                "recursive subagent delegation forbidden (max_depth={MAX_SUBAGENT_DEPTH})"
            )));
        }

        let job_id = format!("local_sub_{}", Uuid::new_v4().simple());
        let state_dir = self.config.data_dir.join("subagents").join(&job_id);
        let child_data_dir = state_dir.join("state");

        let (child_workspace, worktree_path, branch) = if role == "writer" {
            let wt_dir = state_dir.join("worktree");
            let branch_name = format!("soma-subagent/{job_id}");
            let created =
                create_isolated_git_worktree(&self.ops.workspace_root(), &wt_dir, &branch_name)?;
            (
                created.worktree_path.clone(),
                Some(created.worktree_path.display().to_string()),
                Some(created.branch),
            )
        } else {
            (self.ops.workspace_root(), None, None)
        };

        let child_gateway = self.gateway.read().clone();
        let child_gw_cfg = child_gateway.as_ref().map(|g| g.client.config().clone());
        let child_rules = build_child_rules(&self.ops.workspace_rules(), &role, &owned_files);
        let child_sandbox_profile = *self.sandbox_profile.read();
        let child_sandbox_fail_closed = *self.sandbox_fail_closed.read();
        let child_managed_sandbox = self.managed_sandbox.read().clone();
        let child_max_rounds = self.max_auto_tool_rounds().min(12);

        let child = SessionBridge::open_with_depth(
            BridgeConfig {
                data_dir: child_data_dir,
                workspace_root: Some(child_workspace),
                gateway: child_gw_cfg,
                engine: None,
                budget_limits: BudgetLimits::default(),
            },
            self.subagent_depth + 1,
        )?;
        if let Some(gw) = child_gateway {
            *child.gateway.write() = Some(gw);
        }
        child.ops.apply_workspace_rules(child_rules);
        if role == "writer" {
            *child.owned_files_allowlist.write() = Some(
                owned_files
                    .iter()
                    .map(|p| p.trim().replace('\\', "/"))
                    .filter(|p| !p.is_empty())
                    .collect(),
            );
        }
        child.ops.configure_sandbox(
            child_sandbox_profile,
            child_sandbox_fail_closed,
            child_managed_sandbox,
        );
        *child.sandbox_profile.write() = child_sandbox_profile;
        *child.sandbox_fail_closed.write() = child_sandbox_fail_closed;
        child.set_max_auto_tool_rounds(child_max_rounds);

        let created_at_ms = now_ms();
        let child_session_id = format!("sub_{}", Uuid::new_v4().simple());
        let (model_id, provider_id) = child
            .gateway
            .read()
            .as_ref()
            .map(|g| {
                let c = g.client.config();
                (c.default_model.clone(), c.provider_id.clone())
            })
            .unwrap_or_else(|| ("unconfigured".to_string(), "none".to_string()));
        child.create_session(CreateSessionRequest {
            session_id: child_session_id.clone(),
            model_id,
            provider_id,
            timestamp_ms: created_at_ms,
        })?;
        let child_perm = if role == "writer" {
            PermissionMode::AutoEdit
        } else {
            PermissionMode::PlanOnly
        };
        child.set_permission_mode(&child_session_id, child_perm)?;

        let prompt_preview: String = prompt.chars().take(160).collect();
        let initial_job = TrackedSubagentJob {
            job_id: job_id.clone(),
            parent_session_id: parent_session_id.to_string(),
            mode: SubagentExecutionMode::LocalInProcess,
            role: role.clone(),
            status: "running".to_string(),
            prompt_preview,
            owned_files,
            worktree_path,
            branch,
            output_text: None,
            error: None,
            total_tokens: 0,
            created_at_ms,
            finished_at_ms: None,
            stop_hook_fired: false,
        };
        self.subagent_jobs
            .write()
            .insert(job_id.clone(), initial_job.clone());
        self.emit(BridgeEvent::SubagentStatusUpdated {
            session_id: parent_session_id.to_string(),
            job_id: job_id.clone(),
            status: "running".to_string(),
            summary: Some("started local in-process subagent".to_string()),
        });

        let has_gateway = child.gateway.read().is_some();
        let jobs_map = Arc::clone(&self.subagent_jobs);
        let notify = Arc::clone(&self.subagent_notify);
        let guard = Arc::clone(&self.subagent_guard);
        let events = self.events.clone();
        let parent_sid = parent_session_id.to_string();
        let jid = job_id.clone();

        let run_future = async move {
            let outcome = if has_gateway {
                Box::pin(child.submit_turn(
                    &child_session_id,
                    SubmitTurnRequest {
                        content: prompt,
                        requested_tool_names: Vec::new(),
                        memory_query: None,
                        dry_run: false,
                        stream: false,
                        max_tool_rounds: Some(child_max_rounds),
                        attachment_ids: Vec::new(),
                        timestamp_ms: now_ms(),
                    },
                ))
                .await
            } else {
                Err(SomaError::InvalidRequest(
                    "no LLM gateway configured for local in-process subagent".to_string(),
                ))
            };

            let finished_at_ms = now_ms();
            let (status, output_text, error, total_tokens) = match outcome {
                Ok(turn) => {
                    let tokens = turn
                        .usage
                        .as_ref()
                        .and_then(|u| match (u.total_input_tokens, u.output_tokens) {
                            (Some(i), Some(o)) => Some(i.saturating_add(o)),
                            (Some(i), None) => Some(i),
                            (None, Some(o)) => Some(o),
                            (None, None) => None,
                        })
                        .unwrap_or(0);
                    guard.write().record_success(1, tokens, 0);
                    ("completed".to_string(), turn.output_text, None, tokens)
                }
                Err(err) => {
                    let msg = err.to_string();
                    guard.write().record_failure(1, 0, 0, Some(msg.clone()));
                    ("failed".to_string(), None, Some(msg), 0)
                }
            };

            let summary = output_text
                .as_deref()
                .or(error.as_deref())
                .map(|s| s.chars().take(240).collect::<String>());
            let final_snapshot = {
                let mut map = jobs_map.write();
                if let Some(job) = map.get_mut(&jid) {
                    job.status = status.clone();
                    job.output_text = output_text;
                    job.error = error;
                    job.total_tokens = total_tokens;
                    job.finished_at_ms = Some(finished_at_ms);
                    Some(job.clone())
                } else {
                    None
                }
            };
            let _ = events.send(BridgeEvent::SubagentStatusUpdated {
                session_id: parent_sid,
                job_id: jid,
                status,
                summary,
            });
            notify.notify_waiters();
            final_snapshot
        };

        if async_mode {
            tokio::spawn(run_future);
            Ok(initial_job)
        } else {
            let final_job = run_future.await.unwrap_or(initial_job);
            self.fire_subagent_stop_if_needed(parent_session_id, &final_job.job_id);
            Ok(final_job)
        }
    }

    pub(super) fn fire_subagent_stop_if_needed(&self, session_id: &str, job_id: &str) {
        let payload = {
            let mut map = self.subagent_jobs.write();
            let Some(job) = map.get_mut(job_id) else {
                return;
            };
            if !job.is_terminal() || job.stop_hook_fired {
                return;
            }
            job.stop_hook_fired = true;
            serde_json::json!({
                "event": "subagent_stop",
                "session_id": session_id,
                "job_id": job.job_id,
                "mode": job.mode,
                "role": job.role,
                "status": job.status,
                "total_tokens": job.total_tokens,
                "error": job.error,
            })
        };
        let _ = self.run_session_hooks(session_id, HookEventV1::SubagentStop, None, payload);
    }
}

#[allow(dead_code)]
pub(super) fn is_subagent_tool_call(call: &ToolCallRequest) -> bool {
    matches!(
        call.tool_name.as_str(),
        "delegate_subagent" | "wait_subagent" | "subagent_status" | "review_subagent_diff"
    )
}
