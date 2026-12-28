//! Persistent lifecycle state machine and ownership tracking for Synoe automation.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axon_protocol::sha256_hex;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::SomaError;
use crate::goal_loop::atomic_write_json;

/// Schema version for persisted [`PersistedLifecycleRecord`] payloads.
pub const LIFECYCLE_SCHEMA_VERSION: u32 = 1;

const LIFECYCLE_FILE_NAME: &str = "automation_lifecycle.json";
const DEFAULT_BRIDGE_CLIENT_ID: &str = "synoe-local";

/// Identifies the client, project scope, and ephemeral process instance owning automation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeOwner {
    pub client_id: String,
    pub project_id: String,
    pub instance_id: String,
}

impl RuntimeOwner {
    /// Builds a bridge runtime owner scoped to `workspace_root` (falling back to `data_dir`).
    #[must_use]
    pub fn for_bridge(workspace_root: Option<&Path>, data_dir: &Path) -> Self {
        let seed = workspace_root.unwrap_or(data_dir).to_string_lossy();
        let project_hash = sha256_hex(seed.as_bytes());
        let instance_hex = Uuid::new_v4().simple().to_string();
        Self {
            client_id: DEFAULT_BRIDGE_CLIENT_ID.to_string(),
            project_id: format!("proj_{}", &project_hash[..12]),
            instance_id: format!("inst_{}", &instance_hex[..12]),
        }
    }

    /// Returns `true` when optional non-blank `client_id` and `project_id` match this owner.
    #[must_use]
    pub fn matches_scope(&self, client_id: Option<&str>, project_id: Option<&str>) -> bool {
        let client_ok = client_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_none_or(|value| value == self.client_id);
        let project_ok = project_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .is_none_or(|value| value == self.project_id);
        client_ok && project_ok
    }
}

/// Persisted lifecycle state of the background automation runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeLifecycleState {
    #[default]
    Idle,
    Running,
    StoppedClean,
    AwaitingRecovery,
}

/// Cause of the most recent automation runtime shutdown.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownKind {
    #[default]
    None,
    UserExit,
    ExplicitStop,
    Crash,
}

/// Persisted lifecycle snapshot stored at `<data_dir>/automation_lifecycle.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedLifecycleRecord {
    pub schema_version: u32,
    pub state: RuntimeLifecycleState,
    pub last_shutdown_kind: ShutdownKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<RuntimeOwner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_instance_id: Option<String>,
    pub requires_user_resume: bool,
    pub recovered_from_crash: bool,
    pub stop_count: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
}

impl Default for PersistedLifecycleRecord {
    fn default() -> Self {
        Self {
            schema_version: LIFECYCLE_SCHEMA_VERSION,
            state: RuntimeLifecycleState::Idle,
            last_shutdown_kind: ShutdownKind::None,
            owner: None,
            previous_instance_id: None,
            requires_user_resume: false,
            recovered_from_crash: false,
            stop_count: 0,
            updated_at_ms: 0,
            stop_reason: None,
        }
    }
}

/// Result payload returned when requesting an automation runtime stop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopOutcome {
    pub stopped: bool,
    pub idempotent_noop: bool,
    pub owner_mismatch: bool,
    pub status: crate::AutomationRunnerStatus,
}

/// Thread-safe, atomically persisted lifecycle store for `<data_dir>/automation_lifecycle.json`.
#[derive(Debug)]
pub struct AutomationLifecycleStore {
    path: PathBuf,
    record: RwLock<PersistedLifecycleRecord>,
}

impl AutomationLifecycleStore {
    /// Opens or initializes the automation lifecycle store under `data_dir`.
    pub fn open(data_dir: PathBuf, default_owner: RuntimeOwner) -> Result<Self, SomaError> {
        fs::create_dir_all(&data_dir).map_err(|err| SomaError::Io(err.to_string()))?;
        let path = data_dir.join(LIFECYCLE_FILE_NAME);
        let record = if path.exists() {
            let raw = fs::read(&path).map_err(|err| SomaError::Io(err.to_string()))?;
            let loaded: PersistedLifecycleRecord = serde_json::from_slice(&raw)
                .map_err(|err| SomaError::Serialization(err.to_string()))?;
            let (reconciled, should_persist) = reconcile_on_open(loaded, default_owner);
            if should_persist {
                atomic_write_json(&path, &reconciled)?;
            }
            reconciled
        } else {
            PersistedLifecycleRecord {
                owner: Some(default_owner),
                ..PersistedLifecycleRecord::default()
            }
        };
        Ok(Self {
            path,
            record: RwLock::new(record),
        })
    }

    /// Returns the backing JSON file path for this lifecycle store.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns a cloned snapshot of the current lifecycle record.
    #[must_use]
    pub fn record(&self) -> PersistedLifecycleRecord {
        self.record.read().clone()
    }

    /// Marks the runtime as `Running` for `owner` and persists the updated record.
    pub fn mark_started(
        &self,
        owner: &RuntimeOwner,
        now_ms: u64,
    ) -> Result<PersistedLifecycleRecord, SomaError> {
        let mut guard = self.record.write();
        let mut next = guard.clone();
        next.schema_version = LIFECYCLE_SCHEMA_VERSION;
        next.state = RuntimeLifecycleState::Running;
        next.owner = Some(owner.clone());
        next.requires_user_resume = false;
        next.recovered_from_crash = false;
        next.stop_reason = None;
        next.updated_at_ms = now_ms;
        atomic_write_json(&self.path, &next)?;
        *guard = next.clone();
        Ok(next)
    }

    /// Idempotently marks the runtime as `StoppedClean`, returning `(record, changed)`.
    pub fn mark_stopped(
        &self,
        kind: ShutdownKind,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<(PersistedLifecycleRecord, bool), SomaError> {
        let normalized_reason = normalize_reason(reason);
        let mut guard = self.record.write();
        match guard.state {
            RuntimeLifecycleState::StoppedClean => Ok((guard.clone(), false)),
            RuntimeLifecycleState::Running => {
                let mut next = guard.clone();
                next.schema_version = LIFECYCLE_SCHEMA_VERSION;
                next.state = RuntimeLifecycleState::StoppedClean;
                next.last_shutdown_kind = kind;
                next.requires_user_resume = true;
                next.stop_count = next.stop_count.saturating_add(1);
                next.updated_at_ms = now_ms;
                next.stop_reason = normalized_reason;
                atomic_write_json(&self.path, &next)?;
                *guard = next.clone();
                Ok((next, true))
            }
            RuntimeLifecycleState::Idle | RuntimeLifecycleState::AwaitingRecovery => {
                let changed = guard.state != RuntimeLifecycleState::StoppedClean
                    || guard.last_shutdown_kind != kind
                    || guard.stop_reason != normalized_reason;
                if !changed {
                    return Ok((guard.clone(), false));
                }
                let mut next = guard.clone();
                next.schema_version = LIFECYCLE_SCHEMA_VERSION;
                next.state = RuntimeLifecycleState::StoppedClean;
                next.last_shutdown_kind = kind;
                next.requires_user_resume = true;
                next.updated_at_ms = now_ms;
                next.stop_reason = normalized_reason;
                atomic_write_json(&self.path, &next)?;
                *guard = next.clone();
                Ok((next, true))
            }
        }
    }
}

fn reconcile_on_open(
    old: PersistedLifecycleRecord,
    default_owner: RuntimeOwner,
) -> (PersistedLifecycleRecord, bool) {
    match old.state {
        RuntimeLifecycleState::Running => {
            let previous_instance_id = old.owner.map(|owner| owner.instance_id);
            let updated = PersistedLifecycleRecord {
                schema_version: LIFECYCLE_SCHEMA_VERSION,
                state: RuntimeLifecycleState::AwaitingRecovery,
                last_shutdown_kind: ShutdownKind::Crash,
                owner: Some(default_owner),
                previous_instance_id,
                requires_user_resume: true,
                recovered_from_crash: true,
                stop_count: old.stop_count,
                updated_at_ms: now_unix_ms(),
                stop_reason: old.stop_reason,
            };
            (updated, true)
        }
        RuntimeLifecycleState::StoppedClean => {
            let previous_instance_id = old
                .owner
                .map(|owner| owner.instance_id)
                .or(old.previous_instance_id);
            let updated = PersistedLifecycleRecord {
                schema_version: LIFECYCLE_SCHEMA_VERSION,
                state: RuntimeLifecycleState::AwaitingRecovery,
                last_shutdown_kind: old.last_shutdown_kind,
                owner: Some(default_owner),
                previous_instance_id,
                requires_user_resume: true,
                recovered_from_crash: false,
                stop_count: old.stop_count,
                updated_at_ms: now_unix_ms(),
                stop_reason: old.stop_reason,
            };
            (updated, true)
        }
        RuntimeLifecycleState::AwaitingRecovery => {
            let updated = PersistedLifecycleRecord {
                schema_version: LIFECYCLE_SCHEMA_VERSION,
                state: RuntimeLifecycleState::AwaitingRecovery,
                last_shutdown_kind: old.last_shutdown_kind,
                owner: Some(default_owner),
                previous_instance_id: old.previous_instance_id,
                requires_user_resume: true,
                recovered_from_crash: old.recovered_from_crash,
                stop_count: old.stop_count,
                updated_at_ms: old.updated_at_ms,
                stop_reason: old.stop_reason,
            };
            (updated, false)
        }
        RuntimeLifecycleState::Idle => {
            let updated = PersistedLifecycleRecord {
                schema_version: LIFECYCLE_SCHEMA_VERSION,
                state: RuntimeLifecycleState::Idle,
                last_shutdown_kind: ShutdownKind::None,
                owner: Some(default_owner),
                previous_instance_id: old.previous_instance_id,
                requires_user_resume: false,
                recovered_from_crash: false,
                stop_count: old.stop_count,
                updated_at_ms: old.updated_at_ms,
                stop_reason: old.stop_reason,
            };
            (updated, false)
        }
    }
}

fn normalize_reason(reason: Option<&str>) -> Option<String> {
    reason
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| u64::try_from(dur.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn runtime_owner_scope_and_bridge_generation() {
        let dir = tempdir().expect("tempdir");
        let workspace = dir.path().join("workspace");
        let data_dir = dir.path().join("data");

        let owner_a = RuntimeOwner::for_bridge(Some(&workspace), &data_dir);
        let owner_b = RuntimeOwner::for_bridge(Some(&workspace), &data_dir);
        let owner_fallback = RuntimeOwner::for_bridge(None, &data_dir);

        assert_eq!(owner_a.client_id, "synoe-local");
        assert!(owner_a.project_id.starts_with("proj_"));
        assert_eq!(owner_a.project_id.len(), 17);
        assert_eq!(owner_a.project_id, owner_b.project_id);
        assert_ne!(owner_a.project_id, owner_fallback.project_id);
        assert!(owner_a.instance_id.starts_with("inst_"));
        assert_eq!(owner_a.instance_id.len(), 17);
        assert_ne!(owner_a.instance_id, owner_b.instance_id);

        let pid = owner_a.project_id.as_str();
        assert!(owner_a.matches_scope(None, None));
        assert!(owner_a.matches_scope(Some("   "), Some("")));
        assert!(owner_a.matches_scope(Some(" synoe-local "), Some(pid)));
        assert!(!owner_a.matches_scope(Some("other-client"), None));
        assert!(!owner_a.matches_scope(None, Some("proj_000000000000")));
    }

    #[test]
    fn open_missing_file_stays_idle_without_persisting() {
        let dir = tempdir().expect("tempdir");
        let owner = RuntimeOwner::for_bridge(None, dir.path());
        let store =
            AutomationLifecycleStore::open(dir.path().to_path_buf(), owner.clone()).expect("open");

        assert!(!store.path().exists());
        let rec = store.record();
        assert_eq!(rec.schema_version, LIFECYCLE_SCHEMA_VERSION);
        assert_eq!(rec.state, RuntimeLifecycleState::Idle);
        assert_eq!(rec.last_shutdown_kind, ShutdownKind::None);
        assert_eq!(rec.owner, Some(owner));
        assert!(!rec.requires_user_resume);
        assert!(!rec.recovered_from_crash);
        assert_eq!(rec.stop_count, 0);
    }

    #[test]
    fn crash_detection_and_recovery_on_reopen() {
        let dir = tempdir().expect("tempdir");
        let owner_1 = RuntimeOwner::for_bridge(None, dir.path());
        let store_1 = AutomationLifecycleStore::open(dir.path().to_path_buf(), owner_1.clone())
            .expect("open 1");
        let started = store_1.mark_started(&owner_1, 1_000).expect("mark_started");
        assert_eq!(started.state, RuntimeLifecycleState::Running);
        assert!(store_1.path().exists());

        let owner_2 = RuntimeOwner::for_bridge(None, dir.path());
        let store_2 = AutomationLifecycleStore::open(dir.path().to_path_buf(), owner_2.clone())
            .expect("open 2");
        let recovered = store_2.record();
        assert_eq!(recovered.state, RuntimeLifecycleState::AwaitingRecovery);
        assert_eq!(recovered.last_shutdown_kind, ShutdownKind::Crash);
        assert!(recovered.recovered_from_crash);
        assert!(recovered.requires_user_resume);
        let prev = Some(owner_1.instance_id.as_str());
        assert_eq!(recovered.previous_instance_id.as_deref(), prev);
        assert_eq!(recovered.owner, Some(owner_2));

        let owner_3 = RuntimeOwner::for_bridge(None, dir.path());
        let store_3 =
            AutomationLifecycleStore::open(dir.path().to_path_buf(), owner_3).expect("open 3");
        let persisted = store_3.record();
        assert_eq!(persisted.state, RuntimeLifecycleState::AwaitingRecovery);
        assert_eq!(persisted.last_shutdown_kind, ShutdownKind::Crash);
        assert!(persisted.recovered_from_crash);
        assert!(persisted.requires_user_resume);
        assert_eq!(persisted.previous_instance_id.as_deref(), prev);
    }

    #[test]
    fn mark_stopped_is_idempotent_and_clean_reopen_transitions_to_awaiting_recovery() {
        let dir = tempdir().expect("tempdir");
        let owner_1 = RuntimeOwner::for_bridge(None, dir.path());
        let store_1 = AutomationLifecycleStore::open(dir.path().to_path_buf(), owner_1.clone())
            .expect("open 1");
        store_1.mark_started(&owner_1, 100).expect("start");

        let (stopped, changed) = store_1
            .mark_stopped(ShutdownKind::ExplicitStop, Some("  user requested  "), 200)
            .expect("stop 1");
        assert!(changed);
        assert_eq!(stopped.state, RuntimeLifecycleState::StoppedClean);
        assert_eq!(stopped.last_shutdown_kind, ShutdownKind::ExplicitStop);
        assert_eq!(stopped.stop_count, 1);
        assert!(stopped.requires_user_resume);
        assert_eq!(stopped.stop_reason.as_deref(), Some("user requested"));
        assert_eq!(stopped.updated_at_ms, 200);

        let (noop, changed_again) = store_1
            .mark_stopped(ShutdownKind::UserExit, Some("ignored"), 300)
            .expect("stop 2");
        assert!(!changed_again);
        assert_eq!(noop, stopped);

        let owner_2 = RuntimeOwner::for_bridge(None, dir.path());
        let store_2 = AutomationLifecycleStore::open(dir.path().to_path_buf(), owner_2.clone())
            .expect("open 2");
        let rec = store_2.record();
        assert_eq!(rec.state, RuntimeLifecycleState::AwaitingRecovery);
        assert_eq!(rec.last_shutdown_kind, ShutdownKind::ExplicitStop);
        assert!(!rec.recovered_from_crash);
        assert!(rec.requires_user_resume);
        assert_eq!(
            rec.previous_instance_id.as_deref(),
            Some(owner_1.instance_id.as_str())
        );
        assert_eq!(rec.owner, Some(owner_2));
    }

    #[test]
    fn mark_stopped_from_idle_does_not_increment_stop_count() {
        let dir = tempdir().expect("tempdir");
        let owner = RuntimeOwner::for_bridge(None, dir.path());
        let store = AutomationLifecycleStore::open(dir.path().to_path_buf(), owner).expect("open");

        let (stopped, changed) = store
            .mark_stopped(ShutdownKind::UserExit, Some("   "), 500)
            .expect("stop from idle");
        assert!(changed);
        assert_eq!(stopped.state, RuntimeLifecycleState::StoppedClean);
        assert_eq!(stopped.last_shutdown_kind, ShutdownKind::UserExit);
        assert_eq!(stopped.stop_count, 0);
        assert_eq!(stopped.stop_reason, None);
        assert!(stopped.requires_user_resume);
    }
}
