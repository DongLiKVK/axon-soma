//! Soma native in-process subagent runtime (fallback when `axon-rs :4771` is offline or disabled).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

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
            .map(|p| p.trim().replace('\\', "/"))
            .collect();
        for p in changed_files.iter().chain(untracked_files.iter()) {
            let allowed = normalized_owned
                .iter()
                .any(|pat| pat == p || crate::text_match::glob_matches(pat, p));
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
