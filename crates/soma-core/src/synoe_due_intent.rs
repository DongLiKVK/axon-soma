//! Durable idempotent due-intent store and worker dispatch entry across manual,
//! scheduled, goal-loop, and subtask triggers.
//!
//! # Module Card (§20.3)
//! - **Responsibility**: Durably persist idempotent due intents before creating logical tasks,
//!   ensure duplicate delivery or crash after intent commit before schedule advance yields
//!   EXACTLY ONE logical `Task`, never auto-consume pending intents on reopen, and expose a
//!   policy-gated worker dispatch entry covering manual, scheduled, goal-loop, and subtask kinds.
//! - **Single Owner**: `soma-core::synoe_due_intent::DueIntentStore` (`<data_dir>/synoe_due_intents.json`).
//! - **Allowed Callers**: `soma-core` scheduler, goal loop runner, manual task trigger, subtask
//!   dispatcher, recovery inspection, and tests.
//! - **Failure Modes**: `SomaError::Io` (including injected crash points), `SomaError::Serialization`,
//!   `SomaError::InvalidRequest` (empty key, conflicting payload digest, policy denial).
//! - **Recovery Command**: `cargo test -p soma-core --locked --offline --test synoe_policy_due_e2e`
//! - **Tests**: `crates/soma-core/tests/synoe_policy_due_e2e.rs`

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use axon_protocol::sha256_hex;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::SomaError;
use crate::goal_loop::atomic_write_json;
use crate::synoe_policy::{PolicyDecision, PolicyEvaluator, PolicyRequest};
use crate::task_state::{CreateTaskRequest, TaskKind, TaskRecord};
use crate::task_store::TaskStore;

const DUE_INTENTS_FILENAME: &str = "synoe_due_intents.json";

/// Trigger entry kind supported by the unified due-intent worker entry (§19.2 0C).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DueEntryKind {
    Manual,
    Scheduled,
    GoalLoop,
    Subtask,
}

impl DueEntryKind {
    /// Maps the due-intent entry kind onto the existing [`TaskKind`] stored in [`TaskStore`].
    #[must_use]
    pub const fn to_task_kind(self) -> TaskKind {
        match self {
            Self::Manual | Self::Subtask => TaskKind::Manual,
            Self::Scheduled => TaskKind::Schedule,
            Self::GoalLoop => TaskKind::GoalLoop,
        }
    }

    /// Returns the canonical `snake_case` name of this entry kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Scheduled => "scheduled",
            Self::GoalLoop => "goal_loop",
            Self::Subtask => "subtask",
        }
    }
}

/// Lifecycle state of a durable due intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DueIntentStatus {
    /// Intent committed durably; logical Task has not yet been materialized.
    Pending,
    /// Exactly one logical Task exists in `TaskStore`; schedule/cursor not yet advanced.
    TaskMaterialized,
    /// Task exists and schedule/cursor advance has been durably acknowledged.
    Dispatched,
}

/// Deterministic crash-injection points for recovery verification (§19.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueCrashPoint {
    /// Crash immediately after committing the intent record, before creating the Task.
    AfterIntentCommitBeforeTask,
    /// Crash immediately after committing the intent + Task, before advancing the schedule.
    AfterTaskCreateBeforeScheduleAdvance,
}

/// Durable record for a single logical due event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueIntentRecord {
    pub intent_id: String,
    pub intent_key: String,
    pub entry_kind: DueEntryKind,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    pub due_at_ms: u64,
    pub payload_sha256: String,
    pub status: DueIntentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub schedule_advanced: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatched_at_ms: Option<u64>,
    pub delivery_count: u64,
}

/// Request payload to commit a durable due intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnqueueDueIntentRequest {
    pub intent_key: String,
    pub entry_kind: DueEntryKind,
    pub title: String,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub parent_task_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub owner_id: Option<String>,
    pub due_at_ms: u64,
    /// Optional serialized trigger payload used to detect conflicting duplicate keys.
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// Result of attempting to commit a due intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueDueOutcome {
    Created(DueIntentRecord),
    Duplicate(DueIntentRecord),
}

impl EnqueueDueOutcome {
    /// Returns the persisted intent record regardless of whether it was newly created.
    #[must_use]
    pub fn record(&self) -> &DueIntentRecord {
        match self {
            Self::Created(r) | Self::Duplicate(r) => r,
        }
    }

    /// Returns `true` when this delivery was deduplicated against an existing intent.
    #[must_use]
    pub const fn is_duplicate(&self) -> bool {
        matches!(self, Self::Duplicate(_))
    }
}

/// Result of dispatching or reconciling a due intent into a logical [`TaskRecord`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueDispatchOutcome {
    pub intent: DueIntentRecord,
    pub task: TaskRecord,
    pub task_deduplicated: bool,
    pub schedule_advanced_now: bool,
}

/// Persisted snapshot envelope for `synoe_due_intents.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct DueIntentFile {
    schema_version: u32,
    intents: Vec<DueIntentRecord>,
}

/// Thread-safe, atomically persisted store for idempotent due intents.
///
/// Reopening the store (`open`) ONLY loads persisted records and NEVER auto-consumes
/// pending or unadvanced intents.
#[derive(Debug)]
pub struct DueIntentStore {
    data_dir: PathBuf,
    path: PathBuf,
    records: RwLock<BTreeMap<String, DueIntentRecord>>,
}

impl DueIntentStore {
    /// Opens or initializes `<data_dir>/synoe_due_intents.json`.
    /// Does NOT auto-consume pending intents or advance schedules on reopen.
    pub fn open(data_dir: PathBuf) -> Result<Self, SomaError> {
        fs::create_dir_all(&data_dir).map_err(|e| SomaError::Io(e.to_string()))?;
        let path = data_dir.join(DUE_INTENTS_FILENAME);
        let records = if path.exists() {
            let raw = fs::read(&path).map_err(|e| SomaError::Io(e.to_string()))?;
            let file: DueIntentFile = serde_json::from_slice(&raw)
                .map_err(|e| SomaError::Serialization(e.to_string()))?;
            file.intents
                .into_iter()
                .map(|r| (r.intent_key.clone(), r))
                .collect()
        } else {
            BTreeMap::new()
        };
        Ok(Self {
            data_dir,
            path,
            records: RwLock::new(records),
        })
    }

    /// Returns the backing storage directory.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Returns the backing JSON file path.
    #[must_use]
    pub fn file_path(&self) -> &Path {
        &self.path
    }

    /// Durably records a due intent keyed by `intent_key`.
    /// Duplicate deliveries with matching payload return `Duplicate` without creating a second record.
    /// Conflicting payloads reusing the same `intent_key` fail closed with `InvalidRequest`.
    pub fn enqueue(
        &self,
        req: EnqueueDueIntentRequest,
        now_ms: u64,
    ) -> Result<EnqueueDueOutcome, SomaError> {
        let intent_key = require_non_empty("intent_key", &req.intent_key)?;
        let title = require_non_empty("title", &req.title)?;
        let digest = compute_payload_digest(&req, &intent_key, &title)?;

        let mut guard = self.records.write();
        if let Some(existing) = guard.get_mut(&intent_key) {
            if existing.payload_sha256 != digest {
                return Err(SomaError::InvalidRequest(format!(
                    "conflicting payload for due intent_key '{intent_key}'"
                )));
            }
            existing.delivery_count = existing.delivery_count.saturating_add(1);
            existing.updated_at_ms = now_ms;
            let snapshot = existing.clone();
            Self::persist_locked(&self.path, &guard)?;
            return Ok(EnqueueDueOutcome::Duplicate(snapshot));
        }

        let record = DueIntentRecord {
            intent_id: format!("due_{}", Uuid::new_v4().simple()),
            intent_key: intent_key.clone(),
            entry_kind: req.entry_kind,
            title,
            source_id: trim_opt(req.source_id),
            parent_task_id: trim_opt(req.parent_task_id),
            project_id: trim_opt(req.project_id),
            session_id: trim_opt(req.session_id),
            owner_id: trim_opt(req.owner_id),
            due_at_ms: req.due_at_ms,
            payload_sha256: digest,
            status: DueIntentStatus::Pending,
            task_id: None,
            schedule_advanced: false,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            dispatched_at_ms: None,
            delivery_count: 1,
        };
        guard.insert(intent_key, record.clone());
        Self::persist_locked(&self.path, &guard)?;
        Ok(EnqueueDueOutcome::Created(record))
    }

    /// Commits a due intent, materializes EXACTLY ONE logical `Task` in `task_store`,
    /// and invokes `advance_schedule` once — supporting deterministic crash injection.
    pub fn record_and_dispatch<F>(
        &self,
        req: EnqueueDueIntentRequest,
        task_store: &TaskStore,
        crash_point: Option<DueCrashPoint>,
        advance_schedule: F,
        now_ms: u64,
    ) -> Result<DueDispatchOutcome, SomaError>
    where
        F: FnOnce(&DueIntentRecord) -> Result<(), SomaError>,
    {
        let enqueued = self.enqueue(req, now_ms)?;
        let intent_key = enqueued.record().intent_key.clone();
        self.dispatch_existing_with_crash(
            &intent_key,
            task_store,
            crash_point,
            advance_schedule,
            now_ms,
        )
    }

    /// Explicitly reconciles/dispatches an already-committed intent (used after reopen recovery).
    pub fn reconcile_intent<F>(
        &self,
        intent_key: &str,
        task_store: &TaskStore,
        advance_schedule: F,
        now_ms: u64,
    ) -> Result<DueDispatchOutcome, SomaError>
    where
        F: FnOnce(&DueIntentRecord) -> Result<(), SomaError>,
    {
        self.dispatch_existing_with_crash(intent_key, task_store, None, advance_schedule, now_ms)
    }

    /// Policy-gated worker dispatch entry covering manual, scheduled, goal-loop, and subtask kinds.
    pub fn dispatch_with_policy<F>(
        &self,
        req: EnqueueDueIntentRequest,
        task_store: &TaskStore,
        policy: &mut PolicyEvaluator,
        policy_req: &PolicyRequest,
        advance_schedule: F,
        now_ms: u64,
    ) -> Result<DueDispatchOutcome, SomaError>
    where
        F: FnOnce(&DueIntentRecord) -> Result<(), SomaError>,
    {
        // Commit the intent first so policy denials never lose track of the due trigger.
        let enqueued = self.enqueue(req, now_ms)?;
        let intent_key = enqueued.record().intent_key.clone();

        match policy.evaluate(policy_req, now_ms) {
            PolicyDecision::Allow { .. } => self.dispatch_existing_with_crash(
                &intent_key,
                task_store,
                None,
                advance_schedule,
                now_ms,
            ),
            PolicyDecision::Deny { reason } => Err(SomaError::InvalidRequest(format!(
                "worker dispatch denied by policy: {reason:?}"
            ))),
            PolicyDecision::Block { reason } => Err(SomaError::InvalidRequest(format!(
                "worker dispatch blocked by policy revocation: {reason:?}"
            ))),
            PolicyDecision::NeedsApproval {
                missing_summary,
                prompt_id,
            } => Err(SomaError::InvalidRequest(format!(
                "worker dispatch awaiting approval ({prompt_id}): {missing_summary}"
            ))),
        }
    }

    /// Lists all persisted due intents ordered by `intent_key`.
    #[must_use]
    pub fn list_all(&self) -> Vec<DueIntentRecord> {
        self.records.read().values().cloned().collect()
    }

    /// Returns all intents still in [`DueIntentStatus::Pending`] (never auto-consumed on reopen).
    #[must_use]
    pub fn pending_intents(&self) -> Vec<DueIntentRecord> {
        self.records
            .read()
            .values()
            .filter(|r| r.status == DueIntentStatus::Pending)
            .cloned()
            .collect()
    }

    /// Returns intents whose Task exists but whose schedule/cursor has not yet been advanced.
    #[must_use]
    pub fn unadvanced_materialized_intents(&self) -> Vec<DueIntentRecord> {
        self.records
            .read()
            .values()
            .filter(|r| r.status == DueIntentStatus::TaskMaterialized && !r.schedule_advanced)
            .cloned()
            .collect()
    }

    /// Looks up a single due intent by `intent_key`.
    #[must_use]
    pub fn get(&self, intent_key: &str) -> Option<DueIntentRecord> {
        self.records.read().get(intent_key).cloned()
    }

    fn dispatch_existing_with_crash<F>(
        &self,
        intent_key: &str,
        task_store: &TaskStore,
        crash_point: Option<DueCrashPoint>,
        advance_schedule: F,
        now_ms: u64,
    ) -> Result<DueDispatchOutcome, SomaError>
    where
        F: FnOnce(&DueIntentRecord) -> Result<(), SomaError>,
    {
        let snapshot = self
            .records
            .read()
            .get(intent_key)
            .cloned()
            .ok_or_else(|| {
                SomaError::InvalidRequest(format!("due intent not found: {intent_key}"))
            })?;

        if crash_point == Some(DueCrashPoint::AfterIntentCommitBeforeTask) {
            return Err(SomaError::Io(format!(
                "simulated crash after intent commit before task creation for '{intent_key}'"
            )));
        }

        // Deterministic event_id ensures TaskStore produces EXACTLY ONE logical Task even across crashes.
        let create_event_id = format!("due-intent:{intent_key}");
        let source_id = snapshot
            .source_id
            .clone()
            .or_else(|| snapshot.parent_task_id.clone());
        let create_res = task_store.create_task(
            CreateTaskRequest {
                title: snapshot.title.clone(),
                kind: Some(snapshot.entry_kind.to_task_kind()),
                source_id,
                owner_id: snapshot.owner_id.clone(),
                project_id: snapshot.project_id.clone(),
                session_id: snapshot.session_id.clone(),
                event_id: Some(create_event_id),
            },
            now_ms,
        )?;
        let task = create_res.record;
        let task_deduplicated = create_res.deduplicated;

        let already_advanced = {
            let mut guard = self.records.write();
            let rec = guard.get_mut(intent_key).ok_or_else(|| {
                SomaError::InvalidRequest(format!("due intent lost: {intent_key}"))
            })?;
            rec.task_id = Some(task.id.clone());
            if !rec.schedule_advanced {
                rec.status = DueIntentStatus::TaskMaterialized;
            }
            rec.updated_at_ms = now_ms;
            let adv = rec.schedule_advanced;
            Self::persist_locked(&self.path, &guard)?;
            adv
        };

        if crash_point == Some(DueCrashPoint::AfterTaskCreateBeforeScheduleAdvance) {
            return Err(SomaError::Io(format!(
                "simulated crash after task commit before advancing schedule for '{intent_key}'"
            )));
        }

        let mut schedule_advanced_now = false;
        let updated = if already_advanced {
            self.records
                .read()
                .get(intent_key)
                .cloned()
                .ok_or_else(|| {
                    SomaError::InvalidRequest(format!("due intent lost: {intent_key}"))
                })?
        } else {
            let before_advance = self
                .records
                .read()
                .get(intent_key)
                .cloned()
                .ok_or_else(|| {
                    SomaError::InvalidRequest(format!("due intent lost: {intent_key}"))
                })?;
            advance_schedule(&before_advance)?;
            schedule_advanced_now = true;

            let mut guard = self.records.write();
            let rec = guard.get_mut(intent_key).ok_or_else(|| {
                SomaError::InvalidRequest(format!("due intent lost: {intent_key}"))
            })?;
            rec.schedule_advanced = true;
            rec.status = DueIntentStatus::Dispatched;
            rec.dispatched_at_ms = Some(now_ms);
            rec.updated_at_ms = now_ms;
            let snap = rec.clone();
            Self::persist_locked(&self.path, &guard)?;
            snap
        };

        Ok(DueDispatchOutcome {
            intent: updated,
            task,
            task_deduplicated,
            schedule_advanced_now,
        })
    }

    fn persist_locked(
        path: &Path,
        records: &BTreeMap<String, DueIntentRecord>,
    ) -> Result<(), SomaError> {
        let file = DueIntentFile {
            schema_version: 1,
            intents: records.values().cloned().collect(),
        };
        atomic_write_json(path, &file)
    }
}

fn require_non_empty(field: &str, value: &str) -> Result<String, SomaError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(SomaError::InvalidRequest(format!(
            "{field} must not be empty"
        )));
    }
    Ok(trimmed.to_string())
}

fn trim_opt(val: Option<String>) -> Option<String> {
    val.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn compute_payload_digest(
    req: &EnqueueDueIntentRequest,
    intent_key: &str,
    title: &str,
) -> Result<String, SomaError> {
    let canonical = serde_json::json!({
        "intent_key": intent_key,
        "entry_kind": req.entry_kind,
        "title": title,
        "source_id": trim_opt(req.source_id.clone()),
        "parent_task_id": trim_opt(req.parent_task_id.clone()),
        "project_id": trim_opt(req.project_id.clone()),
        "session_id": trim_opt(req.session_id.clone()),
        "owner_id": trim_opt(req.owner_id.clone()),
        "due_at_ms": req.due_at_ms,
        "payload": req.payload,
    });
    let bytes =
        serde_json::to_vec(&canonical).map_err(|e| SomaError::Serialization(e.to_string()))?;
    Ok(sha256_hex(&bytes))
}
