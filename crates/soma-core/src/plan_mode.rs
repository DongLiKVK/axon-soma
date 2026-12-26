//! First-class `Plan -> Review -> Execute` session state machine and plan file storage.

use std::fs;
use std::path::{Path, PathBuf};

use axon_ops_adapter::PermissionMode;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{SomaError, TurnOutcome, resolve_safe_path, validate_session_id};

/// Structured lifecycle state for a session's planning workflow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PlanSessionState {
    #[default]
    Idle,
    Drafting {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_permission_mode: Option<PermissionMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision_feedback: Option<String>,
        #[serde(default)]
        revision_count: u32,
    },
    AwaitingApproval {
        plan_id: String,
        path: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_permission_mode: Option<PermissionMode>,
    },
    Approved {
        plan_id: String,
        path: String,
    },
}

impl PlanSessionState {
    /// Returns `true` when the session must be restricted to read-only exploration tools.
    #[must_use]
    pub fn restricts_mutations(&self) -> bool {
        matches!(self, Self::Drafting { .. } | Self::AwaitingApproval { .. })
    }

    /// Returns the active plan ID, if one has been submitted or approved.
    #[must_use]
    pub fn plan_id(&self) -> Option<&str> {
        match self {
            Self::AwaitingApproval { plan_id, .. } | Self::Approved { plan_id, .. } => {
                Some(plan_id.as_str())
            }
            Self::Idle | Self::Drafting { .. } => None,
        }
    }
}

/// User decision applied to a plan awaiting review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanDecisionAction {
    Approve,
    Revise,
    Reject,
}

/// Request payload for `POST /v1/sessions/{id}/plan/decision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDecisionRequest {
    pub action: PlanDecisionAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_permission_mode: Option<PermissionMode>,
    #[serde(default)]
    pub continue_turn: bool,
    #[serde(default)]
    pub timestamp_ms: u64,
}

/// Response returned by `POST /v1/sessions/{id}/plan/decision`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanDecisionResponse {
    pub action: PlanDecisionAction,
    pub plan_state: PlanSessionState,
    pub permission_mode: PermissionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<TurnOutcome>,
}

/// Atomically persists a structured plan markdown document at
/// `<workspace_root>/.soma/plans/<session_id>-<turn_index>.md`.
///
/// Returns `(workspace_relative_path, canonical_or_joined_abs_path)`.
pub fn write_plan_markdown(
    workspace_root: &Path,
    session_id: &str,
    turn_index: u64,
    title: &str,
    summary: &str,
    markdown: &str,
) -> Result<(String, PathBuf), SomaError> {
    validate_session_id(session_id)?;
    let rel = format!(".soma/plans/{session_id}-{turn_index}.md");
    let target = resolve_safe_path(workspace_root, &rel, true)?;
    let parent = target
        .parent()
        .ok_or_else(|| SomaError::InvalidRequest("invalid plan target path".to_string()))?;
    fs::create_dir_all(parent).map_err(|err| SomaError::Io(err.to_string()))?;

    let mut body = String::new();
    let trimmed_title = title.trim();
    if !trimmed_title.is_empty() && !markdown.trim_start().starts_with("# ") {
        body.push_str("# ");
        body.push_str(trimmed_title);
        body.push_str("\n\n");
    }
    let trimmed_summary = summary.trim();
    if !trimmed_summary.is_empty() {
        body.push_str("## Summary\n\n");
        body.push_str(trimmed_summary);
        body.push_str("\n\n");
    }
    body.push_str(markdown.trim());
    body.push('\n');

    let tmp_name = format!(
        ".{session_id}-{turn_index}.md.tmp.{}",
        Uuid::new_v4().simple()
    );
    let tmp_path = parent.join(tmp_name);
    fs::write(&tmp_path, body.as_bytes()).map_err(|err| {
        SomaError::Io(format!(
            "failed writing temp plan file '{}': {err}",
            tmp_path.display()
        ))
    })?;
    if let Err(err) = fs::rename(&tmp_path, &target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SomaError::Io(format!(
            "failed committing plan file '{}': {err}",
            target.display()
        )));
    }
    Ok((rel, target))
}
