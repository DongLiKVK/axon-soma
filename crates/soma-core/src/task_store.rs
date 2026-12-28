//! Persistent, restart-safe, idempotent store for tasks, attempts, verifications, and transitions.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use parking_lot::RwLock;
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::SomaError;
use crate::goal_loop::atomic_write_json;
use crate::task_state::{
    AttemptStatus, CreateTaskRequest, EventApplyResult, ExecutionAttemptRecord,
    FinishAttemptRequest, RecordVerificationRequest, StartAttemptRequest, TaskDetailView, TaskKind,
    TaskRecord, TaskState, TaskTransitionEvent, TransitionTaskRequest, VerificationResultRecord,
};

#[derive(Debug, Default)]
struct TaskStoreState {
    tasks: Vec<TaskRecord>,
    attempts: Vec<ExecutionAttemptRecord>,
    verifications: Vec<VerificationResultRecord>,
    transitions: Vec<TaskTransitionEvent>,
    next_seq: u64,
    seen_event_ids: HashSet<String>,
    task_by_event_id: HashMap<String, String>,
    start_attempt_by_event_id: HashMap<String, String>,
    finish_attempt_by_event_id: HashMap<String, String>,
    verification_by_event_id: HashMap<String, String>,
    transition_task_by_event_id: HashMap<String, String>,
}

impl TaskStoreState {
    fn rebuild_indexes(&mut self) {
        self.seen_event_ids.clear();
        self.task_by_event_id.clear();
        self.start_attempt_by_event_id.clear();
        self.finish_attempt_by_event_id.clear();
        self.verification_by_event_id.clear();
        self.transition_task_by_event_id.clear();

        for task in &self.tasks {
            if let Some(ref ev) = task.create_event_id {
                self.seen_event_ids.insert(ev.clone());
                self.task_by_event_id.insert(ev.clone(), task.id.clone());
            }
            if let Some(ref ev) = task.last_event_id {
                self.seen_event_ids.insert(ev.clone());
            }
        }
        for attempt in &self.attempts {
            self.seen_event_ids.insert(attempt.event_id.clone());
            self.start_attempt_by_event_id
                .insert(attempt.event_id.clone(), attempt.attempt_id.clone());
            if let Some(ref ev) = attempt.finish_event_id {
                self.seen_event_ids.insert(ev.clone());
                self.finish_attempt_by_event_id
                    .insert(ev.clone(), attempt.attempt_id.clone());
            }
        }
        for verification in &self.verifications {
            self.seen_event_ids.insert(verification.event_id.clone());
            self.verification_by_event_id.insert(
                verification.event_id.clone(),
                verification.verification_id.clone(),
            );
        }
        for transition in &self.transitions {
            self.seen_event_ids.insert(transition.event_id.clone());
            self.transition_task_by_event_id
                .insert(transition.event_id.clone(), transition.task_id.clone());
        }
        self.next_seq = self
            .transitions
            .iter()
            .map(|t| t.seq)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
    }
}

/// Thread-safe, atomically persisted store for task lifecycle state and audit logs.
#[derive(Debug)]
pub struct TaskStore {
    data_dir: PathBuf,
    tasks_path: PathBuf,
    attempts_path: PathBuf,
    verifications_path: PathBuf,
    transitions_path: PathBuf,
    state: RwLock<TaskStoreState>,
}

impl TaskStore {
    /// Opens or initializes the task store under `data_dir`, rebuilding deduplication indexes
    /// across all four backing files.
    pub fn open(data_dir: PathBuf) -> Result<Self, SomaError> {
        fs::create_dir_all(&data_dir).map_err(|e| SomaError::Io(e.to_string()))?;
        let tasks_path = data_dir.join("tasks.json");
        let attempts_path = data_dir.join("task_attempts.json");
        let verifications_path = data_dir.join("task_verifications.json");
        let transitions_path = data_dir.join("task_transitions.jsonl");

        let mut store_state = TaskStoreState {
            tasks: load_json_vec(&tasks_path)?,
            attempts: load_json_vec(&attempts_path)?,
            verifications: load_json_vec(&verifications_path)?,
            transitions: load_transitions_jsonl(&transitions_path)?,
            ..TaskStoreState::default()
        };
        store_state.rebuild_indexes();

        Ok(Self {
            data_dir,
            tasks_path,
            attempts_path,
            verifications_path,
            transitions_path,
            state: RwLock::new(store_state),
        })
    }

    /// Returns the backing directory path for task storage.
    #[must_use]
    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    /// Creates and persists a new task in [`TaskState::Pending`], deduplicating by `event_id`.
    pub fn create_task(
        &self,
        req: CreateTaskRequest,
        now_ms: u64,
    ) -> Result<EventApplyResult<TaskRecord>, SomaError> {
        let event_id = trim_opt(req.event_id);
        let mut guard = self.state.write();

        if let Some(ref ev) = event_id {
            if let Some(existing_id) = guard.task_by_event_id.get(ev) {
                let record = find_task(&guard.tasks, existing_id)?;
                return Ok(deduplicated(record));
            }
            if guard.seen_event_ids.contains(ev) {
                return Err(SomaError::InvalidRequest(format!(
                    "event_id '{ev}' already used by another operation"
                )));
            }
        }

        let title = require_non_empty("title", &req.title)?;
        let record = TaskRecord {
            id: gen_id("task"),
            title,
            kind: req.kind.unwrap_or_default(),
            source_id: trim_opt(req.source_id),
            owner_id: trim_opt(req.owner_id),
            project_id: trim_opt(req.project_id),
            session_id: trim_opt(req.session_id),
            state: TaskState::Pending,
            current_attempt_id: None,
            attempt_count: 0,
            last_verification_id: None,
            terminal_reason: None,
            create_event_id: event_id.clone(),
            last_event_id: event_id.clone(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        };

        guard.tasks.push(record.clone());
        if let Err(err) = atomic_write_json(&self.tasks_path, &guard.tasks) {
            guard.tasks.pop();
            return Err(err);
        }
        if let Some(ev) = event_id {
            guard.seen_event_ids.insert(ev.clone());
            guard.task_by_event_id.insert(ev, record.id.clone());
        }

        Ok(applied(record))
    }

    /// Lists tasks optionally filtered by lifecycle `state`, `owner_id`, and `project_id`.
    #[must_use]
    pub fn list_tasks(
        &self,
        state: Option<TaskState>,
        owner_id: Option<&str>,
        project_id: Option<&str>,
    ) -> Vec<TaskRecord> {
        let owner_filter = trim_str_opt(owner_id);
        let project_filter = trim_str_opt(project_id);
        let guard = self.state.read();
        guard
            .tasks
            .iter()
            .filter(|t| state.is_none_or(|s| t.state == s))
            .filter(|t| owner_filter.is_none_or(|o| t.owner_id.as_deref() == Some(o)))
            .filter(|t| project_filter.is_none_or(|p| t.project_id.as_deref() == Some(p)))
            .cloned()
            .collect()
    }

    /// Returns a single task record by identifier, if present.
    #[must_use]
    pub fn get_task(&self, id: &str) -> Option<TaskRecord> {
        let guard = self.state.read();
        guard.tasks.iter().find(|t| t.id == id).cloned()
    }

    /// Returns a task along with its attempts, verifications, and transition history.
    #[must_use]
    pub fn get_task_detail(&self, id: &str) -> Option<TaskDetailView> {
        let guard = self.state.read();
        let task = guard.tasks.iter().find(|t| t.id == id)?.clone();
        let attempts = guard
            .attempts
            .iter()
            .filter(|a| a.task_id == id)
            .cloned()
            .collect();
        let verifications = guard
            .verifications
            .iter()
            .filter(|v| v.task_id == id)
            .cloned()
            .collect();
        let transitions = guard
            .transitions
            .iter()
            .filter(|tr| tr.task_id == id)
            .cloned()
            .collect();
        Some(TaskDetailView {
            task,
            attempts,
            verifications,
            transitions,
        })
    }

    /// Finds the first task matching a `(kind, source_id)` pair.
    #[must_use]
    pub fn find_by_source(&self, kind: TaskKind, source_id: &str) -> Option<TaskRecord> {
        let source = source_id.trim();
        if source.is_empty() {
            return None;
        }
        let guard = self.state.read();
        guard
            .tasks
            .iter()
            .find(|t| t.kind == kind && t.source_id.as_deref() == Some(source))
            .cloned()
    }

    /// Lists all execution attempts belonging to `task_id`.
    #[must_use]
    pub fn list_attempts(&self, task_id: &str) -> Vec<ExecutionAttemptRecord> {
        let guard = self.state.read();
        guard
            .attempts
            .iter()
            .filter(|a| a.task_id == task_id)
            .cloned()
            .collect()
    }

    /// Lists all verification results belonging to `task_id`.
    #[must_use]
    pub fn list_verifications(&self, task_id: &str) -> Vec<VerificationResultRecord> {
        let guard = self.state.read();
        guard
            .verifications
            .iter()
            .filter(|v| v.task_id == task_id)
            .cloned()
            .collect()
    }

    /// Lists all state transition audit events belonging to `task_id`.
    #[must_use]
    pub fn list_transitions(&self, task_id: &str) -> Vec<TaskTransitionEvent> {
        let guard = self.state.read();
        guard
            .transitions
            .iter()
            .filter(|tr| tr.task_id == task_id)
            .cloned()
            .collect()
    }

    /// Applies a validated state transition to `task_id`, appending to `task_transitions.jsonl`
    /// and updating `tasks.json`. Deduplicates by `event_id`.
    pub fn transition(
        &self,
        task_id: &str,
        req: TransitionTaskRequest,
        now_ms: u64,
    ) -> Result<EventApplyResult<TaskRecord>, SomaError> {
        let event_id = require_non_empty("event_id", &req.event_id)?;
        let mut guard = self.state.write();

        if let Some(existing_task_id) = guard.transition_task_by_event_id.get(&event_id) {
            if existing_task_id != task_id {
                return Err(SomaError::InvalidRequest(format!(
                    "event_id '{event_id}' already used for task '{existing_task_id}'"
                )));
            }
            let record = find_task(&guard.tasks, existing_task_id)?;
            return Ok(deduplicated(record));
        }
        if guard.seen_event_ids.contains(&event_id) {
            return Err(SomaError::InvalidRequest(format!(
                "event_id '{event_id}' already used by another operation"
            )));
        }

        let idx = find_task_index(&guard.tasks, task_id)?;
        let from_state = guard.tasks[idx].state;
        if !from_state.can_transition_to(req.to_state) {
            return Err(SomaError::InvalidRequest(format!(
                "invalid task transition from {from_state} to {}",
                req.to_state
            )));
        }

        let reason = trim_opt(req.reason);
        let actor = trim_opt(req.actor);
        let attempt_id = trim_opt(req.attempt_id);
        let verification_id = trim_opt(req.verification_id);

        let event = TaskTransitionEvent {
            seq: guard.next_seq,
            event_id: event_id.clone(),
            task_id: task_id.to_string(),
            from_state,
            to_state: req.to_state,
            reason: reason.clone(),
            actor,
            attempt_id: attempt_id.clone(),
            verification_id: verification_id.clone(),
            timestamp_ms: now_ms,
        };

        let previous = guard.tasks[idx].clone();
        let mut updated = previous.clone();
        updated.state = req.to_state;
        updated.updated_at_ms = now_ms;
        updated.last_event_id = Some(event_id.clone());
        if let Some(att_id) = attempt_id {
            updated.current_attempt_id = Some(att_id);
        }
        if let Some(ver_id) = verification_id {
            updated.last_verification_id = Some(ver_id);
        }
        if req.to_state.is_terminal() {
            updated.terminal_reason = reason;
        }

        append_transition_jsonl(&self.transitions_path, &event)?;
        guard.tasks[idx] = updated.clone();
        if let Err(err) = atomic_write_json(&self.tasks_path, &guard.tasks) {
            guard.tasks[idx] = previous;
            return Err(err);
        }

        guard.next_seq = guard.next_seq.saturating_add(1);
        guard.transitions.push(event);
        guard.seen_event_ids.insert(event_id.clone());
        guard
            .transition_task_by_event_id
            .insert(event_id, task_id.to_string());

        Ok(applied(updated))
    }

    /// Starts a new execution attempt for `task_id`, incrementing `attempt_count` and
    /// deduplicating by `event_id`.
    pub fn start_attempt(
        &self,
        task_id: &str,
        req: StartAttemptRequest,
        now_ms: u64,
    ) -> Result<EventApplyResult<ExecutionAttemptRecord>, SomaError> {
        let event_id = require_non_empty("event_id", &req.event_id)?;
        let mut guard = self.state.write();

        if let Some(existing_att_id) = guard.start_attempt_by_event_id.get(&event_id) {
            let record = find_attempt(&guard.attempts, existing_att_id)?;
            if record.task_id != task_id {
                return Err(SomaError::InvalidRequest(format!(
                    "event_id '{event_id}' already used for task '{}'",
                    record.task_id
                )));
            }
            return Ok(deduplicated(record));
        }
        if guard.seen_event_ids.contains(&event_id) {
            return Err(SomaError::InvalidRequest(format!(
                "event_id '{event_id}' already used by another operation"
            )));
        }

        let task_idx = find_task_index(&guard.tasks, task_id)?;
        if guard.tasks[task_idx].state.is_terminal() {
            return Err(SomaError::InvalidRequest(
                "cannot start attempt on terminal task".to_string(),
            ));
        }

        let attempt_number = guard.tasks[task_idx].attempt_count.saturating_add(1);
        let record = ExecutionAttemptRecord {
            attempt_id: gen_id("att"),
            task_id: task_id.to_string(),
            attempt_number,
            status: AttemptStatus::Started,
            event_id: event_id.clone(),
            finish_event_id: None,
            started_at_ms: now_ms,
            finished_at_ms: None,
            model_request_count: 0,
            tokens_used: 0,
            summary: None,
            error: None,
        };

        let previous_task = guard.tasks[task_idx].clone();
        guard.attempts.push(record.clone());
        if let Err(err) = atomic_write_json(&self.attempts_path, &guard.attempts) {
            guard.attempts.pop();
            return Err(err);
        }

        guard.tasks[task_idx].attempt_count = attempt_number;
        guard.tasks[task_idx].current_attempt_id = Some(record.attempt_id.clone());
        guard.tasks[task_idx].last_event_id = Some(event_id.clone());
        guard.tasks[task_idx].updated_at_ms = now_ms;
        if let Err(err) = atomic_write_json(&self.tasks_path, &guard.tasks) {
            guard.tasks[task_idx] = previous_task;
            return Err(err);
        }

        guard.seen_event_ids.insert(event_id.clone());
        guard
            .start_attempt_by_event_id
            .insert(event_id, record.attempt_id.clone());

        Ok(applied(record))
    }

    /// Finishes an in-flight execution attempt for `task_id`, deduplicating by `event_id`.
    pub fn finish_attempt(
        &self,
        task_id: &str,
        attempt_id: &str,
        req: FinishAttemptRequest,
        now_ms: u64,
    ) -> Result<EventApplyResult<ExecutionAttemptRecord>, SomaError> {
        let event_id = require_non_empty("event_id", &req.event_id)?;
        let mut guard = self.state.write();

        if let Some(existing_att_id) = guard.finish_attempt_by_event_id.get(&event_id) {
            let record = find_attempt(&guard.attempts, existing_att_id)?;
            if record.task_id != task_id || record.attempt_id != attempt_id {
                return Err(SomaError::InvalidRequest(format!(
                    "event_id '{event_id}' already used for attempt '{}'",
                    record.attempt_id
                )));
            }
            return Ok(deduplicated(record));
        }
        if guard.seen_event_ids.contains(&event_id) {
            return Err(SomaError::InvalidRequest(format!(
                "event_id '{event_id}' already used by another operation"
            )));
        }
        if req.status == AttemptStatus::Started {
            return Err(SomaError::InvalidRequest(
                "finish_attempt status cannot be started".to_string(),
            ));
        }

        let task_idx = find_task_index(&guard.tasks, task_id)?;
        let att_idx = guard
            .attempts
            .iter()
            .position(|a| a.attempt_id == attempt_id && a.task_id == task_id)
            .ok_or_else(|| {
                SomaError::SessionNotFound(format!("attempt not found: {attempt_id}"))
            })?;
        if guard.attempts[att_idx].finished_at_ms.is_some() {
            return Err(SomaError::InvalidRequest(format!(
                "attempt '{attempt_id}' is already finished"
            )));
        }

        let previous_attempt = guard.attempts[att_idx].clone();
        let mut updated = previous_attempt.clone();
        updated.status = req.status;
        updated.finish_event_id = Some(event_id.clone());
        updated.finished_at_ms = Some(now_ms);
        updated.model_request_count = req.model_request_count;
        updated.tokens_used = req.tokens_used;
        updated.summary = trim_opt(req.summary);
        updated.error = trim_opt(req.error);

        guard.attempts[att_idx] = updated.clone();
        if let Err(err) = atomic_write_json(&self.attempts_path, &guard.attempts) {
            guard.attempts[att_idx] = previous_attempt;
            return Err(err);
        }

        let previous_task = guard.tasks[task_idx].clone();
        guard.tasks[task_idx].last_event_id = Some(event_id.clone());
        guard.tasks[task_idx].updated_at_ms = now_ms;
        if let Err(err) = atomic_write_json(&self.tasks_path, &guard.tasks) {
            guard.tasks[task_idx] = previous_task;
            return Err(err);
        }

        guard.seen_event_ids.insert(event_id.clone());
        guard
            .finish_attempt_by_event_id
            .insert(event_id, attempt_id.to_string());

        Ok(applied(updated))
    }

    /// Records a verification result for `task_id`, deduplicating by `event_id`.
    pub fn record_verification(
        &self,
        task_id: &str,
        req: RecordVerificationRequest,
        now_ms: u64,
    ) -> Result<EventApplyResult<VerificationResultRecord>, SomaError> {
        let event_id = require_non_empty("event_id", &req.event_id)?;
        let mut guard = self.state.write();

        if let Some(existing_ver_id) = guard.verification_by_event_id.get(&event_id) {
            let record = find_verification(&guard.verifications, existing_ver_id)?;
            if record.task_id != task_id {
                return Err(SomaError::InvalidRequest(format!(
                    "event_id '{event_id}' already used for task '{}'",
                    record.task_id
                )));
            }
            return Ok(deduplicated(record));
        }
        if guard.seen_event_ids.contains(&event_id) {
            return Err(SomaError::InvalidRequest(format!(
                "event_id '{event_id}' already used by another operation"
            )));
        }

        let checker = require_non_empty("checker", &req.checker)?;
        let summary = require_non_empty("summary", &req.summary)?;
        let task_idx = find_task_index(&guard.tasks, task_id)?;

        let record = VerificationResultRecord {
            verification_id: gen_id("ver"),
            task_id: task_id.to_string(),
            attempt_id: trim_opt(req.attempt_id),
            verdict: req.verdict,
            checker,
            summary,
            details: trim_opt(req.details),
            event_id: event_id.clone(),
            recorded_at_ms: now_ms,
        };

        guard.verifications.push(record.clone());
        if let Err(err) = atomic_write_json(&self.verifications_path, &guard.verifications) {
            guard.verifications.pop();
            return Err(err);
        }

        let previous_task = guard.tasks[task_idx].clone();
        guard.tasks[task_idx].last_verification_id = Some(record.verification_id.clone());
        guard.tasks[task_idx].last_event_id = Some(event_id.clone());
        guard.tasks[task_idx].updated_at_ms = now_ms;
        if let Err(err) = atomic_write_json(&self.tasks_path, &guard.tasks) {
            guard.tasks[task_idx] = previous_task;
            return Err(err);
        }

        guard.seen_event_ids.insert(event_id.clone());
        guard
            .verification_by_event_id
            .insert(event_id, record.verification_id.clone());

        Ok(applied(record))
    }
}

fn applied<T>(record: T) -> EventApplyResult<T> {
    EventApplyResult {
        applied: true,
        deduplicated: false,
        record,
    }
}

fn deduplicated<T>(record: T) -> EventApplyResult<T> {
    EventApplyResult {
        applied: false,
        deduplicated: true,
        record,
    }
}

fn gen_id(prefix: &str) -> String {
    format!("{prefix}_{}", &Uuid::new_v4().simple().to_string()[..12])
}

fn trim_opt(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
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

fn find_task_index(tasks: &[TaskRecord], id: &str) -> Result<usize, SomaError> {
    tasks
        .iter()
        .position(|t| t.id == id)
        .ok_or_else(|| SomaError::SessionNotFound(format!("task not found: {id}")))
}

fn find_task(tasks: &[TaskRecord], id: &str) -> Result<TaskRecord, SomaError> {
    tasks
        .iter()
        .find(|t| t.id == id)
        .cloned()
        .ok_or_else(|| SomaError::SessionNotFound(format!("task not found: {id}")))
}

fn find_attempt(
    attempts: &[ExecutionAttemptRecord],
    attempt_id: &str,
) -> Result<ExecutionAttemptRecord, SomaError> {
    attempts
        .iter()
        .find(|a| a.attempt_id == attempt_id)
        .cloned()
        .ok_or_else(|| SomaError::SessionNotFound(format!("attempt not found: {attempt_id}")))
}

fn find_verification(
    verifications: &[VerificationResultRecord],
    verification_id: &str,
) -> Result<VerificationResultRecord, SomaError> {
    verifications
        .iter()
        .find(|v| v.verification_id == verification_id)
        .cloned()
        .ok_or_else(|| {
            SomaError::SessionNotFound(format!("verification not found: {verification_id}"))
        })
}

fn load_json_vec<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>, SomaError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read(path).map_err(|e| SomaError::Io(e.to_string()))?;
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Ok(Vec::new());
    }
    serde_json::from_slice(&raw).map_err(|e| SomaError::Serialization(e.to_string()))
}

fn load_transitions_jsonl(path: &Path) -> Result<Vec<TaskTransitionEvent>, SomaError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = fs::File::open(path).map_err(|e| SomaError::Io(e.to_string()))?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for line in reader.lines() {
        let line = line.map_err(|e| SomaError::Io(e.to_string()))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let ev =
            serde_json::from_str(trimmed).map_err(|e| SomaError::Serialization(e.to_string()))?;
        events.push(ev);
    }
    Ok(events)
}

fn append_transition_jsonl(path: &Path, event: &TaskTransitionEvent) -> Result<(), SomaError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| SomaError::Io(e.to_string()))?;
    }
    let line = serde_json::to_string(event).map_err(|e| SomaError::Serialization(e.to_string()))?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| SomaError::Io(e.to_string()))?;
    writeln!(file, "{line}").map_err(|e| SomaError::Io(e.to_string()))?;
    file.flush().map_err(|e| SomaError::Io(e.to_string()))
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;
    use crate::task_state::VerificationVerdict;

    #[test]
    fn task_store_lifecycle_and_restart_safe_dedup() {
        let dir = tempdir().unwrap();
        let store = TaskStore::open(dir.path().to_path_buf()).unwrap();

        let created = store
            .create_task(
                CreateTaskRequest {
                    title: "  Build feature  ".to_string(),
                    kind: Some(TaskKind::GoalLoop),
                    source_id: Some(" goal_1 ".to_string()),
                    owner_id: Some(" owner_a ".to_string()),
                    project_id: Some("   ".to_string()),
                    session_id: None,
                    event_id: Some("ev_create_1".to_string()),
                },
                100,
            )
            .unwrap();
        assert!(created.applied && !created.deduplicated);
        assert!(created.record.id.starts_with("task_"));
        assert_eq!(created.record.title, "Build feature");
        assert_eq!(created.record.source_id.as_deref(), Some("goal_1"));
        assert_eq!(created.record.project_id, None);

        let dup_create = store
            .create_task(
                CreateTaskRequest {
                    title: "Ignored".to_string(),
                    kind: None,
                    source_id: None,
                    owner_id: None,
                    project_id: None,
                    session_id: None,
                    event_id: Some("ev_create_1".to_string()),
                },
                101,
            )
            .unwrap();
        assert!(!dup_create.applied && dup_create.deduplicated);
        assert_eq!(dup_create.record.id, created.record.id);

        let task_id = created.record.id.clone();
        assert_eq!(
            store
                .find_by_source(TaskKind::GoalLoop, "goal_1")
                .unwrap()
                .id,
            task_id
        );

        let tr1 = store
            .transition(
                &task_id,
                TransitionTaskRequest {
                    to_state: TaskState::Running,
                    event_id: "ev_tr_1".to_string(),
                    reason: Some("start".to_string()),
                    actor: Some("runner".to_string()),
                    attempt_id: None,
                    verification_id: None,
                },
                200,
            )
            .unwrap();
        assert!(tr1.applied && tr1.record.state == TaskState::Running);

        let att = store
            .start_attempt(
                &task_id,
                StartAttemptRequest {
                    event_id: "ev_att_1".to_string(),
                },
                210,
            )
            .unwrap();
        assert!(att.applied && att.record.attempt_id.starts_with("att_"));
        assert_eq!(att.record.attempt_number, 1);

        let fin = store
            .finish_attempt(
                &task_id,
                &att.record.attempt_id,
                FinishAttemptRequest {
                    status: AttemptStatus::Succeeded,
                    event_id: "ev_fin_1".to_string(),
                    model_request_count: 3,
                    tokens_used: 500,
                    summary: Some("ok".to_string()),
                    error: None,
                },
                250,
            )
            .unwrap();
        assert!(fin.applied && fin.record.status == AttemptStatus::Succeeded);

        let ver = store
            .record_verification(
                &task_id,
                RecordVerificationRequest {
                    attempt_id: Some(att.record.attempt_id.clone()),
                    verdict: VerificationVerdict::Passed,
                    checker: "cargo_test".to_string(),
                    summary: "all green".to_string(),
                    details: None,
                    event_id: "ev_ver_1".to_string(),
                },
                260,
            )
            .unwrap();
        assert!(ver.applied && ver.record.verification_id.starts_with("ver_"));

        // Reopen from disk and verify restart-safe dedup across all 4 files.
        let reopened = TaskStore::open(dir.path().to_path_buf()).unwrap();
        let dup_create_after_restart = reopened
            .create_task(
                CreateTaskRequest {
                    title: "Ignored after restart".to_string(),
                    kind: None,
                    source_id: None,
                    owner_id: None,
                    project_id: None,
                    session_id: None,
                    event_id: Some("ev_create_1".to_string()),
                },
                299,
            )
            .unwrap();
        assert!(!dup_create_after_restart.applied && dup_create_after_restart.deduplicated);
        assert_eq!(dup_create_after_restart.record.id, task_id);
        let dup_tr = reopened
            .transition(
                &task_id,
                TransitionTaskRequest {
                    to_state: TaskState::Running,
                    event_id: "ev_tr_1".to_string(),
                    reason: None,
                    actor: None,
                    attempt_id: None,
                    verification_id: None,
                },
                300,
            )
            .unwrap();
        assert!(!dup_tr.applied && dup_tr.deduplicated);

        let dup_att = reopened
            .start_attempt(
                &task_id,
                StartAttemptRequest {
                    event_id: "ev_att_1".to_string(),
                },
                301,
            )
            .unwrap();
        assert!(!dup_att.applied && dup_att.deduplicated);
        assert_eq!(reopened.list_attempts(&task_id).len(), 1);

        let dup_ver = reopened
            .record_verification(
                &task_id,
                RecordVerificationRequest {
                    attempt_id: None,
                    verdict: VerificationVerdict::Failed,
                    checker: "other".to_string(),
                    summary: "other".to_string(),
                    details: None,
                    event_id: "ev_ver_1".to_string(),
                },
                302,
            )
            .unwrap();
        assert!(!dup_ver.applied && dup_ver.deduplicated);
        assert_eq!(reopened.list_verifications(&task_id).len(), 1);

        let detail = reopened.get_task_detail(&task_id).unwrap();
        assert_eq!(detail.attempts.len(), 1);
        assert_eq!(detail.verifications.len(), 1);
        assert_eq!(detail.transitions.len(), 1);
        assert_eq!(detail.transitions[0].seq, 1);

        // Cross-operation event_id reuse between start_attempt and finish_attempt is rejected.
        let cross_fin = reopened.finish_attempt(
            &task_id,
            &att.record.attempt_id,
            FinishAttemptRequest {
                status: AttemptStatus::Failed,
                event_id: "ev_att_1".to_string(),
                model_request_count: 0,
                tokens_used: 0,
                summary: None,
                error: None,
            },
            350,
        );
        assert!(matches!(cross_fin, Err(SomaError::InvalidRequest(_))));
        let cross_start = reopened.start_attempt(
            &task_id,
            StartAttemptRequest {
                event_id: "ev_fin_1".to_string(),
            },
            351,
        );
        assert!(matches!(cross_start, Err(SomaError::InvalidRequest(_))));

        // Invalid transition rejected.
        let err = reopened
            .transition(
                &task_id,
                TransitionTaskRequest {
                    to_state: TaskState::Pending,
                    event_id: "ev_bad".to_string(),
                    reason: None,
                    actor: None,
                    attempt_id: None,
                    verification_id: None,
                },
                400,
            )
            .unwrap_err();
        assert!(matches!(err, SomaError::InvalidRequest(_)));
    }
}
