//! Shared desktop lifecycle supervisor for **Synoe / Axon Soma**.
//!
//! # §20.3 Module Ownership & Contract
//! - **Responsibility**: Own the host/execution-tree lifecycle boundary shared by
//!   `soma-desktop` and `packaging/tauri`: monotonic render-hang detection (with
//!   native-modal exemption per U08), supervisor lease heartbeat & lease-loss
//!   shutdown, stop-gate-first force termination of managed execution trees
//!   (leaving unrelated sibling/shared processes untouched), durable atomic
//!   `supervisor_state.json` persistence for pending write intents, and reopen
//!   on-disk SHA-256 verification requiring explicit `confirm_recovery` before
//!   new execution is admitted.
//! - **Single Owner**: `supervisor-tauri` (`apps/soma-desktop/src/supervisor.rs`).
//! - **Allowed Callers**: `apps/soma-desktop/src/main.rs`,
//!   `packaging/tauri/src/main.rs`, and `apps/soma-desktop/tests/supervisor_lifecycle_e2e.rs`.
//! - **Failure Modes**: Stop-gate closed due to render hang, lease timeout, host
//!   exit, or pending recovery; managed tree kill command failure; unreadable
//!   target file or hash mismatch (`ExternalConflict`); state-file I/O or JSON
//!   parse error.
//! - **Recovery Command**: Inspect via [`DesktopSupervisor::inspect_reopen_state`],
//!   resolve any `ExternalConflict` items manually, then call
//!   [`DesktopSupervisor::confirm_recovery`].
//! - **Tests**: `cargo test -p soma-desktop --locked --offline --test supervisor_lifecycle_e2e`.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axon_protocol::sha256_hex;
use serde::{Deserialize, Serialize};

use crate::DesktopError;

/// File name for durable supervisor state inside the application data directory.
pub const SUPERVISOR_STATE_FILE: &str = "supervisor_state.json";

/// Default monotonic threshold before declaring the renderer hung (per §11.2 / U08).
pub const DEFAULT_RENDER_HANG_THRESHOLD: Duration = Duration::from_secs(5);

/// Default monotonic lease heartbeat timeout before terminating the execution tree.
pub const DEFAULT_LEASE_TIMEOUT: Duration = Duration::from_secs(30);

/// Monotonic counter used to generate unique temp-file names for atomic persistence.
static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration for [`DesktopSupervisor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorConfig {
    /// Path to `supervisor_state.json`.
    pub state_path: PathBuf,
    /// Render heartbeat silence threshold before suspending new sends.
    pub render_hang_threshold: Duration,
    /// Lease heartbeat silence threshold before force-killing the managed tree.
    pub lease_timeout: Duration,
}

impl SupervisorConfig {
    /// Creates a config using default thresholds and `<data_dir>/supervisor_state.json`.
    #[must_use]
    pub fn for_data_dir(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            state_path: data_dir.into().join(SUPERVISOR_STATE_FILE),
            render_hang_threshold: DEFAULT_RENDER_HANG_THRESHOLD,
            lease_timeout: DEFAULT_LEASE_TIMEOUT,
        }
    }
}

/// High-level lifecycle state of the supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorMode {
    /// Admission gate is open for authorized work.
    Active,
    /// Reopened with unclean state or pending write intents; waiting for `confirm_recovery`.
    AwaitingRecoveryConfirmation,
    /// Renderer stopped responding (without an active native modal); new sends are halted.
    SuspendedRenderHang,
    /// Supervisor lease expired; managed execution tree has been terminated.
    LeaseExpired,
    /// Stopped via `force_kill_execution_tree` or `shutdown_and_reap`.
    Stopped,
}

/// Durable lifecycle state of a single write intent recorded before/after disk mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteIntentStatus {
    /// Intent persisted before mutating the target file on disk.
    PreWrite,
    /// Write completed on disk; awaiting durable receipt/commit acknowledgement.
    PostWritePendingReceipt,
    /// Write and receipt both durably committed.
    Committed,
}

/// Persisted record for a pending or committed file write intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingWriteIntent {
    /// Stable operation/intent identifier.
    pub intent_id: String,
    /// Owning logical task identifier.
    pub task_id: String,
    /// Target file path on disk.
    pub target_path: PathBuf,
    /// Expected SHA-256 hex digest before write (`None` if file did not exist).
    #[serde(default)]
    pub pre_sha256: Option<String>,
    /// Expected SHA-256 hex digest after write (`None` if write removes the file).
    #[serde(default)]
    pub post_sha256: Option<String>,
    /// Recorded protocol status of this intent.
    pub status: WriteIntentStatus,
    /// Wall-clock timestamp (Unix epoch milliseconds) when this record was updated.
    pub updated_at_ms: u64,
}

/// Classification produced by [`DesktopSupervisor::inspect_reopen_state`] after hashing disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReopenWriteClassification {
    /// On-disk state still matches `pre_sha256`; write did not land.
    PreWriteNotApplied,
    /// On-disk state already matches `post_sha256`, but durable receipt is missing.
    /// Must NOT be re-applied.
    PostWriteNeedsReceipt,
    /// Intent was recorded as `Committed` and on-disk state matches `post_sha256`.
    AlreadyCommitted,
    /// On-disk state matches neither `pre_sha256` nor `post_sha256`, a committed write
    /// disappeared, or the target file could not be read.
    ExternalConflict,
}

/// Per-intent verification finding returned on reopen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReopenWriteFinding {
    pub intent_id: String,
    pub task_id: String,
    pub target_path: PathBuf,
    pub recorded_status: WriteIntentStatus,
    pub pre_sha256: Option<String>,
    pub post_sha256: Option<String>,
    pub actual_sha256: Option<String>,
    pub classification: ReopenWriteClassification,
    /// Always `false` for `PostWriteNeedsReceipt`, `AlreadyCommitted`, and `ExternalConflict`.
    pub safe_to_reapply: bool,
    pub reason: String,
}

/// Read-only reopen verification report produced by [`DesktopSupervisor::inspect_reopen_state`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReopenReport {
    pub state_path: PathBuf,
    pub requires_confirmation: bool,
    pub stop_gate_closed: bool,
    pub clean_shutdown_recorded: bool,
    pub last_stop_reason: Option<String>,
    pub has_conflicts: bool,
    /// Always `false`: reopen never auto-resumes or auto-consumes pending intents.
    pub auto_resumed: bool,
    pub findings: Vec<ReopenWriteFinding>,
}

/// Result returned by [`DesktopSupervisor::confirm_recovery`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryOutcome {
    pub confirmed_by: String,
    pub confirmed_at_ms: u64,
    pub admission_open: bool,
    pub quarantined_conflicts: Vec<String>,
    pub needs_receipt_intents: Vec<String>,
    pub pre_write_not_applied_intents: Vec<String>,
}

/// Tracked process belonging to the managed execution tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedProcess {
    pub pid: u32,
    pub label: String,
    pub registered_at_ms: u64,
}

/// Per-PID kill outcome from terminating the managed execution tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessKillResult {
    pub pid: u32,
    pub label: String,
    pub ok: bool,
    pub detail: String,
}

/// Report returned by [`DesktopSupervisor::force_kill_execution_tree`] and
/// [`DesktopSupervisor::shutdown_and_reap`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KillTreeReport {
    pub reason: String,
    pub stop_gate_closed_first: bool,
    pub stop_confirmed_at_ms: u64,
    pub results: Vec<ProcessKillResult>,
}

/// Result of checking monotonic render heartbeat health.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderHealthStatus {
    /// Renderer heartbeat is within `render_hang_threshold`.
    Healthy { elapsed: Duration },
    /// A native modal dialog is open; render timeout is exempted (U08).
    ExemptNativeModal { elapsed: Duration },
    /// Renderer exceeded threshold without an active modal; new sends are suspended,
    /// execution tree is NOT killed.
    SuspendedHang { elapsed: Duration },
}

/// Result of checking monotonic supervisor lease health.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseStatus {
    /// Supervisor lease heartbeat is valid.
    Active {
        elapsed: Duration,
        remaining: Duration,
    },
    /// Supervisor lease expired; managed execution tree has been force-killed.
    Expired {
        elapsed: Duration,
        kill_report: KillTreeReport,
    },
}

/// Durable JSON schema written to `supervisor_state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedSupervisorState {
    schema_version: u32,
    clean_shutdown: bool,
    last_stop_reason: Option<String>,
    last_stop_at_ms: Option<u64>,
    last_recovery_confirmed_by: Option<String>,
    last_recovery_confirmed_at_ms: Option<u64>,
    managed_pids: Vec<ManagedProcess>,
    pending_writes: BTreeMap<String, PendingWriteIntent>,
}

impl Default for PersistedSupervisorState {
    fn default() -> Self {
        Self {
            schema_version: 1,
            clean_shutdown: true,
            last_stop_reason: None,
            last_stop_at_ms: None,
            last_recovery_confirmed_by: None,
            last_recovery_confirmed_at_ms: None,
            managed_pids: Vec::new(),
            pending_writes: BTreeMap::new(),
        }
    }
}

#[derive(Debug)]
struct SupervisorInner {
    mode: SupervisorMode,
    requires_recovery_confirmation: bool,
    native_modal_active: bool,
    last_render_heartbeat: Instant,
    last_lease_heartbeat: Instant,
    stop_confirmed_at_ms: Option<u64>,
    persisted: PersistedSupervisorState,
}

/// Handle returned by [`DesktopSupervisor::spawn_watchdog`] that stops the watchdog on drop.
#[derive(Debug)]
pub struct WatchdogHandle {
    stop_flag: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl WatchdogHandle {
    /// Signals the background watchdog thread to stop and joins it.
    pub fn stop(mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for WatchdogHandle {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Shared desktop supervisor controlling execution-tree teardown, hang/lease guards,
/// durable write-intent tracking, and safe reopen verification.
#[derive(Debug)]
pub struct DesktopSupervisor {
    config: SupervisorConfig,
    /// Atomic stop gate checked before any new admission; always closed BEFORE killing or flushing.
    stop_gate_closed: AtomicBool,
    /// Monotonic latch set once termination (`Stopped` or `LeaseExpired`) begins so recovery
    /// cannot re-open the stop gate concurrently with shutdown.
    shutdown_requested: AtomicBool,
    inner: Mutex<SupervisorInner>,
}

impl DesktopSupervisor {
    /// Opens a supervisor rooted at `<data_dir>/supervisor_state.json` with default thresholds.
    pub fn open(data_dir: impl Into<PathBuf>) -> Result<Self, DesktopError> {
        Self::open_with_config(SupervisorConfig::for_data_dir(data_dir))
    }

    /// Opens a supervisor with an explicit [`SupervisorConfig`].
    ///
    /// If `supervisor_state.json` exists with non-committed write intents or an unclean
    /// shutdown marker, the supervisor starts in [`SupervisorMode::AwaitingRecoveryConfirmation`]
    /// with the stop gate closed and does NOT mutate the file or auto-resume work.
    pub fn open_with_config(config: SupervisorConfig) -> Result<Self, DesktopError> {
        let now = Instant::now();
        let (persisted, file_existed) = load_persisted_state(&config.state_path)?;
        let has_unresolved = persisted
            .pending_writes
            .values()
            .any(|intent| intent.status != WriteIntentStatus::Committed);
        let requires_recovery = file_existed && (has_unresolved || !persisted.clean_shutdown);
        let mode = if requires_recovery {
            SupervisorMode::AwaitingRecoveryConfirmation
        } else {
            SupervisorMode::Active
        };
        Ok(Self {
            config,
            stop_gate_closed: AtomicBool::new(requires_recovery),
            shutdown_requested: AtomicBool::new(false),
            inner: Mutex::new(SupervisorInner {
                mode,
                requires_recovery_confirmation: requires_recovery,
                native_modal_active: false,
                last_render_heartbeat: now,
                last_lease_heartbeat: now,
                stop_confirmed_at_ms: persisted.last_stop_at_ms,
                persisted,
            }),
        })
    }

    /// Returns the active [`SupervisorConfig`].
    #[must_use]
    pub fn config(&self) -> &SupervisorConfig {
        &self.config
    }

    /// Returns the current [`SupervisorMode`].
    #[must_use]
    pub fn mode(&self) -> SupervisorMode {
        self.inner
            .lock()
            .map(|g| g.mode)
            .unwrap_or(SupervisorMode::Stopped)
    }

    /// Returns `true` when the stop gate is closed and no new execution may be admitted.
    #[must_use]
    pub fn is_stop_gate_closed(&self) -> bool {
        self.stop_gate_closed.load(Ordering::SeqCst)
    }

    /// Checks whether new execution work may be admitted.
    pub fn admit_execution(&self) -> Result<(), DesktopError> {
        if self.is_stop_gate_closed() {
            let reason = self
                .inner
                .lock()
                .ok()
                .and_then(|g| {
                    g.persisted
                        .last_stop_reason
                        .clone()
                        .or_else(|| Some(format!("{:?}", g.mode)))
                })
                .unwrap_or_else(|| "stop gate closed".to_string());
            return Err(DesktopError::InvalidRequest(format!(
                "execution admission denied: {reason}"
            )));
        }
        Ok(())
    }

    /// Registers a managed execution-tree root PID.
    ///
    /// Rejects `pid == 0`, the host's own PID, and any registration while the stop gate is closed.
    pub fn register_managed_pid(
        &self,
        pid: u32,
        label: impl Into<String>,
    ) -> Result<(), DesktopError> {
        if pid == 0 || pid == std::process::id() {
            return Err(DesktopError::InvalidRequest(format!(
                "refusing to register invalid or self pid {pid}"
            )));
        }
        self.admit_execution()?;
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| DesktopError::InvalidRequest("supervisor lock poisoned".to_string()))?;
        if self.is_stop_gate_closed() {
            return Err(DesktopError::InvalidRequest(
                "stop gate closed during pid registration".to_string(),
            ));
        }
        let mut next_persisted = inner.persisted.clone();
        let label = label.into();
        if let Some(existing) = next_persisted
            .managed_pids
            .iter_mut()
            .find(|p| p.pid == pid)
        {
            existing.label = label;
        } else {
            next_persisted.managed_pids.push(ManagedProcess {
                pid,
                label,
                registered_at_ms: now_epoch_ms(),
            });
        }
        next_persisted.clean_shutdown = false;
        persist_state_atomic(&self.config.state_path, &next_persisted)?;
        inner.persisted = next_persisted;
        Ok(())
    }

    /// Removes a managed PID after clean exit.
    pub fn unregister_managed_pid(&self, pid: u32) -> Result<(), DesktopError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| DesktopError::InvalidRequest("supervisor lock poisoned".to_string()))?;
        let mut next_persisted = inner.persisted.clone();
        next_persisted.managed_pids.retain(|p| p.pid != pid);
        persist_state_atomic(&self.config.state_path, &next_persisted)?;
        inner.persisted = next_persisted;
        Ok(())
    }

    /// Returns a snapshot of currently registered managed execution-tree PIDs.
    #[must_use]
    pub fn managed_pids(&self) -> Vec<ManagedProcess> {
        self.inner
            .lock()
            .map(|g| g.persisted.managed_pids.clone())
            .unwrap_or_default()
    }

    /// Closes the stop gate FIRST and then force-kills every registered managed process tree.
    ///
    /// Unrelated sibling or shared processes are never signaled. Persistence runs strictly
    /// after the stop gate is closed and tree termination is attempted so disk latency cannot
    /// block shutdown.
    pub fn force_kill_execution_tree(&self, reason: &str) -> KillTreeReport {
        self.terminate_execution_tree(reason, SupervisorMode::Stopped, false)
    }

    /// Graceful host-exit entrypoint shared by `soma-desktop` and `packaging/tauri`.
    ///
    /// Closes the stop gate FIRST, terminates any surviving managed execution tree PIDs,
    /// and records `clean_shutdown = true` while preserving unresolved write intents for
    /// reopen verification.
    pub fn shutdown_and_reap(&self, reason: &str) -> KillTreeReport {
        self.terminate_execution_tree(reason, SupervisorMode::Stopped, true)
    }

    fn terminate_execution_tree(
        &self,
        reason: &str,
        target_mode: SupervisorMode,
        mark_clean_shutdown: bool,
    ) -> KillTreeReport {
        // Step 1: Latch shutdown and close admission gate atomically BEFORE any OS kill or I/O.
        self.shutdown_requested.store(true, Ordering::SeqCst);
        self.stop_gate_closed.store(true, Ordering::SeqCst);
        let stop_confirmed_at_ms = now_epoch_ms();

        // Step 2: Snapshot managed PIDs and update in-memory state.
        let targets = match self.inner.lock() {
            Ok(mut inner) => {
                inner.mode = target_mode;
                inner.stop_confirmed_at_ms = Some(stop_confirmed_at_ms);
                inner.persisted.last_stop_reason = Some(reason.to_string());
                inner.persisted.last_stop_at_ms = Some(stop_confirmed_at_ms);
                if mark_clean_shutdown {
                    inner.persisted.clean_shutdown = true;
                }
                self.stop_gate_closed.store(true, Ordering::SeqCst);
                inner
                    .persisted
                    .managed_pids
                    .drain(..)
                    .filter(|p| p.pid != 0 && p.pid != std::process::id())
                    .collect()
            }
            Err(_) => Vec::new(),
        };

        // Step 3: Force-kill each registered tree (never touches unrelated processes).
        let results = targets
            .into_iter()
            .map(|proc_info| {
                let (ok, detail) = kill_process_tree(proc_info.pid);
                ProcessKillResult {
                    pid: proc_info.pid,
                    label: proc_info.label,
                    ok,
                    detail,
                }
            })
            .collect();

        // Step 4: Best-effort serialized durable persist of latest state AFTER tree kill.
        if let Ok(inner) = self.inner.lock() {
            let _ = persist_state_atomic(&self.config.state_path, &inner.persisted);
        }

        KillTreeReport {
            reason: reason.to_string(),
            stop_gate_closed_first: true,
            stop_confirmed_at_ms,
            results,
        }
    }

    /// Records a render-loop heartbeat using the current monotonic instant.
    pub fn record_render_heartbeat(&self) {
        self.record_render_heartbeat_at(Instant::now());
    }

    /// Records a render-loop heartbeat at the supplied monotonic instant (test helper).
    pub fn record_render_heartbeat_at(&self, now: Instant) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.last_render_heartbeat = now;
        }
    }

    /// Marks whether a native modal dialog is currently active.
    ///
    /// When active, render-hang detection is exempted (U08) to avoid false suspension or
    /// killing while the OS owns the modal loop. Closing the modal refreshes the heartbeat.
    pub fn set_native_modal_active(&self, active: bool) {
        self.set_native_modal_active_at(active, Instant::now());
    }

    /// Updates native-modal status at the supplied monotonic instant (test helper).
    pub fn set_native_modal_active_at(&self, active: bool, now: Instant) {
        if let Ok(mut inner) = self.inner.lock() {
            let was_active = inner.native_modal_active;
            inner.native_modal_active = active;
            if active || was_active {
                inner.last_render_heartbeat = now;
            }
        }
    }

    /// Evaluates render responsiveness using the current monotonic instant.
    pub fn check_render_health(&self) -> RenderHealthStatus {
        self.check_render_health_at(Instant::now())
    }

    /// Evaluates render responsiveness at the supplied monotonic instant.
    ///
    /// On hang without an active native modal, closes the stop gate and transitions to
    /// [`SupervisorMode::SuspendedRenderHang`] WITHOUT killing the execution tree (§11.2).
    pub fn check_render_health_at(&self, now: Instant) -> RenderHealthStatus {
        let mut inner = match self.inner.lock() {
            Ok(g) => g,
            Err(_) => {
                return RenderHealthStatus::SuspendedHang {
                    elapsed: self.config.render_hang_threshold,
                };
            }
        };
        let elapsed = now.saturating_duration_since(inner.last_render_heartbeat);
        if inner.native_modal_active {
            return RenderHealthStatus::ExemptNativeModal { elapsed };
        }
        if elapsed >= self.config.render_hang_threshold {
            self.stop_gate_closed.store(true, Ordering::SeqCst);
            if matches!(
                inner.mode,
                SupervisorMode::Active | SupervisorMode::SuspendedRenderHang
            ) {
                inner.mode = SupervisorMode::SuspendedRenderHang;
                inner.persisted.last_stop_reason = Some(format!(
                    "render hang suspected after {}ms",
                    elapsed.as_millis()
                ));
                inner.stop_confirmed_at_ms = Some(now_epoch_ms());
            }
            return RenderHealthStatus::SuspendedHang { elapsed };
        }
        RenderHealthStatus::Healthy { elapsed }
    }

    /// Resumes from [`SupervisorMode::SuspendedRenderHang`] only when the user is not paused,
    /// recovery confirmation is not pending, and the supervisor lease is still active.
    pub fn resume_from_render_hang(&self, user_paused: bool) -> Result<(), DesktopError> {
        if user_paused {
            return Err(DesktopError::InvalidRequest(
                "cannot auto-resume while user pause is active".to_string(),
            ));
        }
        let now = Instant::now();
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| DesktopError::InvalidRequest("supervisor lock poisoned".to_string()))?;
        if self.shutdown_requested.load(Ordering::SeqCst) {
            return Err(DesktopError::InvalidRequest(
                "cannot resume: supervisor shutdown or lease expiry in progress".to_string(),
            ));
        }
        if inner.requires_recovery_confirmation {
            return Err(DesktopError::InvalidRequest(
                "recovery confirmation required before resuming".to_string(),
            ));
        }
        if inner.mode != SupervisorMode::SuspendedRenderHang {
            return Err(DesktopError::InvalidRequest(format!(
                "supervisor is in {:?}, not SuspendedRenderHang",
                inner.mode
            )));
        }
        let lease_elapsed = now.saturating_duration_since(inner.last_lease_heartbeat);
        if lease_elapsed >= self.config.lease_timeout {
            return Err(DesktopError::InvalidRequest(
                "cannot resume: supervisor lease expired".to_string(),
            ));
        }
        inner.last_render_heartbeat = now;
        inner.mode = SupervisorMode::Active;
        inner.persisted.last_stop_reason = None;
        self.stop_gate_closed.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Records a supervisor lease heartbeat using the current monotonic instant.
    pub fn record_lease_heartbeat(&self) {
        self.record_lease_heartbeat_at(Instant::now());
    }

    /// Records a supervisor lease heartbeat at the supplied monotonic instant (test helper).
    pub fn record_lease_heartbeat_at(&self, now: Instant) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.last_lease_heartbeat = now;
        }
    }

    /// Checks supervisor lease liveness using the current monotonic instant.
    pub fn check_lease(&self) -> LeaseStatus {
        self.check_lease_at(Instant::now())
    }

    /// Checks supervisor lease liveness at the supplied monotonic instant.
    ///
    /// When expired, immediately closes the stop gate and force-kills the managed execution tree.
    pub fn check_lease_at(&self, now: Instant) -> LeaseStatus {
        let elapsed = match self.inner.lock() {
            Ok(g) => now.saturating_duration_since(g.last_lease_heartbeat),
            Err(_) => self.config.lease_timeout,
        };
        if elapsed >= self.config.lease_timeout {
            let kill_report = self.terminate_execution_tree(
                &format!(
                    "supervisor lease expired after {}ms (timeout {}ms)",
                    elapsed.as_millis(),
                    self.config.lease_timeout.as_millis()
                ),
                SupervisorMode::LeaseExpired,
                false,
            );
            return LeaseStatus::Expired {
                elapsed,
                kill_report,
            };
        }
        LeaseStatus::Active {
            elapsed,
            remaining: self.config.lease_timeout.saturating_sub(elapsed),
        }
    }

    /// Spawns a lightweight background thread polling lease and render health at `poll_interval`.
    pub fn spawn_watchdog(self: &Arc<Self>, poll_interval: Duration) -> WatchdogHandle {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let sup = Arc::clone(self);
        let step = poll_interval.max(Duration::from_millis(5));
        let join = std::thread::spawn(move || {
            while !stop_clone.load(Ordering::SeqCst) {
                let _ = sup.check_render_health();
                if matches!(sup.check_lease(), LeaseStatus::Expired { .. }) {
                    break;
                }
                std::thread::sleep(step);
            }
        });
        WatchdogHandle {
            stop_flag,
            join: Some(join),
        }
    }

    /// Atomically persists a pending write intent in `PreWrite` state before touching `target_path`.
    pub fn record_pre_write_intent(
        &self,
        intent_id: impl Into<String>,
        task_id: impl Into<String>,
        target_path: impl Into<PathBuf>,
        pre_sha256: Option<String>,
        post_sha256: Option<String>,
    ) -> Result<PendingWriteIntent, DesktopError> {
        self.admit_execution()?;
        let intent = PendingWriteIntent {
            intent_id: intent_id.into(),
            task_id: task_id.into(),
            target_path: target_path.into(),
            pre_sha256,
            post_sha256,
            status: WriteIntentStatus::PreWrite,
            updated_at_ms: now_epoch_ms(),
        };
        if intent.intent_id.trim().is_empty() || intent.task_id.trim().is_empty() {
            return Err(DesktopError::InvalidRequest(
                "intent_id and task_id must be non-empty".to_string(),
            ));
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| DesktopError::InvalidRequest("supervisor lock poisoned".to_string()))?;
        if self.is_stop_gate_closed() {
            return Err(DesktopError::InvalidRequest(
                "stop gate closed during write intent registration".to_string(),
            ));
        }
        let mut next_persisted = inner.persisted.clone();
        next_persisted
            .pending_writes
            .insert(intent.intent_id.clone(), intent.clone());
        next_persisted.clean_shutdown = false;
        persist_state_atomic(&self.config.state_path, &next_persisted)?;
        inner.persisted = next_persisted;
        Ok(intent)
    }

    /// Atomically advances an intent to [`WriteIntentStatus::PostWritePendingReceipt`].
    pub fn mark_write_post_pending_receipt(
        &self,
        intent_id: &str,
    ) -> Result<PendingWriteIntent, DesktopError> {
        self.transition_intent_status(intent_id, WriteIntentStatus::PostWritePendingReceipt)
    }

    /// Atomically marks an intent as [`WriteIntentStatus::Committed`] after receipt confirmation.
    pub fn mark_write_committed(
        &self,
        intent_id: &str,
    ) -> Result<PendingWriteIntent, DesktopError> {
        self.transition_intent_status(intent_id, WriteIntentStatus::Committed)
    }

    fn transition_intent_status(
        &self,
        intent_id: &str,
        next: WriteIntentStatus,
    ) -> Result<PendingWriteIntent, DesktopError> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| DesktopError::InvalidRequest("supervisor lock poisoned".to_string()))?;
        let mut next_persisted = inner.persisted.clone();
        let entry = next_persisted
            .pending_writes
            .get_mut(intent_id)
            .ok_or_else(|| {
                DesktopError::InvalidRequest(format!("unknown write intent '{intent_id}'"))
            })?;
        entry.status = next;
        entry.updated_at_ms = now_epoch_ms();
        let updated = entry.clone();
        persist_state_atomic(&self.config.state_path, &next_persisted)?;
        inner.persisted = next_persisted;
        Ok(updated)
    }

    /// Read-only reopen verification protocol (§11.3).
    ///
    /// Loads `supervisor_state.json` from disk, computes the actual SHA-256 of each recorded
    /// target file, and classifies every write intent without auto-resuming, auto-consuming,
    /// or overwriting any file. If unresolved intents or an unclean shutdown exist, the stop
    /// gate remains closed until [`Self::confirm_recovery`] is explicitly called.
    pub fn inspect_reopen_state(&self) -> Result<ReopenReport, DesktopError> {
        let (persisted, file_existed) = load_persisted_state(&self.config.state_path)?;
        let findings = classify_all_intents(&persisted.pending_writes);
        let has_unresolved = persisted
            .pending_writes
            .values()
            .any(|i| i.status != WriteIntentStatus::Committed);
        let has_conflicts = findings
            .iter()
            .any(|f| f.classification == ReopenWriteClassification::ExternalConflict);
        let requires_confirmation =
            file_existed && (has_unresolved || has_conflicts || !persisted.clean_shutdown);

        if requires_confirmation {
            self.stop_gate_closed.store(true, Ordering::SeqCst);
            if let Ok(mut inner) = self.inner.lock()
                && !self.shutdown_requested.load(Ordering::SeqCst)
                && !matches!(
                    inner.mode,
                    SupervisorMode::Stopped | SupervisorMode::LeaseExpired
                )
            {
                inner.requires_recovery_confirmation = true;
                inner.mode = SupervisorMode::AwaitingRecoveryConfirmation;
                inner.persisted = persisted.clone();
            }
        }

        Ok(ReopenReport {
            state_path: self.config.state_path.clone(),
            requires_confirmation,
            stop_gate_closed: self.is_stop_gate_closed(),
            clean_shutdown_recorded: persisted.clean_shutdown,
            last_stop_reason: persisted.last_stop_reason,
            has_conflicts,
            auto_resumed: false,
            findings,
        })
    }

    /// Explicitly confirms recovery after user inspection, allowing new execution to be admitted.
    ///
    /// `ExternalConflict` items are NEVER overwritten or cleared; they are returned in
    /// `quarantined_conflicts` for manual handling.
    pub fn confirm_recovery(&self, confirmed_by: &str) -> Result<RecoveryOutcome, DesktopError> {
        let who = confirmed_by.trim();
        if who.is_empty() {
            return Err(DesktopError::InvalidRequest(
                "confirmed_by must be non-empty".to_string(),
            ));
        }

        let mut inner = self
            .inner
            .lock()
            .map_err(|_| DesktopError::InvalidRequest("supervisor lock poisoned".to_string()))?;
        if self.shutdown_requested.load(Ordering::SeqCst)
            || inner.mode != SupervisorMode::AwaitingRecoveryConfirmation
        {
            return Err(DesktopError::InvalidRequest(format!(
                "cannot confirm recovery while supervisor is in {:?}",
                inner.mode
            )));
        }

        let (persisted, _) = load_persisted_state(&self.config.state_path)?;
        let findings = classify_all_intents(&persisted.pending_writes);

        let mut quarantined_conflicts = Vec::new();
        let mut needs_receipt_intents = Vec::new();
        let mut pre_write_not_applied_intents = Vec::new();
        for f in &findings {
            match f.classification {
                ReopenWriteClassification::ExternalConflict => {
                    quarantined_conflicts.push(f.intent_id.clone());
                }
                ReopenWriteClassification::PostWriteNeedsReceipt => {
                    needs_receipt_intents.push(f.intent_id.clone());
                }
                ReopenWriteClassification::PreWriteNotApplied => {
                    pre_write_not_applied_intents.push(f.intent_id.clone());
                }
                ReopenWriteClassification::AlreadyCommitted => {}
            }
        }

        let confirmed_at_ms = now_epoch_ms();
        let now = Instant::now();
        let mut next_persisted = persisted;
        next_persisted.last_recovery_confirmed_by = Some(who.to_string());
        next_persisted.last_recovery_confirmed_at_ms = Some(confirmed_at_ms);
        next_persisted.last_stop_reason = None;
        next_persisted.clean_shutdown = false;

        persist_state_atomic(&self.config.state_path, &next_persisted)?;

        if self.shutdown_requested.load(Ordering::SeqCst) {
            return Err(DesktopError::InvalidRequest(
                "cannot re-open stop gate: shutdown or lease expiry occurred during recovery"
                    .to_string(),
            ));
        }

        inner.persisted = next_persisted;
        inner.requires_recovery_confirmation = false;
        inner.last_render_heartbeat = now;
        inner.last_lease_heartbeat = now;
        inner.mode = SupervisorMode::Active;
        self.stop_gate_closed.store(false, Ordering::SeqCst);

        Ok(RecoveryOutcome {
            confirmed_by: who.to_string(),
            confirmed_at_ms,
            admission_open: !self.is_stop_gate_closed(),
            quarantined_conflicts,
            needs_receipt_intents,
            pre_write_not_applied_intents,
        })
    }
}

/// Computes the lowercase SHA-256 hex digest of raw bytes using `axon_protocol::sha256_hex`.
#[must_use]
pub fn compute_bytes_sha256(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

/// Reads a file from disk and returns its SHA-256 hex digest (`Ok(None)` if not found).
pub fn compute_file_sha256(path: &Path) -> Result<Option<String>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(sha256_hex(&bytes))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("failed to read '{}': {err}", path.display())),
    }
}

fn classify_all_intents(intents: &BTreeMap<String, PendingWriteIntent>) -> Vec<ReopenWriteFinding> {
    intents.values().map(classify_single_intent).collect()
}

fn classify_single_intent(intent: &PendingWriteIntent) -> ReopenWriteFinding {
    let actual = match compute_file_sha256(&intent.target_path) {
        Ok(sha) => sha,
        Err(err) => {
            return ReopenWriteFinding {
                intent_id: intent.intent_id.clone(),
                task_id: intent.task_id.clone(),
                target_path: intent.target_path.clone(),
                recorded_status: intent.status,
                pre_sha256: intent.pre_sha256.clone(),
                post_sha256: intent.post_sha256.clone(),
                actual_sha256: None,
                classification: ReopenWriteClassification::ExternalConflict,
                safe_to_reapply: false,
                reason: err,
            };
        }
    };

    let matches_pre = actual == intent.pre_sha256;
    let matches_post = actual == intent.post_sha256;

    let (classification, safe_to_reapply, reason) = match (intent.status, matches_pre, matches_post)
    {
        (WriteIntentStatus::Committed, _, true) => (
            ReopenWriteClassification::AlreadyCommitted,
            false,
            "on-disk SHA-256 matches committed post_sha256".to_string(),
        ),
        (WriteIntentStatus::Committed, _, false) => (
            ReopenWriteClassification::ExternalConflict,
            false,
            "committed write no longer matches post_sha256 on disk".to_string(),
        ),
        (WriteIntentStatus::PostWritePendingReceipt, _, true) => (
            ReopenWriteClassification::PostWriteNeedsReceipt,
            false,
            "write already landed on disk; record receipt instead of re-applying".to_string(),
        ),
        (WriteIntentStatus::PreWrite, false, true) => (
            ReopenWriteClassification::PostWriteNeedsReceipt,
            false,
            "interrupted after disk write before status flip; record receipt instead of re-applying"
                .to_string(),
        ),
        (WriteIntentStatus::PreWrite, true, _) => (
            ReopenWriteClassification::PreWriteNotApplied,
            true,
            "on-disk SHA-256 still matches pre_sha256; write was not applied".to_string(),
        ),
        (WriteIntentStatus::PostWritePendingReceipt, true, false) => (
            ReopenWriteClassification::PreWriteNotApplied,
            true,
            "on-disk SHA-256 still matches pre_sha256 despite pending receipt status".to_string(),
        ),
        (_, false, false) => (
            ReopenWriteClassification::ExternalConflict,
            false,
            "on-disk SHA-256 matches neither pre_sha256 nor post_sha256".to_string(),
        ),
    };

    ReopenWriteFinding {
        intent_id: intent.intent_id.clone(),
        task_id: intent.task_id.clone(),
        target_path: intent.target_path.clone(),
        recorded_status: intent.status,
        pre_sha256: intent.pre_sha256.clone(),
        post_sha256: intent.post_sha256.clone(),
        actual_sha256: actual,
        classification,
        safe_to_reapply,
        reason,
    }
}

fn load_persisted_state(path: &Path) -> Result<(PersistedSupervisorState, bool), DesktopError> {
    match fs::read(path) {
        Ok(bytes) => {
            let state: PersistedSupervisorState =
                serde_json::from_slice(&bytes).map_err(|err| {
                    DesktopError::Io(format!(
                        "failed to parse supervisor state '{}': {err}",
                        path.display()
                    ))
                })?;
            Ok((state, true))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Ok((PersistedSupervisorState::default(), false))
        }
        Err(err) => Err(DesktopError::Io(format!(
            "failed to read supervisor state '{}': {err}",
            path.display()
        ))),
    }
}

fn persist_state_atomic(path: &Path, state: &PersistedSupervisorState) -> Result<(), DesktopError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|err| {
        DesktopError::Io(format!(
            "failed to create supervisor state dir '{}': {err}",
            parent.display()
        ))
    })?;
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|err| DesktopError::Io(format!("failed to serialize supervisor state: {err}")))?;
    let seq = TMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("supervisor_state.json"),
        std::process::id(),
        seq
    );
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(DesktopError::Io(format!(
            "failed to atomically write supervisor state '{}': {err}",
            path.display()
        )));
    }
    Ok(())
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(windows)]
fn kill_process_tree(pid: u32) -> (bool, String) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    match Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let combined = match (stdout.is_empty(), stderr.is_empty()) {
                (true, true) => format!("exit {}", out.status),
                (false, true) => stdout,
                (true, false) => stderr,
                (false, false) => format!("{stdout}; {stderr}"),
            };
            (out.status.success(), combined)
        }
        Err(err) => (false, format!("failed to invoke taskkill: {err}")),
    }
}

#[cfg(unix)]
fn collect_unix_descendants(pid: u32, out: &mut Vec<u32>) {
    if let Ok(output) = Command::new("pgrep")
        .args(["-P", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            if let Ok(child) = line.trim().parse::<u32>()
                && child != 0
                && child != std::process::id()
                && !out.contains(&child)
            {
                collect_unix_descendants(child, out);
                out.push(child);
            }
        }
    }
}

#[cfg(unix)]
fn unix_pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(unix)]
fn kill_process_tree(pid: u32) -> (bool, String) {
    let mut pids = Vec::new();
    collect_unix_descendants(pid, &mut pids);
    pids.push(pid);

    for target in &pids {
        let _ = Command::new("kill")
            .args(["-TERM", &target.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    std::thread::sleep(Duration::from_millis(80));
    let mut remaining = Vec::new();
    for target in &pids {
        if unix_pid_alive(*target) {
            let _ = Command::new("kill")
                .args(["-KILL", &target.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if unix_pid_alive(*target) {
                remaining.push(*target);
            }
        }
    }
    if remaining.is_empty() {
        (true, format!("terminated {} pid(s)", pids.len()))
    } else {
        (false, format!("survivors after SIGKILL: {remaining:?}"))
    }
}

#[cfg(not(any(windows, unix)))]
fn kill_process_tree(pid: u32) -> (bool, String) {
    (
        false,
        format!("tree kill unsupported on this platform for pid {pid}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    fn write_unclean_state(dir: &Path) -> PathBuf {
        let state_path = dir.join(SUPERVISOR_STATE_FILE);
        let state = PersistedSupervisorState {
            clean_shutdown: false,
            last_stop_reason: Some("prior crash".to_string()),
            ..PersistedSupervisorState::default()
        };
        persist_state_atomic(&state_path, &state).expect("seed unclean state");
        state_path
    }

    #[test]
    fn confirm_recovery_refuses_to_reopen_after_stop_or_lease_expiry() {
        let dir_stop = tempfile::tempdir().expect("tempdir");
        let state_stop = write_unclean_state(dir_stop.path());
        let sup_stop = DesktopSupervisor::open(dir_stop.path()).expect("open");
        assert_eq!(
            sup_stop.mode(),
            SupervisorMode::AwaitingRecoveryConfirmation
        );
        let _ = sup_stop.force_kill_execution_tree("stop during recovery");
        assert_eq!(sup_stop.mode(), SupervisorMode::Stopped);
        assert!(sup_stop.confirm_recovery("user").is_err());
        assert!(sup_stop.is_stop_gate_closed());
        assert_eq!(sup_stop.mode(), SupervisorMode::Stopped);
        let (disk, _) = load_persisted_state(&state_stop).expect("load state");
        assert_eq!(
            disk.last_stop_reason.as_deref(),
            Some("stop during recovery")
        );

        let dir_lease = tempfile::tempdir().expect("tempdir");
        let state_lease = write_unclean_state(dir_lease.path());
        let sup_lease = DesktopSupervisor::open(dir_lease.path()).expect("open");
        let expired_at = Instant::now() + DEFAULT_LEASE_TIMEOUT + Duration::from_secs(1);
        assert!(matches!(
            sup_lease.check_lease_at(expired_at),
            LeaseStatus::Expired { .. }
        ));
        assert_eq!(sup_lease.mode(), SupervisorMode::LeaseExpired);
        assert!(sup_lease.confirm_recovery("user").is_err());
        assert!(sup_lease.is_stop_gate_closed());
        assert_eq!(sup_lease.mode(), SupervisorMode::LeaseExpired);
        let (disk_lease, _) = load_persisted_state(&state_lease).expect("load lease state");
        assert!(
            disk_lease
                .last_stop_reason
                .as_deref()
                .is_some_and(|r| r.contains("lease expired"))
        );

        let dir_active = tempfile::tempdir().expect("tempdir");
        let sup_active = DesktopSupervisor::open(dir_active.path()).expect("open active");
        assert_eq!(sup_active.mode(), SupervisorMode::Active);
        assert!(sup_active.confirm_recovery("user").is_err());
    }

    #[test]
    fn confirm_recovery_refuses_when_shutdown_latch_is_already_set() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = write_unclean_state(dir.path());
        let sup = DesktopSupervisor::open(dir.path()).expect("open");
        assert_eq!(sup.mode(), SupervisorMode::AwaitingRecoveryConfirmation);
        // Simulate Step 1 of terminate_execution_tree before it acquires `inner`.
        sup.shutdown_requested.store(true, Ordering::SeqCst);
        sup.stop_gate_closed.store(true, Ordering::SeqCst);

        assert!(sup.confirm_recovery("user").is_err());
        assert!(sup.is_stop_gate_closed());
        assert_eq!(sup.mode(), SupervisorMode::AwaitingRecoveryConfirmation);
        let (disk, _) = load_persisted_state(&state_path).expect("load disk");
        assert_eq!(disk.last_stop_reason.as_deref(), Some("prior crash"));
        assert!(disk.last_recovery_confirmed_by.is_none());
    }

    #[test]
    fn inspect_reopen_state_does_not_overwrite_terminal_stopped_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _state_path = write_unclean_state(dir.path());
        let sup = DesktopSupervisor::open(dir.path()).expect("open");
        let _ = sup.force_kill_execution_tree("hard stop");
        let _report = sup.inspect_reopen_state().expect("inspect");
        assert_eq!(sup.mode(), SupervisorMode::Stopped);
        assert!(sup.is_stop_gate_closed());
        assert!(sup.confirm_recovery("user").is_err());
        assert!(sup.is_stop_gate_closed());
    }

    #[test]
    fn concurrent_confirm_recovery_and_stop_never_reopens_gate_or_loses_stop_state() {
        for round in 0..20 {
            let dir = tempfile::tempdir().expect("tempdir");
            let state_path = write_unclean_state(dir.path());
            let sup = Arc::new(DesktopSupervisor::open(dir.path()).expect("open"));
            let barrier = Arc::new(Barrier::new(2));

            let sup_confirm = Arc::clone(&sup);
            let bar_confirm = Arc::clone(&barrier);
            let t_confirm = std::thread::spawn(move || {
                bar_confirm.wait();
                let _ = sup_confirm.confirm_recovery("local-user");
            });

            let sup_stop = Arc::clone(&sup);
            let bar_stop = Arc::clone(&barrier);
            let t_stop = std::thread::spawn(move || {
                bar_stop.wait();
                let _ = sup_stop.force_kill_execution_tree("concurrent stop");
            });

            t_confirm.join().expect("confirm thread");
            t_stop.join().expect("stop thread");

            assert!(sup.is_stop_gate_closed(), "round={round} gate re-opened");
            assert_eq!(sup.mode(), SupervisorMode::Stopped, "round={round}");
            assert!(sup.admit_execution().is_err(), "round={round}");
            let (disk, _) = load_persisted_state(&state_path).expect("load state");
            assert_eq!(
                disk.last_stop_reason.as_deref(),
                Some("concurrent stop"),
                "round={round} stale snapshot overwrote stop reason"
            );
        }
    }

    #[test]
    fn concurrent_intent_transitions_and_shutdown_persist_final_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_path = dir.path().join(SUPERVISOR_STATE_FILE);
        let sup = Arc::new(DesktopSupervisor::open(dir.path()).expect("open"));
        let target = dir.path().join("target.txt");
        fs::write(&target, b"after").expect("write target");
        let post_sha = Some(compute_bytes_sha256(b"after"));
        for i in 0..8 {
            sup.record_pre_write_intent(
                format!("intent-{i}"),
                format!("task-{i}"),
                &target,
                None,
                post_sha.clone(),
            )
            .expect("record intent");
        }

        let barrier = Arc::new(Barrier::new(3));
        let sup_tx = Arc::clone(&sup);
        let bar_tx = Arc::clone(&barrier);
        let t_tx = std::thread::spawn(move || {
            bar_tx.wait();
            for i in 0..8 {
                let id = format!("intent-{i}");
                let _ = sup_tx.mark_write_post_pending_receipt(&id);
                let _ = sup_tx.mark_write_committed(&id);
            }
        });

        let sup_unreg = Arc::clone(&sup);
        let bar_unreg = Arc::clone(&barrier);
        let t_unreg = std::thread::spawn(move || {
            bar_unreg.wait();
            for pid in 1000..1008 {
                let _ = sup_unreg.unregister_managed_pid(pid);
            }
        });

        barrier.wait();
        let _ = sup.shutdown_and_reap("final shutdown");
        t_tx.join().expect("tx thread");
        t_unreg.join().expect("unreg thread");

        let (disk, _) = load_persisted_state(&state_path).expect("load final state");
        let mem = sup.inner.lock().expect("lock").persisted.clone();
        assert_eq!(disk, mem);
        assert!(disk.clean_shutdown);
        assert_eq!(disk.last_stop_reason.as_deref(), Some("final shutdown"));
        assert!(disk.managed_pids.is_empty());
        assert!(sup.is_stop_gate_closed());
    }
}
