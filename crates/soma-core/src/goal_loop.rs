//! Persistent goal loop state machine store with circuit breakers.

use std::fs;
use std::path::{Path, PathBuf};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::SomaError;

const DEFAULT_PERMISSION_MODE: &str = "safe_auto";
const PINNED_COST_TIER: &str = "free_pool";
const DEFAULT_MAX_ITERATIONS: u32 = 10;
const DEFAULT_MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// Lifecycle state of a persistent goal loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Pending,
    Running,
    Verifying,
    Completed,
    Paused,
    Halted,
}

impl GoalStatus {
    fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Halted)
    }
}

/// Audit log entry recorded for a single goal loop iteration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalIterationLog {
    pub iteration: u32,
    pub status: GoalStatus,
    pub summary: String,
    pub tokens_used: u64,
    pub timestamp_ms: u64,
}

/// Persisted state record for an autonomous bounded goal loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalLoopRecord {
    pub id: String,
    pub title: String,
    pub objective: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub status: GoalStatus,
    pub iteration: u32,
    pub max_iterations: u32,
    pub consecutive_failures: u32,
    pub max_consecutive_failures: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_cap_tokens: Option<u64>,
    pub tokens_used: u64,
    pub cost_tier: String,
    pub permission_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halt_reason: Option<String>,
    #[serde(default)]
    pub history: Vec<GoalIterationLog>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
}

/// Request payload for `POST /v1/goals`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateGoalRequest {
    pub title: String,
    pub objective: String,
    #[serde(default)]
    pub verify_command: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub max_iterations: Option<u32>,
    #[serde(default)]
    pub max_consecutive_failures: Option<u32>,
    #[serde(default)]
    pub budget_cap_tokens: Option<u64>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub owner_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
}

/// Thread-safe, atomically persisted store backed by `<data_dir>/goals.json`.
#[derive(Debug)]
pub struct GoalLoopStore {
    data_dir: PathBuf,
    path: PathBuf,
    records: RwLock<Vec<GoalLoopRecord>>,
}

impl GoalLoopStore {
    /// Opens or initializes the goal loop store under `data_dir`.
    pub fn open(data_dir: PathBuf) -> Result<Self, SomaError> {
        fs::create_dir_all(&data_dir).map_err(|err| SomaError::Io(err.to_string()))?;
        let path = data_dir.join("goals.json");
        let records = if path.exists() {
            let raw = fs::read(&path).map_err(|err| SomaError::Io(err.to_string()))?;
            serde_json::from_slice(&raw).map_err(|err| SomaError::Serialization(err.to_string()))?
        } else {
            Vec::new()
        };
        Ok(Self {
            data_dir,
            path,
            records: RwLock::new(records),
        })
    }

    /// Returns the backing directory path for goal loop storage.
    #[must_use]
    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    /// Lists all persisted goal loops.
    #[must_use]
    pub fn list(&self) -> Vec<GoalLoopRecord> {
        self.records.read().clone()
    }

    /// Validates and persists a new goal loop pinned to `free_pool`.
    pub fn create(&self, req: CreateGoalRequest, now_ms: u64) -> Result<GoalLoopRecord, SomaError> {
        let title = req.title.trim().to_string();
        let objective = req.objective.trim().to_string();
        if title.is_empty() || objective.is_empty() {
            return Err(SomaError::InvalidRequest(
                "title and objective are required".to_string(),
            ));
        }
        let permission_mode = validate_permission_mode(req.permission_mode.as_deref())?;
        let max_iterations = req.max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS);
        let max_consecutive_failures = req
            .max_consecutive_failures
            .unwrap_or(DEFAULT_MAX_CONSECUTIVE_FAILURES);
        if max_iterations == 0 || max_consecutive_failures == 0 {
            return Err(SomaError::InvalidRequest(
                "max_iterations and max_consecutive_failures must be >= 1".to_string(),
            ));
        }
        let record = GoalLoopRecord {
            id: format!("goal_{}", &Uuid::new_v4().simple().to_string()[..12]),
            title,
            objective,
            verify_command: req.verify_command.filter(|s| !s.trim().is_empty()),
            session_id: req.session_id.filter(|s| !s.trim().is_empty()),
            status: GoalStatus::Pending,
            iteration: 0,
            max_iterations,
            consecutive_failures: 0,
            max_consecutive_failures,
            budget_cap_tokens: req.budget_cap_tokens,
            tokens_used: 0,
            cost_tier: PINNED_COST_TIER.to_string(),
            permission_mode,
            halt_reason: None,
            history: Vec::new(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            owner_id: req
                .owner_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            project_id: req
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        };
        let mut guard = self.records.write();
        guard.push(record.clone());
        atomic_write_json(&self.path, &*guard)?;
        Ok(record)
    }

    /// Pauses a non-terminal goal loop.
    pub fn pause(&self, id: &str, now_ms: u64) -> Result<GoalLoopRecord, SomaError> {
        let mut guard = self.records.write();
        let rec = find_goal_mut(&mut guard, id)?;
        if rec.status.is_terminal() {
            return Err(SomaError::InvalidRequest(
                "cannot pause a terminal goal".to_string(),
            ));
        }
        rec.status = GoalStatus::Paused;
        rec.updated_at_ms = now_ms;
        let updated = rec.clone();
        atomic_write_json(&self.path, &*guard)?;
        Ok(updated)
    }

    /// Resumes a pending or paused goal loop into `Running`.
    pub fn resume(&self, id: &str, now_ms: u64) -> Result<GoalLoopRecord, SomaError> {
        let mut guard = self.records.write();
        let rec = find_goal_mut(&mut guard, id)?;
        if !matches!(rec.status, GoalStatus::Pending | GoalStatus::Paused) {
            return Err(SomaError::InvalidRequest(
                "only pending or paused goals can be resumed".to_string(),
            ));
        }
        rec.status = GoalStatus::Running;
        rec.updated_at_ms = now_ms;
        let updated = rec.clone();
        atomic_write_json(&self.path, &*guard)?;
        Ok(updated)
    }

    /// Stops a goal loop and marks it `Halted` with a reason.
    pub fn stop(&self, id: &str, reason: &str, now_ms: u64) -> Result<GoalLoopRecord, SomaError> {
        let mut guard = self.records.write();
        let rec = find_goal_mut(&mut guard, id)?;
        let halt_reason = if reason.trim().is_empty() {
            "stopped by user".to_string()
        } else {
            reason.trim().to_string()
        };
        rec.status = GoalStatus::Halted;
        rec.halt_reason = Some(halt_reason);
        rec.updated_at_ms = now_ms;
        let updated = rec.clone();
        atomic_write_json(&self.path, &*guard)?;
        Ok(updated)
    }

    /// Explicitly marks a non-terminal goal loop as `Completed`.
    pub fn complete(
        &self,
        id: &str,
        summary: &str,
        now_ms: u64,
    ) -> Result<GoalLoopRecord, SomaError> {
        let mut guard = self.records.write();
        let rec = find_goal_mut(&mut guard, id)?;
        if rec.status.is_terminal() {
            return Err(SomaError::InvalidRequest(
                "goal is already terminal".to_string(),
            ));
        }
        rec.status = GoalStatus::Completed;
        rec.halt_reason = None;
        rec.history.push(GoalIterationLog {
            iteration: rec.iteration,
            status: GoalStatus::Completed,
            summary: summary.to_string(),
            tokens_used: 0,
            timestamp_ms: now_ms,
        });
        rec.updated_at_ms = now_ms;
        let updated = rec.clone();
        atomic_write_json(&self.path, &*guard)?;
        Ok(updated)
    }

    /// Records one iteration outcome and triggers circuit breakers when limits are hit.
    pub fn record_iteration(
        &self,
        id: &str,
        ok: bool,
        tokens: u64,
        summary: &str,
        now_ms: u64,
    ) -> Result<GoalLoopRecord, SomaError> {
        let mut guard = self.records.write();
        let rec = find_goal_mut(&mut guard, id)?;
        if rec.status.is_terminal() {
            return Err(SomaError::InvalidRequest(
                "goal is already terminal".to_string(),
            ));
        }
        rec.iteration = rec.iteration.saturating_add(1);
        rec.tokens_used = rec.tokens_used.saturating_add(tokens);
        if ok {
            rec.consecutive_failures = 0;
            rec.status = GoalStatus::Verifying;
        } else {
            rec.consecutive_failures = rec.consecutive_failures.saturating_add(1);
            rec.status = GoalStatus::Running;
        }
        if rec.consecutive_failures >= rec.max_consecutive_failures {
            rec.status = GoalStatus::Halted;
            rec.halt_reason = Some("circuit breaker: max_consecutive_failures reached".to_string());
        } else if rec
            .budget_cap_tokens
            .is_some_and(|cap| rec.tokens_used >= cap)
        {
            rec.status = GoalStatus::Halted;
            rec.halt_reason = Some("circuit breaker: budget_cap_tokens reached".to_string());
        } else if rec.iteration >= rec.max_iterations {
            rec.status = GoalStatus::Halted;
            rec.halt_reason = Some("circuit breaker: max_iterations reached".to_string());
        }
        rec.history.push(GoalIterationLog {
            iteration: rec.iteration,
            status: rec.status,
            summary: summary.to_string(),
            tokens_used: tokens,
            timestamp_ms: now_ms,
        });
        rec.updated_at_ms = now_ms;
        let updated = rec.clone();
        atomic_write_json(&self.path, &*guard)?;
        Ok(updated)
    }

    /// Transitions persisted `Running` or `Verifying` goals to `Paused` after an abnormal crash.
    pub fn pause_active_after_crash(&self, reason: &str, now_ms: u64) -> Result<usize, SomaError> {
        let mut guard = self.records.write();
        let summary = if reason.trim().is_empty() {
            "paused after abnormal crash".to_string()
        } else {
            reason.trim().to_string()
        };
        let mut count = 0usize;
        for rec in guard.iter_mut() {
            if matches!(rec.status, GoalStatus::Running | GoalStatus::Verifying) {
                rec.status = GoalStatus::Paused;
                rec.updated_at_ms = now_ms;
                rec.history.push(GoalIterationLog {
                    iteration: rec.iteration,
                    status: GoalStatus::Paused,
                    summary: summary.clone(),
                    tokens_used: 0,
                    timestamp_ms: now_ms,
                });
                count += 1;
            }
        }
        if count > 0 {
            atomic_write_json(&self.path, &*guard)?;
        }
        Ok(count)
    }
}

fn find_goal_mut<'a>(
    records: &'a mut [GoalLoopRecord],
    id: &str,
) -> Result<&'a mut GoalLoopRecord, SomaError> {
    records
        .iter_mut()
        .find(|r| r.id == id)
        .ok_or_else(|| SomaError::SessionNotFound(format!("goal not found: {id}")))
}

/// Rejects `"bypass"` / `"bypass_all"` permission modes for unattended automation.
pub(crate) fn validate_permission_mode(raw: Option<&str>) -> Result<String, SomaError> {
    let mode = raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_PERMISSION_MODE);
    let lower = mode.to_ascii_lowercase();
    if lower == "bypass" || lower == "bypass_all" || lower.contains("bypass") {
        return Err(SomaError::InvalidRequest(format!(
            "permission_mode '{mode}' is forbidden"
        )));
    }
    Ok(lower)
}

/// Atomically writes JSON to `path` with a Windows-safe replace fallback.
pub(crate) fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), SomaError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| SomaError::Io(e.to_string()))?;
    }
    let data =
        serde_json::to_vec_pretty(value).map_err(|e| SomaError::Serialization(e.to_string()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("store.json");
    let tmp = path.with_file_name(format!(".{name}.tmp.{}", Uuid::new_v4().simple()));
    fs::write(&tmp, data).map_err(|e| SomaError::Io(e.to_string()))?;
    if let Err(e1) = fs::rename(&tmp, path) {
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        if let Err(e2) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(SomaError::Io(format!(
                "replace '{}': {e2} (init: {e1})",
                path.display()
            )));
        }
    }
    Ok(())
}
