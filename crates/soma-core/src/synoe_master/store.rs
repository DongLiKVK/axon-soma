//! Durable atomic persistence store for the Synoe Master Host under `<data_dir>/synoe_master/`.
//!
//! Enforces single active chain per `(project, goal_id)`, single controller lease per run with
//! epoch bump on takeover, notification-before-cursor durability, and reopen-readonly safety.

use std::fs;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde_json::Value;

use crate::goal_loop::atomic_write_json;
use crate::synoe_master::event_log::{
    EventIngestOutcome, ingest_event, read_events_since, read_quarantined,
};
pub use crate::synoe_master::store_state::{
    MasterPersistedState, RunLease, SubmitIdempotencyEntry, goal_chain_key,
};
use crate::synoe_master::types::{
    ControlState, MasterError, MasterRunRecord, NotificationRecord, RunBinding, RunEventRecord,
};

const STORE_SUBDIR: &str = "synoe_master";
const STATE_FILE: &str = "state.json";
const EVENTS_DIR: &str = "events";

/// Thread-safe, atomically persisted store for the Synoe Master Host.
#[derive(Debug)]
pub struct MasterStore {
    root_dir: PathBuf,
    state_path: PathBuf,
    events_dir: PathBuf,
    inner: Mutex<MasterPersistedState>,
}

impl MasterStore {
    /// Opens `<data_dir>/synoe_master/`, triggering `reopen_readonly` if previous state was
    /// active or uncleanly shut down.
    pub fn open(data_dir: &Path) -> Result<Self, MasterError> {
        let root_dir = data_dir.join(STORE_SUBDIR);
        let events_dir = root_dir.join(EVENTS_DIR);
        fs::create_dir_all(&events_dir).map_err(|e| MasterError::Io(e.to_string()))?;
        let state_path = root_dir.join(STATE_FILE);

        let mut state = if state_path.exists() {
            let raw =
                fs::read_to_string(&state_path).map_err(|e| MasterError::Io(e.to_string()))?;
            let mut loaded: MasterPersistedState = serde_json::from_str(&raw)
                .map_err(|e| MasterError::Serialization(e.to_string()))?;
            let has_active = loaded.runs.values().any(|r| r.control_state.is_active());
            if !loaded.clean_shutdown || has_active || loaded.reopen_readonly {
                loaded.reopen_readonly = true;
                loaded.reopen_reason = Some(if !loaded.clean_shutdown {
                    "previous host shutdown was unclean; reconcile read-only before continuing"
                        .into()
                } else if has_active {
                    "active runs detected on reopen; read-only recovery confirmation required"
                        .into()
                } else {
                    loaded
                        .reopen_reason
                        .clone()
                        .unwrap_or_else(|| "awaiting reopen confirmation".into())
                });
            }
            loaded
        } else {
            MasterPersistedState::default()
        };

        state.clean_shutdown = false;
        atomic_write_json(&state_path, &state)
            .map_err(|e| MasterError::Io(format!("persist master state: {e}")))?;
        Ok(Self {
            root_dir,
            state_path,
            events_dir,
            inner: Mutex::new(state),
        })
    }

    /// Returns the `<data_dir>/synoe_master` directory path.
    #[must_use]
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Returns a cloned snapshot of persisted state.
    #[must_use]
    pub fn snapshot(&self) -> MasterPersistedState {
        self.inner.lock().clone()
    }

    /// Fails with `ReopenReadonly` if host requires explicit recovery confirmation.
    pub fn ensure_writable(&self) -> Result<(), MasterError> {
        let guard = self.inner.lock();
        if guard.reopen_readonly {
            return Err(MasterError::ReopenReadonly(
                guard
                    .reopen_reason
                    .clone()
                    .unwrap_or_else(|| "confirm_reopen required".into()),
            ));
        }
        Ok(())
    }

    /// Clears `reopen_readonly` after explicit operator confirmation.
    pub fn confirm_reopen(&self, confirmed_by: &str) -> Result<(), MasterError> {
        if confirmed_by.trim().is_empty() {
            return Err(MasterError::InvalidInput(
                "confirmed_by must not be empty".into(),
            ));
        }
        let mut guard = self.inner.lock();
        guard.reopen_readonly = false;
        guard.reopen_reason = None;
        atomic_write_json(&self.state_path, &*guard).map_err(|e| MasterError::Io(e.to_string()))
    }

    /// Registers a new run while enforcing single active chain per `(project, goal_id)`.
    pub fn insert_new_run(
        &self,
        run: MasterRunRecord,
        owner_id: &str,
        now_sec: u64,
    ) -> Result<(), MasterError> {
        let mut guard = self.inner.lock();
        let chain_key = format!("{}::{}", run.binding.project, run.binding.goal_id);
        if let Some(existing_id) = guard.active_goal_chains.get(&chain_key)
            && guard
                .runs
                .get(existing_id)
                .is_some_and(|e| e.control_state.is_active())
        {
            return Err(MasterError::Conflict(format!(
                "active chain already exists for ({}, {}) under run '{existing_id}'",
                run.binding.project, run.binding.goal_id
            )));
        }
        let run_id = run.binding.run_id.clone();
        let epoch = run.binding.epoch;
        guard.runs.insert(run_id.clone(), run);
        guard.active_goal_chains.insert(chain_key, run_id.clone());
        guard.leases.insert(
            run_id,
            RunLease {
                owner_id: owner_id.into(),
                epoch,
                acquired_at_sec: now_sec,
            },
        );
        atomic_write_json(&self.state_path, &*guard).map_err(|e| MasterError::Io(e.to_string()))
    }

    /// Returns a cloned run record by `run_id`.
    pub fn get_run(&self, run_id: &str) -> Result<MasterRunRecord, MasterError> {
        self.inner
            .lock()
            .runs
            .get(run_id)
            .cloned()
            .ok_or_else(|| MasterError::NotFound(format!("run not found: {run_id}")))
    }

    /// Mutates a run record atomically and releases the active-goal chain if terminal.
    pub fn update_run<F>(&self, run_id: &str, f: F) -> Result<MasterRunRecord, MasterError>
    where
        F: FnOnce(&mut MasterRunRecord) -> Result<(), MasterError>,
    {
        let mut guard = self.inner.lock();
        let rec = guard
            .runs
            .get_mut(run_id)
            .ok_or_else(|| MasterError::NotFound(format!("run not found: {run_id}")))?;
        f(rec)?;
        let updated = rec.clone();
        if matches!(updated.control_state, ControlState::Stopped) {
            let key = format!("{}::{}", updated.binding.project, updated.binding.goal_id);
            if guard.active_goal_chains.get(&key).map(String::as_str) == Some(run_id) {
                guard.active_goal_chains.remove(&key);
            }
        }
        atomic_write_json(&self.state_path, &*guard).map_err(|e| MasterError::Io(e.to_string()))?;
        Ok(updated)
    }

    /// Acquires or takes over the single controller lease for a run; takeover bumps `epoch`.
    pub fn acquire_or_takeover_lease(
        &self,
        run_id: &str,
        owner_id: &str,
        takeover: bool,
        now_sec: u64,
    ) -> Result<u64, MasterError> {
        let mut guard = self.inner.lock();
        let current_epoch = guard
            .runs
            .get(run_id)
            .ok_or_else(|| MasterError::NotFound(format!("run not found: {run_id}")))?
            .binding
            .epoch;
        let new_epoch = match guard.leases.get(run_id) {
            Some(lease) if lease.owner_id == owner_id => lease.epoch,
            Some(_) if !takeover => {
                return Err(MasterError::Conflict(format!(
                    "run '{run_id}' lease held by another controller"
                )));
            }
            Some(lease) => lease.epoch.saturating_add(1),
            None => current_epoch.max(1),
        };
        if let Some(run) = guard.runs.get_mut(run_id) {
            run.binding.epoch = new_epoch;
        }
        guard.leases.insert(
            run_id.into(),
            RunLease {
                owner_id: owner_id.into(),
                epoch: new_epoch,
                acquired_at_sec: now_sec,
            },
        );
        atomic_write_json(&self.state_path, &*guard).map_err(|e| MasterError::Io(e.to_string()))?;
        Ok(new_epoch)
    }

    /// Verifies `owner_id` still holds the single controller lease for `run_id`.
    pub fn ensure_lease_owner(&self, run_id: &str, owner_id: &str) -> Result<(), MasterError> {
        let guard = self.inner.lock();
        if !guard.runs.contains_key(run_id) {
            return Err(MasterError::NotFound(format!("run not found: {run_id}")));
        }
        match guard.leases.get(run_id) {
            Some(lease) if lease.owner_id == owner_id => Ok(()),
            Some(lease) => Err(MasterError::Conflict(format!(
                "run '{run_id}' lease lost to '{}'; refusing new action",
                lease.owner_id
            ))),
            None => Err(MasterError::Conflict(format!(
                "run '{run_id}' has no active lease"
            ))),
        }
    }

    /// Advances `inbox_cursor` monotonically after all real notifications are durably persisted.
    pub fn advance_inbox_cursor(&self, next_cursor: u64) -> Result<(), MasterError> {
        let mut guard = self.inner.lock();
        if next_cursor > guard.inbox_cursor {
            guard.inbox_cursor = next_cursor;
            atomic_write_json(&self.state_path, &*guard)
                .map_err(|e| MasterError::Io(e.to_string()))?;
        }
        Ok(())
    }

    /// Records a 1:1 mapping from an external run identifier to internal `run_id`.
    pub fn map_external_run_id(
        &self,
        external_id: &str,
        internal_id: &str,
    ) -> Result<(), MasterError> {
        let mut guard = self.inner.lock();
        if let Some(existing) = guard.external_run_id_map.get(external_id)
            && existing != internal_id
        {
            return Err(MasterError::Conflict(format!(
                "external_run_id '{external_id}' already mapped to '{existing}'"
            )));
        }
        guard
            .external_run_id_map
            .insert(external_id.into(), internal_id.into());
        atomic_write_json(&self.state_path, &*guard).map_err(|e| MasterError::Io(e.to_string()))
    }

    /// Checks and records `synoe_submit` idempotency table.
    pub fn check_or_record_submit_idempotency(
        &self,
        key: &str,
        request_sha256: &str,
        run_id: &str,
    ) -> Result<Option<String>, MasterError> {
        let mut guard = self.inner.lock();
        if let Some(existing) = guard.submit_idempotency.get(key) {
            if existing.request_sha256 == request_sha256 {
                return Ok(Some(existing.run_id.clone()));
            }
            return Err(MasterError::Conflict(format!(
                "idempotency_key '{key}' reused with different digest"
            )));
        }
        guard.submit_idempotency.insert(
            key.into(),
            SubmitIdempotencyEntry {
                request_sha256: request_sha256.into(),
                run_id: run_id.into(),
            },
        );
        atomic_write_json(&self.state_path, &*guard).map_err(|e| MasterError::Io(e.to_string()))?;
        Ok(None)
    }

    /// Persists a deduplicated notification BEFORE advancing `inbox_cursor`.
    pub fn persist_notification_before_cursor(
        &self,
        mut notif: NotificationRecord,
        next_cursor: Option<u64>,
    ) -> Result<bool, MasterError> {
        let mut guard = self.inner.lock();
        let dedup_key = format!(
            "{}|{}|{}|{}|{}",
            notif.binding.project,
            notif.binding.run_id,
            notif.binding.attempt_id,
            notif.event_id,
            notif.digest
        );
        notif.dedup_key = dedup_key.clone();
        let inserted = guard.notified_dedup_keys.insert(dedup_key);
        if inserted {
            guard.notifications.push(notif);
            atomic_write_json(&self.state_path, &*guard)
                .map_err(|e| MasterError::Io(e.to_string()))?;
        }
        if let Some(cursor) = next_cursor
            && cursor > guard.inbox_cursor
        {
            guard.inbox_cursor = cursor;
            atomic_write_json(&self.state_path, &*guard)
                .map_err(|e| MasterError::Io(e.to_string()))?;
        }
        Ok(inserted)
    }

    /// Advances the watch cursor for a specific run after validation and persistence.
    pub fn set_watch_cursor(&self, run_id: &str, cursor: u64) -> Result<(), MasterError> {
        let mut guard = self.inner.lock();
        let entry = guard.watch_cursors.entry(run_id.into()).or_insert(0);
        if cursor > *entry {
            *entry = cursor;
            atomic_write_json(&self.state_path, &*guard)
                .map_err(|e| MasterError::Io(e.to_string()))?;
        }
        Ok(())
    }

    /// Appends a run event enforcing contiguous `seq`, replay dedup, quarantine, and staging.
    #[allow(clippy::too_many_arguments)]
    pub fn record_event(
        &self,
        run_id: &str,
        event_id: &str,
        source_seq: u64,
        binding: RunBinding,
        event_type: &str,
        payload: Value,
        timestamp_sec: u64,
    ) -> Result<EventIngestOutcome, MasterError> {
        ingest_event(
            &self.events_dir,
            run_id,
            event_id,
            source_seq,
            binding,
            event_type,
            payload,
            timestamp_sec,
        )
    }

    /// Reads committed run events strictly after `since_seq`.
    pub fn events_since(
        &self,
        run_id: &str,
        since_seq: u64,
    ) -> Result<Vec<RunEventRecord>, MasterError> {
        read_events_since(&self.events_dir, run_id, since_seq)
    }

    /// Reads quarantined events for auditing and tests.
    pub fn quarantined_events(&self, run_id: &str) -> Result<Vec<RunEventRecord>, MasterError> {
        read_quarantined(&self.events_dir, run_id)
    }

    /// Marks the current store state cleanly shut down so next reopen knows exit was graceful.
    pub fn mark_clean_shutdown(&self) -> Result<(), MasterError> {
        let mut guard = self.inner.lock();
        guard.clean_shutdown = true;
        atomic_write_json(&self.state_path, &*guard).map_err(|e| MasterError::Io(e.to_string()))
    }
}
