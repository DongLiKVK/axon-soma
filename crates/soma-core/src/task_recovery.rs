//! Durable task step checkpoints, crash recovery verification, and outbound model request ledger.

use std::fs;
use std::path::{Component, Path, PathBuf};

use axon_protocol::sha256_hex;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::SomaError;
use crate::goal_loop::atomic_write_json;

const DEFAULT_MAX_RECOVERY_ATTEMPTS: u32 = 3;
const CHECKPOINTS_FILE: &str = "task_checkpoints.json";
const MODEL_LEDGER_FILE: &str = "model_request_ledger.json";

/// Execution state of a single checkpointed task step.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepExecutionState {
    #[default]
    Pending,
    InProgress,
    WriteUnknown,
    Completed,
    Failed,
}

/// Durable checkpoint for a single step within a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepCheckpoint {
    pub step_id: String,
    pub state: StepExecutionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_target_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_content_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_summary: Option<String>,
    pub updated_at_ms: u64,
}

/// Durable recovery checkpoint record for a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCheckpointRecord {
    pub task_id: String,
    pub checkpoint_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step_id: Option<String>,
    #[serde(default)]
    pub steps: Vec<StepCheckpoint>,
    pub requires_explicit_recovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_reason: Option<String>,
    #[serde(default = "default_max_recovery_attempts")]
    pub max_recovery_attempts: u32,
    #[serde(default)]
    pub recovery_attempts: u32,
    pub updated_at_ms: u64,
}

const fn default_max_recovery_attempts() -> u32 {
    DEFAULT_MAX_RECOVERY_ATTEMPTS
}

/// Decision returned before dispatching a checkpointed task step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepDispatchDecision {
    Execute,
    SkipAlreadyCompleted,
}

/// Outcome of inspecting an external write target during crash recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteVerificationOutcome {
    AlreadyApplied,
    NotAppliedSafeToRetry,
    UnverifiableRequiresManual,
}

/// Verification finding for a single `WriteUnknown` step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepVerificationReport {
    pub step_id: String,
    pub outcome: WriteVerificationOutcome,
    pub detail: String,
}

/// Request payload to create or update a task step checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertStepCheckpointRequest {
    pub step_id: String,
    pub state: StepExecutionState,
    #[serde(default)]
    pub attempt_id: Option<String>,
    #[serde(default)]
    pub write_target_path: Option<String>,
    #[serde(default)]
    pub expected_content_sha256: Option<String>,
    #[serde(default)]
    pub output_summary: Option<String>,
    #[serde(default)]
    pub max_recovery_attempts: Option<u32>,
}

/// Request payload to execute explicit crash/interruption recovery for a task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoverTaskRequest {
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub resume_task: bool,
}

/// Report produced after verifying interrupted steps and updating recovery state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecoveryReport {
    pub task_id: String,
    pub verified_steps: Vec<StepVerificationReport>,
    pub skipped_completed_steps: Vec<String>,
    pub runnable_steps: Vec<String>,
    pub remaining_unknown_steps: Vec<String>,
    pub ready_to_resume: bool,
    pub recovery_attempts: u32,
    pub max_recovery_attempts: u32,
}

/// Thread-safe, atomically persisted store backed by `<data_dir>/task_checkpoints.json`.
#[derive(Debug)]
pub struct TaskRecoveryStore {
    path: PathBuf,
    records: RwLock<Vec<TaskCheckpointRecord>>,
}

impl TaskRecoveryStore {
    /// Opens or initializes the checkpoint store under `data_dir`.
    pub fn open(data_dir: PathBuf) -> Result<Self, SomaError> {
        fs::create_dir_all(&data_dir).map_err(|e| SomaError::Io(e.to_string()))?;
        let path = data_dir.join(CHECKPOINTS_FILE);
        let records = load_json_vec(&path)?;
        Ok(Self {
            path,
            records: RwLock::new(records),
        })
    }

    /// Returns the checkpoint record for `task_id`, if present.
    #[must_use]
    pub fn get_checkpoint(&self, task_id: &str) -> Option<TaskCheckpointRecord> {
        self.records
            .read()
            .iter()
            .find(|r| r.task_id == task_id)
            .cloned()
    }

    /// Lists all persisted task checkpoint records.
    #[must_use]
    pub fn list_checkpoints(&self) -> Vec<TaskCheckpointRecord> {
        self.records.read().clone()
    }

    /// Inserts or updates a step checkpoint for `task_id`.
    pub fn upsert_step(
        &self,
        task_id: &str,
        req: UpsertStepCheckpointRequest,
        now_ms: u64,
    ) -> Result<TaskCheckpointRecord, SomaError> {
        let tid = require_non_empty("task_id", task_id)?;
        let sid = require_non_empty("step_id", &req.step_id)?;
        let mut guard = self.records.write();
        let rec = get_or_insert_record(&mut guard, &tid, now_ms);
        if let Some(max) = req.max_recovery_attempts {
            rec.max_recovery_attempts = max.max(1);
        }
        let attempt_id = trim_opt(req.attempt_id);
        let write_target_path = trim_opt(req.write_target_path);
        let expected_sha = trim_opt(req.expected_content_sha256);
        let summary = trim_opt(req.output_summary);
        if let Some(step) = rec.steps.iter_mut().find(|s| s.step_id == sid) {
            step.state = req.state;
            if attempt_id.is_some() {
                step.attempt_id.clone_from(&attempt_id);
            }
            if write_target_path.is_some() {
                step.write_target_path = write_target_path;
            }
            if expected_sha.is_some() {
                step.expected_content_sha256 = expected_sha;
            }
            if summary.is_some() {
                step.output_summary = summary;
            }
            step.updated_at_ms = now_ms;
        } else {
            rec.steps.push(StepCheckpoint {
                step_id: sid,
                state: req.state,
                attempt_id: attempt_id.clone(),
                write_target_path,
                expected_content_sha256: expected_sha,
                output_summary: summary,
                updated_at_ms: now_ms,
            });
        }
        if attempt_id.is_some() {
            rec.last_attempt_id = attempt_id;
        }
        bump_record_meta(rec, now_ms);
        let snapshot = rec.clone();
        atomic_write_json(&self.path, &*guard)?;
        Ok(snapshot)
    }

    /// Persists `WriteUnknown` BEFORE an external write side effect is attempted.
    pub fn begin_step_write(
        &self,
        task_id: &str,
        step_id: &str,
        attempt_id: Option<&str>,
        target_path: &str,
        expected_content_sha256: Option<&str>,
        now_ms: u64,
    ) -> Result<TaskCheckpointRecord, SomaError> {
        self.upsert_step(
            task_id,
            UpsertStepCheckpointRequest {
                step_id: step_id.to_string(),
                state: StepExecutionState::WriteUnknown,
                attempt_id: attempt_id.map(str::to_string),
                write_target_path: Some(target_path.to_string()),
                expected_content_sha256: expected_content_sha256.map(str::to_string),
                output_summary: None,
                max_recovery_attempts: None,
            },
            now_ms,
        )
    }

    /// Marks a step as durably `Completed` with an optional summary.
    pub fn confirm_step_completed(
        &self,
        task_id: &str,
        step_id: &str,
        attempt_id: Option<&str>,
        summary: Option<&str>,
        now_ms: u64,
    ) -> Result<TaskCheckpointRecord, SomaError> {
        self.upsert_step(
            task_id,
            UpsertStepCheckpointRequest {
                step_id: step_id.to_string(),
                state: StepExecutionState::Completed,
                attempt_id: attempt_id.map(str::to_string),
                write_target_path: None,
                expected_content_sha256: None,
                output_summary: summary.map(str::to_string),
                max_recovery_attempts: None,
            },
            now_ms,
        )
    }

    /// Checks whether a step should execute, skip, or be blocked pending recovery.
    pub fn prepare_step_execution(
        &self,
        task_id: &str,
        step_id: &str,
        attempt_id: Option<&str>,
        now_ms: u64,
    ) -> Result<StepDispatchDecision, SomaError> {
        let tid = require_non_empty("task_id", task_id)?;
        let sid = require_non_empty("step_id", step_id)?;
        let mut guard = self.records.write();
        let rec = get_or_insert_record(&mut guard, &tid, now_ms);
        if rec.requires_explicit_recovery {
            return Err(SomaError::InvalidRequest(format!(
                "task '{tid}' requires explicit recovery before executing '{sid}'"
            )));
        }
        if rec.recovery_attempts >= rec.max_recovery_attempts {
            return Err(SomaError::InvalidRequest(format!(
                "task '{tid}' exceeded max_recovery_attempts ({})",
                rec.max_recovery_attempts
            )));
        }
        if let Some(step) = rec.steps.iter_mut().find(|s| s.step_id == sid) {
            match step.state {
                StepExecutionState::Completed => {
                    return Ok(StepDispatchDecision::SkipAlreadyCompleted);
                }
                StepExecutionState::WriteUnknown => {
                    return Err(SomaError::InvalidRequest(format!(
                        "step '{sid}' has unknown write outcome; explicit recovery required"
                    )));
                }
                StepExecutionState::Pending
                | StepExecutionState::InProgress
                | StepExecutionState::Failed => {
                    step.state = StepExecutionState::InProgress;
                    if let Some(aid) = trim_str_opt(attempt_id) {
                        step.attempt_id = Some(aid.to_string());
                        rec.last_attempt_id = Some(aid.to_string());
                    }
                    step.updated_at_ms = now_ms;
                }
            }
        } else {
            let aid = trim_str_opt(attempt_id).map(str::to_string);
            if aid.is_some() {
                rec.last_attempt_id.clone_from(&aid);
            }
            rec.steps.push(StepCheckpoint {
                step_id: sid,
                state: StepExecutionState::InProgress,
                attempt_id: aid,
                write_target_path: None,
                expected_content_sha256: None,
                output_summary: None,
                updated_at_ms: now_ms,
            });
        }
        bump_record_meta(rec, now_ms);
        atomic_write_json(&self.path, &*guard)?;
        Ok(StepDispatchDecision::Execute)
    }

    /// Marks a task as requiring explicit recovery after an abnormal crash.
    pub fn mark_interrupted_on_crash(
        &self,
        task_id: &str,
        reason: &str,
        now_ms: u64,
    ) -> Result<TaskCheckpointRecord, SomaError> {
        let tid = require_non_empty("task_id", task_id)?;
        let mut guard = self.records.write();
        let rec = get_or_insert_record(&mut guard, &tid, now_ms);
        rec.requires_explicit_recovery = true;
        rec.recovery_reason = trim_str_opt(Some(reason)).map(str::to_string);
        for step in &mut rec.steps {
            if step.state == StepExecutionState::InProgress {
                step.state = if step.write_target_path.is_some() {
                    StepExecutionState::WriteUnknown
                } else {
                    StepExecutionState::Pending
                };
                step.updated_at_ms = now_ms;
            }
        }
        bump_record_meta(rec, now_ms);
        let snapshot = rec.clone();
        atomic_write_json(&self.path, &*guard)?;
        Ok(snapshot)
    }

    /// Verifies unknown write targets against `workspace_root` and prepares safe resume state.
    pub fn recover_task(
        &self,
        task_id: &str,
        workspace_root: &Path,
        req: RecoverTaskRequest,
        now_ms: u64,
    ) -> Result<TaskRecoveryReport, SomaError> {
        let tid = require_non_empty("task_id", task_id)?;
        let mut guard = self.records.write();
        let rec = get_or_insert_record(&mut guard, &tid, now_ms);
        if rec.recovery_attempts >= rec.max_recovery_attempts {
            return Err(SomaError::InvalidRequest(format!(
                "task '{tid}' reached max_recovery_attempts ({})",
                rec.max_recovery_attempts
            )));
        }
        let mut verified_steps = Vec::new();
        for step in &mut rec.steps {
            if step.state != StepExecutionState::WriteUnknown {
                continue;
            }
            let (outcome, detail) = verify_write_target(
                workspace_root,
                step.write_target_path.as_deref(),
                step.expected_content_sha256.as_deref(),
            );
            match outcome {
                WriteVerificationOutcome::AlreadyApplied => {
                    step.state = StepExecutionState::Completed;
                    step.updated_at_ms = now_ms;
                }
                WriteVerificationOutcome::NotAppliedSafeToRetry => {
                    step.state = StepExecutionState::Pending;
                    step.updated_at_ms = now_ms;
                }
                WriteVerificationOutcome::UnverifiableRequiresManual => {}
            }
            verified_steps.push(StepVerificationReport {
                step_id: step.step_id.clone(),
                outcome,
                detail,
            });
        }
        let skipped_completed_steps: Vec<String> = rec
            .steps
            .iter()
            .filter(|s| s.state == StepExecutionState::Completed)
            .map(|s| s.step_id.clone())
            .collect();
        let runnable_steps: Vec<String> = rec
            .steps
            .iter()
            .filter(|s| {
                matches!(
                    s.state,
                    StepExecutionState::Pending | StepExecutionState::Failed
                )
            })
            .map(|s| s.step_id.clone())
            .collect();
        let remaining_unknown_steps: Vec<String> = rec
            .steps
            .iter()
            .filter(|s| s.state == StepExecutionState::WriteUnknown)
            .map(|s| s.step_id.clone())
            .collect();
        let ready_to_resume = remaining_unknown_steps.is_empty();
        rec.recovery_attempts = rec.recovery_attempts.saturating_add(1);
        rec.requires_explicit_recovery = !ready_to_resume;
        rec.recovery_reason = trim_opt(req.reason);
        bump_record_meta(rec, now_ms);
        let report = TaskRecoveryReport {
            task_id: tid,
            verified_steps,
            skipped_completed_steps,
            runnable_steps,
            remaining_unknown_steps,
            ready_to_resume,
            recovery_attempts: rec.recovery_attempts,
            max_recovery_attempts: rec.max_recovery_attempts,
        };
        atomic_write_json(&self.path, &*guard)?;
        Ok(report)
    }
}

/// Lifecycle status of an outbound model request tracked in [`ModelRequestLedger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRequestStatus {
    Dispatched,
    Succeeded,
    Cancelled,
    Failed,
    OrphanedUnknown,
}

/// Persistent audit record for a single outbound model request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRequestRecord {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub session_id: String,
    pub model: String,
    pub provider_id: String,
    pub status: ModelRequestStatus,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub dispatched_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciled_at_ms: Option<u64>,
}

/// Input recorded immediately BEFORE sending an outbound model request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRequestDispatch {
    pub request_id: String,
    #[serde(default)]
    pub task_id: Option<String>,
    pub session_id: String,
    pub model: String,
    pub provider_id: String,
    pub dispatched_at_ms: u64,
}

/// Outcome recorded AFTER an outbound model request completes, fails, or cancels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRequestOutcome {
    pub request_id: String,
    pub status: ModelRequestStatus,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub error: Option<String>,
    pub reconciled_at_ms: u64,
}

/// Aggregated consumption and status counts across ledger entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRequestAuditSummary {
    pub total_dispatched: u64,
    pub succeeded: u64,
    pub cancelled: u64,
    pub failed: u64,
    pub orphaned_unknown: u64,
    pub in_flight: u64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub total_tokens: u64,
}

/// Thread-safe, atomically persisted ledger backed by `<data_dir>/model_request_ledger.json`.
#[derive(Debug)]
pub struct ModelRequestLedger {
    path: PathBuf,
    records: RwLock<Vec<ModelRequestRecord>>,
}

impl ModelRequestLedger {
    /// Opens or initializes the model request ledger under `data_dir`.
    pub fn open(data_dir: PathBuf) -> Result<Self, SomaError> {
        fs::create_dir_all(&data_dir).map_err(|e| SomaError::Io(e.to_string()))?;
        let path = data_dir.join(MODEL_LEDGER_FILE);
        let records = load_json_vec(&path)?;
        Ok(Self {
            path,
            records: RwLock::new(records),
        })
    }

    /// Persists an outbound request BEFORE transmission, deduplicating by `request_id`.
    pub fn record_dispatched(
        &self,
        dispatch: ModelRequestDispatch,
    ) -> Result<ModelRequestRecord, SomaError> {
        let req_id = require_non_empty("request_id", &dispatch.request_id)?;
        let mut guard = self.records.write();
        if let Some(existing) = guard.iter().find(|r| r.request_id == req_id) {
            return Ok(existing.clone());
        }
        let rec = ModelRequestRecord {
            request_id: req_id,
            task_id: trim_opt(dispatch.task_id),
            session_id: dispatch.session_id,
            model: dispatch.model,
            provider_id: dispatch.provider_id,
            status: ModelRequestStatus::Dispatched,
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            error: None,
            dispatched_at_ms: dispatch.dispatched_at_ms,
            reconciled_at_ms: None,
        };
        guard.push(rec.clone());
        atomic_write_json(&self.path, &*guard)?;
        Ok(rec)
    }

    /// Reconciles token usage and terminal status for a previously dispatched request.
    pub fn reconcile_outcome(
        &self,
        outcome: ModelRequestOutcome,
    ) -> Result<ModelRequestRecord, SomaError> {
        let req_id = require_non_empty("request_id", &outcome.request_id)?;
        let mut guard = self.records.write();
        let rec = guard
            .iter_mut()
            .find(|r| r.request_id == req_id)
            .ok_or_else(|| {
                SomaError::SessionNotFound(format!("model request not found: {req_id}"))
            })?;
        rec.status = outcome.status;
        rec.input_tokens = outcome.input_tokens;
        rec.output_tokens = outcome.output_tokens;
        rec.total_tokens = outcome.input_tokens.saturating_add(outcome.output_tokens);
        rec.error = trim_opt(outcome.error);
        rec.reconciled_at_ms = Some(outcome.reconciled_at_ms);
        let snapshot = rec.clone();
        atomic_write_json(&self.path, &*guard)?;
        Ok(snapshot)
    }

    /// Marks any leftover `Dispatched` requests as `OrphanedUnknown` on startup.
    pub fn reconcile_orphaned_on_startup(&self, now_ms: u64) -> Result<usize, SomaError> {
        let mut guard = self.records.write();
        let mut count = 0usize;
        for rec in guard.iter_mut() {
            if rec.status == ModelRequestStatus::Dispatched {
                rec.status = ModelRequestStatus::OrphanedUnknown;
                rec.error = Some("orphaned by unexpected shutdown before response".to_string());
                rec.reconciled_at_ms = Some(now_ms);
                count += 1;
            }
        }
        if count > 0 {
            atomic_write_json(&self.path, &*guard)?;
        }
        Ok(count)
    }

    /// Lists ledger entries optionally filtered by `task_id` and `session_id`.
    #[must_use]
    pub fn list_requests(
        &self,
        task_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Vec<ModelRequestRecord> {
        let tid = trim_str_opt(task_id);
        let sid = trim_str_opt(session_id);
        self.records
            .read()
            .iter()
            .filter(|r| tid.is_none_or(|t| r.task_id.as_deref() == Some(t)))
            .filter(|r| sid.is_none_or(|s| r.session_id == s))
            .cloned()
            .collect()
    }

    /// Computes aggregated status and token counts optionally filtered by `task_id`/`session_id`.
    #[must_use]
    pub fn audit_summary(
        &self,
        task_id: Option<&str>,
        session_id: Option<&str>,
    ) -> ModelRequestAuditSummary {
        let mut summary = ModelRequestAuditSummary::default();
        for rec in self.list_requests(task_id, session_id) {
            summary.total_dispatched = summary.total_dispatched.saturating_add(1);
            match rec.status {
                ModelRequestStatus::Dispatched => {
                    summary.in_flight = summary.in_flight.saturating_add(1);
                }
                ModelRequestStatus::Succeeded => {
                    summary.succeeded = summary.succeeded.saturating_add(1);
                }
                ModelRequestStatus::Cancelled => {
                    summary.cancelled = summary.cancelled.saturating_add(1);
                }
                ModelRequestStatus::Failed => {
                    summary.failed = summary.failed.saturating_add(1);
                }
                ModelRequestStatus::OrphanedUnknown => {
                    summary.orphaned_unknown = summary.orphaned_unknown.saturating_add(1);
                }
            }
            summary.total_input_tokens =
                summary.total_input_tokens.saturating_add(rec.input_tokens);
            summary.total_output_tokens = summary
                .total_output_tokens
                .saturating_add(rec.output_tokens);
            summary.total_tokens = summary.total_tokens.saturating_add(rec.total_tokens);
        }
        summary
    }
}

fn verify_write_target(
    workspace_root: &Path,
    target_path: Option<&str>,
    expected_sha256: Option<&str>,
) -> (WriteVerificationOutcome, String) {
    let Some(raw) = target_path.map(str::trim).filter(|s| !s.is_empty()) else {
        return (
            WriteVerificationOutcome::UnverifiableRequiresManual,
            "missing write_target_path".to_string(),
        );
    };
    let rel = Path::new(raw);
    if rel.is_absolute()
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || rel
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
    {
        return (
            WriteVerificationOutcome::UnverifiableRequiresManual,
            format!("path escapes workspace root: {raw}"),
        );
    }
    let root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    let candidate = root.join(rel);
    if let Ok(canon) = candidate.canonicalize() {
        if !canon.starts_with(&root) {
            return (
                WriteVerificationOutcome::UnverifiableRequiresManual,
                format!("canonical path escapes workspace root: {raw}"),
            );
        }
        let bytes = match fs::read(&canon) {
            Ok(b) => b,
            Err(err) => {
                return (
                    WriteVerificationOutcome::UnverifiableRequiresManual,
                    format!("failed reading '{raw}': {err}"),
                );
            }
        };
        if let Some(expected) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            let actual = sha256_hex(&bytes);
            if actual.eq_ignore_ascii_case(expected) {
                (
                    WriteVerificationOutcome::AlreadyApplied,
                    format!("file '{raw}' matches expected sha256"),
                )
            } else {
                (
                    WriteVerificationOutcome::UnverifiableRequiresManual,
                    format!(
                        "file '{raw}' exists with sha256 mismatch (actual {actual} != expected {expected}); refusing blind overwrite"
                    ),
                )
            }
        } else {
            (
                WriteVerificationOutcome::AlreadyApplied,
                format!("file '{raw}' exists"),
            )
        }
    } else if candidate.exists() {
        (
            WriteVerificationOutcome::UnverifiableRequiresManual,
            format!("unable to resolve path '{raw}'"),
        )
    } else {
        (
            WriteVerificationOutcome::NotAppliedSafeToRetry,
            format!("file '{raw}' does not exist"),
        )
    }
}

fn get_or_insert_record<'a>(
    records: &'a mut Vec<TaskCheckpointRecord>,
    task_id: &str,
    now_ms: u64,
) -> &'a mut TaskCheckpointRecord {
    if let Some(idx) = records.iter().position(|r| r.task_id == task_id) {
        return &mut records[idx];
    }
    records.push(TaskCheckpointRecord {
        task_id: task_id.to_string(),
        checkpoint_seq: 0,
        last_attempt_id: None,
        next_step_id: None,
        steps: Vec::new(),
        requires_explicit_recovery: false,
        recovery_reason: None,
        max_recovery_attempts: DEFAULT_MAX_RECOVERY_ATTEMPTS,
        recovery_attempts: 0,
        updated_at_ms: now_ms,
    });
    records.last_mut().expect("pushed record")
}

fn bump_record_meta(rec: &mut TaskCheckpointRecord, now_ms: u64) {
    rec.checkpoint_seq = rec.checkpoint_seq.saturating_add(1);
    rec.updated_at_ms = now_ms;
    rec.next_step_id = rec
        .steps
        .iter()
        .find(|s| s.state != StepExecutionState::Completed)
        .map(|s| s.step_id.clone());
}

fn load_json_vec<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>, SomaError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read(path).map_err(|e| SomaError::Io(e.to_string()))?;
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(Vec::new());
    }
    serde_json::from_slice(&raw).map_err(|e| SomaError::Serialization(e.to_string()))
}

fn trim_opt(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    })
}

fn trim_str_opt(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

fn require_non_empty(field: &str, raw: &str) -> Result<String, SomaError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SomaError::InvalidRequest(format!("{field} is required")));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn checkpoint_dedup_and_crash_write_verification() {
        let tmp = tempdir().unwrap();
        let data = tmp.path().join("data");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let store = TaskRecoveryStore::open(data.clone()).unwrap();

        assert_eq!(
            store
                .prepare_step_execution("t1", "s1", Some("a1"), 10)
                .unwrap(),
            StepDispatchDecision::Execute
        );
        store
            .confirm_step_completed("t1", "s1", Some("a1"), Some("done"), 11)
            .unwrap();
        assert_eq!(
            store
                .prepare_step_execution("t1", "s1", Some("a2"), 12)
                .unwrap(),
            StepDispatchDecision::SkipAlreadyCompleted
        );

        let expected = sha256_hex(b"hello");
        store
            .begin_step_write(
                "t1",
                "s_applied",
                Some("a1"),
                "out.txt",
                Some(&expected),
                13,
            )
            .unwrap();
        fs::write(ws.join("out.txt"), b"hello").unwrap();
        store
            .begin_step_write("t1", "s_missing", Some("a1"), "missing.txt", None, 14)
            .unwrap();
        store
            .begin_step_write("t1", "s_bad", Some("a1"), "../escape.txt", None, 15)
            .unwrap();
        store.mark_interrupted_on_crash("t1", "crash", 16).unwrap();
        assert!(
            store
                .prepare_step_execution("t1", "s_missing", None, 17)
                .is_err()
        );

        let rep = store
            .recover_task("t1", &ws, RecoverTaskRequest::default(), 18)
            .unwrap();
        assert!(!rep.ready_to_resume);
        assert_eq!(rep.remaining_unknown_steps, vec!["s_bad"]);
        assert!(
            rep.skipped_completed_steps
                .contains(&"s_applied".to_string())
        );
        assert!(rep.runnable_steps.contains(&"s_missing".to_string()));
    }

    #[test]
    fn recovery_cap_enforced_and_ledger_reconciles_orphans() {
        let tmp = tempdir().unwrap();
        let store = TaskRecoveryStore::open(tmp.path().to_path_buf()).unwrap();
        store
            .upsert_step(
                "t2",
                UpsertStepCheckpointRequest {
                    step_id: "s1".to_string(),
                    state: StepExecutionState::WriteUnknown,
                    attempt_id: None,
                    write_target_path: Some("../bad".to_string()),
                    expected_content_sha256: None,
                    output_summary: None,
                    max_recovery_attempts: Some(1),
                },
                1,
            )
            .unwrap();
        let _ = store
            .recover_task("t2", tmp.path(), RecoverTaskRequest::default(), 2)
            .unwrap();
        assert!(
            store
                .recover_task("t2", tmp.path(), RecoverTaskRequest::default(), 3)
                .is_err()
        );

        let ledger = ModelRequestLedger::open(tmp.path().to_path_buf()).unwrap();
        let r1 = ledger
            .record_dispatched(ModelRequestDispatch {
                request_id: "req_1".to_string(),
                task_id: Some("t2".to_string()),
                session_id: "sess_1".to_string(),
                model: "mock".to_string(),
                provider_id: "mock".to_string(),
                dispatched_at_ms: 10,
            })
            .unwrap();
        let dup = ledger
            .record_dispatched(ModelRequestDispatch {
                request_id: "req_1".to_string(),
                task_id: Some("other".to_string()),
                session_id: "other".to_string(),
                model: "other".to_string(),
                provider_id: "other".to_string(),
                dispatched_at_ms: 11,
            })
            .unwrap();
        assert_eq!(r1, dup);

        let reopened = ModelRequestLedger::open(tmp.path().to_path_buf()).unwrap();
        assert_eq!(reopened.reconcile_orphaned_on_startup(20).unwrap(), 1);
        let summary = reopened.audit_summary(Some("t2"), None);
        assert_eq!(summary.total_dispatched, 1);
        assert_eq!(summary.orphaned_unknown, 1);
        assert_eq!(summary.in_flight, 0);
    }

    #[test]
    fn existing_file_with_sha256_mismatch_requires_manual_recovery() {
        let tmp = tempdir().unwrap();
        let data = tmp.path().join("data");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let store = TaskRecoveryStore::open(data).unwrap();

        let expected = sha256_hex(b"expected-content");
        store
            .begin_step_write(
                "t_conflict",
                "s_edit",
                Some("a1"),
                "conflict.txt",
                Some(&expected),
                10,
            )
            .unwrap();
        fs::write(ws.join("conflict.txt"), b"external-concurrent-edit").unwrap();
        store
            .mark_interrupted_on_crash("t_conflict", "crash", 11)
            .unwrap();

        let rep = store
            .recover_task("t_conflict", &ws, RecoverTaskRequest::default(), 12)
            .unwrap();
        assert!(!rep.ready_to_resume);
        assert_eq!(rep.remaining_unknown_steps, vec!["s_edit"]);
        assert!(rep.runnable_steps.is_empty());
        assert_eq!(rep.verified_steps.len(), 1);
        assert_eq!(
            rep.verified_steps[0].outcome,
            WriteVerificationOutcome::UnverifiableRequiresManual
        );
        assert!(rep.verified_steps[0].detail.contains("sha256 mismatch"));

        let cp = store.get_checkpoint("t_conflict").unwrap();
        assert!(cp.requires_explicit_recovery);
        assert_eq!(cp.steps[0].state, StepExecutionState::WriteUnknown);
        assert!(
            store
                .prepare_step_execution("t_conflict", "s_edit", Some("a2"), 13)
                .is_err()
        );
    }
}
