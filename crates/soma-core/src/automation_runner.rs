//! Background automation runner for due schedules and active goal loops.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axon_gateway::CancelToken;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::goal_loop::{GoalLoopRecord, GoalStatus};
use crate::scheduler::ScheduleRecord;
use crate::{
    AttemptStatus, AutomationLifecycleStore, CreateSessionRequest, CreateTaskRequest,
    FinishAttemptRequest, GatewayError, PermissionMode, RecordVerificationRequest,
    RuntimeLifecycleState, RuntimeOwner, SessionBridge, ShutdownKind, SomaError,
    StartAttemptRequest, StepDispatchDecision, StopOutcome, SubmitTurnRequest, TaskKind, TaskState,
    TransitionTaskRequest, TurnOutcome, VerificationVerdict, redact_diagnostics_text,
};

const MIN_TICK_INTERVAL_MS: u64 = 25;
const MAX_SUMMARY_CHARS: usize = 200;
const DRAIN_TIMEOUT_SECS: u64 = 5;

type PreSubmitBarrier = (Arc<Notify>, Arc<Notify>);

fn default_synoe_open() -> bool {
    true
}

/// Status snapshot returned by `GET /v1/automation/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationRunnerStatus {
    pub running: bool,
    pub tick_interval_ms: u64,
    pub total_ticks: u64,
    pub schedules_executed: u64,
    pub goal_iterations_executed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tick_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub lifecycle_state: RuntimeLifecycleState,
    #[serde(default)]
    pub last_shutdown_kind: ShutdownKind,
    #[serde(default)]
    pub requires_user_resume: bool,
    #[serde(default)]
    pub recovered_from_crash: bool,
    #[serde(default)]
    pub active_loop_count: u64,
    #[serde(default = "default_synoe_open")]
    pub synoe_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<RuntimeOwner>,
    #[serde(default)]
    pub stop_count: u64,
}

impl Default for AutomationRunnerStatus {
    fn default() -> Self {
        Self {
            running: false,
            tick_interval_ms: 0,
            total_ticks: 0,
            schedules_executed: 0,
            goal_iterations_executed: 0,
            last_tick_ms: None,
            last_error: None,
            lifecycle_state: RuntimeLifecycleState::default(),
            last_shutdown_kind: ShutdownKind::default(),
            requires_user_resume: false,
            recovered_from_crash: false,
            active_loop_count: 0,
            synoe_open: true,
            owner: None,
            stop_count: 0,
        }
    }
}

#[derive(Debug)]
struct DispatchGateState {
    accepting: bool,
    generation: u64,
    cancel: CancelToken,
}

impl Default for DispatchGateState {
    fn default() -> Self {
        Self {
            accepting: true,
            generation: 0,
            cancel: CancelToken::new(),
        }
    }
}

struct LoopGuard {
    active_loops: Arc<AtomicU64>,
    status: Arc<RwLock<AutomationRunnerStatus>>,
}

impl LoopGuard {
    fn acquire(active_loops: Arc<AtomicU64>, status: Arc<RwLock<AutomationRunnerStatus>>) -> Self {
        active_loops.fetch_add(1, Ordering::SeqCst);
        status.write().active_loop_count = active_loops.load(Ordering::SeqCst);
        Self {
            active_loops,
            status,
        }
    }
}

impl Drop for LoopGuard {
    fn drop(&mut self) {
        self.active_loops.fetch_sub(1, Ordering::SeqCst);
        self.status.write().active_loop_count = self.active_loops.load(Ordering::SeqCst);
    }
}

struct DispatchGuard {
    in_flight_dispatches: Arc<AtomicU64>,
    in_flight_sessions: Arc<Mutex<HashSet<String>>>,
    drain_notify: Arc<Notify>,
    session_id: String,
}

impl DispatchGuard {
    fn acquire(
        in_flight_dispatches: Arc<AtomicU64>,
        in_flight_sessions: Arc<Mutex<HashSet<String>>>,
        drain_notify: Arc<Notify>,
        session_id: String,
    ) -> Self {
        in_flight_dispatches.fetch_add(1, Ordering::SeqCst);
        in_flight_sessions.lock().insert(session_id.clone());
        Self {
            in_flight_dispatches,
            in_flight_sessions,
            drain_notify,
            session_id,
        }
    }
}

impl Drop for DispatchGuard {
    fn drop(&mut self) {
        self.in_flight_sessions.lock().remove(&self.session_id);
        self.in_flight_dispatches.fetch_sub(1, Ordering::SeqCst);
        self.drain_notify.notify_waiters();
    }
}

struct InFlightGoalGuard {
    in_flight: Arc<Mutex<HashSet<String>>>,
    goal_id: String,
}

impl Drop for InFlightGoalGuard {
    fn drop(&mut self) {
        self.in_flight.lock().remove(&self.goal_id);
    }
}

#[derive(Clone)]
struct TickContext {
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    dispatch_gate: Arc<RwLock<DispatchGateState>>,
    in_flight_dispatches: Arc<AtomicU64>,
    drain_notify: Arc<Notify>,
    in_flight_sessions: Arc<Mutex<HashSet<String>>>,
    owner: Arc<RwLock<RuntimeOwner>>,
    synoe_open: Arc<AtomicBool>,
    status: Arc<RwLock<AutomationRunnerStatus>>,
    in_flight_goals: Arc<Mutex<HashSet<String>>>,
    pre_submit_barrier: Arc<Mutex<Option<PreSubmitBarrier>>>,
}

/// Real Tokio background runner executing due schedules and active goal loops.
#[derive(Debug)]
pub struct AutomationRunner {
    lifecycle_lock: Mutex<()>,
    task: Mutex<Option<JoinHandle<()>>>,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    dispatch_gate: Arc<RwLock<DispatchGateState>>,
    active_loops: Arc<AtomicU64>,
    in_flight_dispatches: Arc<AtomicU64>,
    drain_notify: Arc<Notify>,
    in_flight_sessions: Arc<Mutex<HashSet<String>>>,
    active_bridge: Mutex<Option<Weak<SessionBridge>>>,
    owner: Arc<RwLock<RuntimeOwner>>,
    synoe_open: Arc<AtomicBool>,
    lifecycle_store: Option<Arc<AutomationLifecycleStore>>,
    status: Arc<RwLock<AutomationRunnerStatus>>,
    in_flight_goals: Arc<Mutex<HashSet<String>>>,
    pre_submit_barrier: Arc<Mutex<Option<PreSubmitBarrier>>>,
}

impl Default for AutomationRunner {
    fn default() -> Self {
        Self {
            lifecycle_lock: Mutex::new(()),
            task: Mutex::new(None),
            running: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            dispatch_gate: Arc::new(RwLock::new(DispatchGateState::default())),
            active_loops: Arc::new(AtomicU64::new(0)),
            in_flight_dispatches: Arc::new(AtomicU64::new(0)),
            drain_notify: Arc::new(Notify::new()),
            in_flight_sessions: Arc::new(Mutex::new(HashSet::new())),
            active_bridge: Mutex::new(None),
            owner: Arc::new(RwLock::new(RuntimeOwner::for_bridge(None, Path::new(".")))),
            synoe_open: Arc::new(AtomicBool::new(true)),
            lifecycle_store: None,
            status: Arc::new(RwLock::new(AutomationRunnerStatus::default())),
            in_flight_goals: Arc::new(Mutex::new(HashSet::new())),
            pre_submit_barrier: Arc::new(Mutex::new(None)),
        }
    }
}

impl AutomationRunner {
    /// Creates an idle in-memory automation runner.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens an automation runner backed by persistent lifecycle state in `data_dir`.
    pub fn open(data_dir: PathBuf, default_owner: RuntimeOwner) -> Result<Self, SomaError> {
        let store = AutomationLifecycleStore::open(data_dir, default_owner.clone())?;
        let snap = store.record();
        let effective_owner = snap.owner.clone().unwrap_or(default_owner);
        let awaiting_recovery = snap.state == RuntimeLifecycleState::AwaitingRecovery;

        let st = AutomationRunnerStatus {
            running: false,
            lifecycle_state: snap.state,
            last_shutdown_kind: snap.last_shutdown_kind,
            requires_user_resume: snap.requires_user_resume,
            recovered_from_crash: snap.recovered_from_crash,
            owner: Some(effective_owner.clone()),
            stop_count: snap.stop_count,
            ..AutomationRunnerStatus::default()
        };

        let gate = DispatchGateState {
            accepting: !awaiting_recovery,
            generation: 0,
            cancel: CancelToken::new(),
        };

        Ok(Self {
            lifecycle_lock: Mutex::new(()),
            task: Mutex::new(None),
            running: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            dispatch_gate: Arc::new(RwLock::new(gate)),
            active_loops: Arc::new(AtomicU64::new(0)),
            in_flight_dispatches: Arc::new(AtomicU64::new(0)),
            drain_notify: Arc::new(Notify::new()),
            in_flight_sessions: Arc::new(Mutex::new(HashSet::new())),
            active_bridge: Mutex::new(None),
            owner: Arc::new(RwLock::new(effective_owner)),
            synoe_open: Arc::new(AtomicBool::new(true)),
            lifecycle_store: Some(Arc::new(store)),
            status: Arc::new(RwLock::new(st)),
            in_flight_goals: Arc::new(Mutex::new(HashSet::new())),
            pre_submit_barrier: Arc::new(Mutex::new(None)),
        })
    }

    /// Test hook installing a barrier right before dispatch gate checks and turn submission.
    #[doc(hidden)]
    pub fn set_pre_submit_barrier(&self, barrier: Option<(Arc<Notify>, Arc<Notify>)>) {
        *self.pre_submit_barrier.lock() = barrier;
    }

    /// Returns whether the background runner loop is currently active.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Returns the current runner status snapshot.
    #[must_use]
    pub fn status(&self) -> AutomationRunnerStatus {
        self.status.read().clone()
    }

    /// Returns the current runtime owner binding.
    #[must_use]
    pub fn owner(&self) -> RuntimeOwner {
        self.owner.read().clone()
    }

    /// Updates whether the Synoe client surface is currently open (atomic and status only).
    pub fn set_client_open(&self, open: bool) {
        self.synoe_open.store(open, Ordering::SeqCst);
        self.status.write().synoe_open = open;
    }

    /// Starts (or restarts) the background automation loop with owner and recovery controls.
    pub fn start_with_options(
        &self,
        bridge: Weak<SessionBridge>,
        tick_interval: Duration,
        owner_override: Option<RuntimeOwner>,
        explicit_resume: bool,
    ) -> Result<(), SomaError> {
        let _lifecycle = self.lifecycle_lock.lock();
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| SomaError::InvalidRequest("tokio runtime unavailable".to_string()))?;

        if !self.synoe_open.load(Ordering::SeqCst) {
            return Err(SomaError::InvalidRequest(
                "cannot start automation runner while Synoe client is closed".to_string(),
            ));
        }
        if self.status.read().lifecycle_state == RuntimeLifecycleState::AwaitingRecovery
            && !explicit_resume
        {
            return Err(SomaError::InvalidRequest(
                "automation runner is awaiting explicit user resume after crash recovery"
                    .to_string(),
            ));
        }

        // Abort any prior loop without bumping `stop_count`.
        if let Some(old_handle) = self.task.lock().take() {
            old_handle.abort();
        }
        self.cancel_in_flight_sessions();

        let active_owner = if let Some(override_owner) = owner_override {
            *self.owner.write() = override_owner.clone();
            override_owner
        } else {
            self.owner.read().clone()
        };

        let clamped = tick_interval.max(Duration::from_millis(MIN_TICK_INTERVAL_MS));
        let tick_ms = u64::try_from(clamped.as_millis()).unwrap_or(u64::MAX);
        let my_gen = self
            .generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);

        {
            let mut gate = self.dispatch_gate.write();
            gate.cancel.cancel();
            gate.accepting = true;
            gate.generation = my_gen;
            gate.cancel = CancelToken::new();
        }

        let store_snap = if let Some(store) = &self.lifecycle_store {
            Some(store.mark_started(&active_owner, now_ms())?)
        } else {
            None
        };

        *self.active_bridge.lock() = Some(bridge.clone());
        self.running.store(true, Ordering::SeqCst);
        {
            let mut st = self.status.write();
            st.running = true;
            st.tick_interval_ms = tick_ms;
            st.last_error = None;
            st.owner = Some(active_owner);
            if let Some(snap) = store_snap {
                st.lifecycle_state = snap.state;
                st.last_shutdown_kind = snap.last_shutdown_kind;
                st.requires_user_resume = snap.requires_user_resume;
                st.recovered_from_crash = snap.recovered_from_crash;
                st.stop_count = snap.stop_count;
            } else {
                st.lifecycle_state = RuntimeLifecycleState::Running;
                st.requires_user_resume = false;
            }
        }

        let loop_guard =
            LoopGuard::acquire(Arc::clone(&self.active_loops), Arc::clone(&self.status));
        let ctx = self.tick_context();

        let join = handle.spawn(async move {
            let _loop_guard = loop_guard;
            let mut ticker = tokio::time::interval(clamped);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

            loop {
                ticker.tick().await;
                if !ctx.running.load(Ordering::SeqCst)
                    || ctx.generation.load(Ordering::SeqCst) != my_gen
                    || !ctx.synoe_open.load(Ordering::SeqCst)
                {
                    break;
                }
                let Some(arc_bridge) = bridge.upgrade() else {
                    if ctx.generation.load(Ordering::SeqCst) == my_gen {
                        ctx.running.store(false, Ordering::SeqCst);
                        ctx.status.write().running = false;
                    }
                    break;
                };
                if let Err(err) =
                    tick_once_with_ctx(&ctx, &arc_bridge, now_ms(), Some(my_gen)).await
                {
                    let safe = redact_diagnostics_text(&err.to_string());
                    ctx.status.write().last_error = Some(safe);
                }
            }
        });

        *self.task.lock() = Some(join);
        Ok(())
    }

    /// Starts (or restarts) the background automation loop against `bridge`.
    ///
    /// Clamps `tick_interval` to at least 25ms and stops cleanly when `bridge` is dropped.
    pub fn start(
        &self,
        bridge: Weak<SessionBridge>,
        tick_interval: Duration,
    ) -> Result<(), SomaError> {
        self.start_with_options(bridge, tick_interval, None, false)
    }

    /// Explicitly resumes the background automation loop, clearing crash-recovery hold.
    pub fn resume(
        &self,
        bridge: Weak<SessionBridge>,
        tick_interval: Duration,
        owner_override: Option<RuntimeOwner>,
    ) -> Result<(), SomaError> {
        self.start_with_options(bridge, tick_interval, owner_override, true)
    }

    /// Stops the background runner with shutdown reason and optional owner/project scope filter.
    pub fn stop_with_reason(
        &self,
        kind: ShutdownKind,
        reason: Option<&str>,
        filter_owner: Option<&str>,
        filter_project: Option<&str>,
    ) -> StopOutcome {
        let (outcome, _handle) = self.stop_inner(kind, reason, filter_owner, filter_project);
        outcome
    }

    /// Stops the background runner and waits up to 5 seconds for loop exit and in-flight dispatches.
    pub async fn stop_and_drain(
        &self,
        kind: ShutdownKind,
        reason: Option<&str>,
        filter_owner: Option<&str>,
        filter_project: Option<&str>,
    ) -> StopOutcome {
        let (mut outcome, taken_handle) =
            self.stop_inner(kind, reason, filter_owner, filter_project);
        if outcome.owner_mismatch {
            return outcome;
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(DRAIN_TIMEOUT_SECS);
        if let Some(handle) = taken_handle {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if !remaining.is_zero() {
                let _ = tokio::time::timeout(remaining, handle).await;
            }
        }

        while self.in_flight_dispatches.load(Ordering::SeqCst) > 0 {
            let notified = self.drain_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.in_flight_dispatches.load(Ordering::SeqCst) == 0 {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            if tokio::time::timeout(remaining, notified).await.is_err() {
                break;
            }
        }

        self.finalize_aborted_attempts(reason);
        self.status.write().active_loop_count = self.active_loops.load(Ordering::SeqCst);
        outcome.status = self.status();
        outcome
    }

    /// Stops any active background execution loop with [`ShutdownKind::ExplicitStop`].
    pub fn stop(&self) -> StopOutcome {
        self.stop_with_reason(ShutdownKind::ExplicitStop, Some("stopped"), None, None)
    }

    /// Executes a single automation tick for due schedules and active goal loops.
    pub async fn tick_once(&self, bridge: &SessionBridge, now_ms: u64) -> Result<(), SomaError> {
        let ctx = self.tick_context();
        tick_once_with_ctx(&ctx, bridge, now_ms, None).await
    }

    fn stop_inner(
        &self,
        kind: ShutdownKind,
        reason: Option<&str>,
        filter_owner: Option<&str>,
        filter_project: Option<&str>,
    ) -> (StopOutcome, Option<JoinHandle<()>>) {
        let _lifecycle = self.lifecycle_lock.lock();
        let current_owner = self.owner.read().clone();
        if !current_owner.matches_scope(filter_owner, filter_project) {
            return (
                StopOutcome {
                    stopped: false,
                    idempotent_noop: true,
                    owner_mismatch: true,
                    status: self.status(),
                },
                None,
            );
        }

        let was_running = self.running.swap(false, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
        {
            let mut gate = self.dispatch_gate.write();
            gate.accepting = false;
            gate.generation = gate.generation.wrapping_add(1);
            gate.cancel.cancel();
        }
        let taken_handle = self.task.lock().take();
        let had_task = taken_handle.is_some();
        if let Some(ref handle) = taken_handle {
            handle.abort();
        }
        self.cancel_in_flight_sessions();

        let prev_lifecycle = self.status.read().lifecycle_state;
        let was_active =
            was_running || had_task || prev_lifecycle == RuntimeLifecycleState::Running;

        let store_snap = self.lifecycle_store.as_ref().and_then(|store| {
            match store.mark_stopped(kind, reason, now_ms()) {
                Ok((snap, _changed)) => Some(snap),
                Err(err) => {
                    record_error(&self.status, &err.to_string());
                    None
                }
            }
        });

        {
            let mut st = self.status.write();
            st.running = false;
            st.active_loop_count = self.active_loops.load(Ordering::SeqCst);
            if let Some(snap) = store_snap {
                st.lifecycle_state = snap.state;
                st.last_shutdown_kind = snap.last_shutdown_kind;
                st.requires_user_resume = snap.requires_user_resume;
                st.recovered_from_crash = snap.recovered_from_crash;
                st.stop_count = snap.stop_count;
                if let Some(owner) = snap.owner {
                    st.owner = Some(owner);
                }
            } else {
                st.lifecycle_state = RuntimeLifecycleState::StoppedClean;
                st.last_shutdown_kind = kind;
                st.requires_user_resume = false;
                if was_active {
                    st.stop_count = st.stop_count.saturating_add(1);
                }
            }
        }

        let outcome = StopOutcome {
            stopped: was_active,
            idempotent_noop: !was_active,
            owner_mismatch: false,
            status: self.status(),
        };
        (outcome, taken_handle)
    }

    fn finalize_aborted_attempts(&self, reason: Option<&str>) {
        let Some(bridge) = self.active_bridge.lock().as_ref().and_then(Weak::upgrade) else {
            return;
        };
        let current_owner = self.owner.read().clone();
        let sum = reason
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("cancelled by runtime stop");
        let ts = now_ms();
        let tasks = bridge.tasks();
        for task in tasks.list_tasks(Some(TaskState::Running), None, None) {
            if !matches!(task.kind, TaskKind::Schedule | TaskKind::GoalLoop) {
                continue;
            }
            if !matches_record_scope(
                &current_owner,
                task.owner_id.as_deref(),
                task.project_id.as_deref(),
            ) {
                continue;
            }
            let Some(att_id) = task.current_attempt_id.as_deref() else {
                continue;
            };
            let is_started = tasks
                .list_attempts(&task.id)
                .iter()
                .any(|a| a.attempt_id == att_id && a.status == AttemptStatus::Started);
            if !is_started {
                continue;
            }
            complete_task_attempt(
                &bridge,
                &task.id,
                att_id,
                AttemptCompletion {
                    status: AttemptStatus::Cancelled,
                    verdict: VerificationVerdict::Skipped,
                    to_state: TaskState::Paused,
                    req_count: 0,
                    tokens: 0,
                    summary: sum,
                    err: None,
                },
                ts,
            );
        }
    }

    fn cancel_in_flight_sessions(&self) {
        let maybe_bridge = self.active_bridge.lock().as_ref().and_then(Weak::upgrade);
        if let Some(bridge) = maybe_bridge {
            let sids: Vec<String> = self.in_flight_sessions.lock().iter().cloned().collect();
            for sid in sids {
                let _ = bridge.cancel_turn(&sid);
            }
        }
    }

    fn tick_context(&self) -> TickContext {
        TickContext {
            running: Arc::clone(&self.running),
            generation: Arc::clone(&self.generation),
            dispatch_gate: Arc::clone(&self.dispatch_gate),
            in_flight_dispatches: Arc::clone(&self.in_flight_dispatches),
            drain_notify: Arc::clone(&self.drain_notify),
            in_flight_sessions: Arc::clone(&self.in_flight_sessions),
            owner: Arc::clone(&self.owner),
            synoe_open: Arc::clone(&self.synoe_open),
            status: Arc::clone(&self.status),
            in_flight_goals: Arc::clone(&self.in_flight_goals),
            pre_submit_barrier: Arc::clone(&self.pre_submit_barrier),
        }
    }
}

impl Drop for AutomationRunner {
    fn drop(&mut self) {
        // In-memory abort + gate/session cancellation ONLY; never write `StoppedClean` to disk.
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
        {
            let mut gate = self.dispatch_gate.write();
            gate.accepting = false;
            gate.generation = gate.generation.wrapping_add(1);
            gate.cancel.cancel();
        }
        if let Some(handle) = self.task.lock().take() {
            handle.abort();
        }
        self.cancel_in_flight_sessions();
        self.status.write().running = false;
    }
}

fn check_dispatch_allowed(ctx: &TickContext, expected_gen: Option<u64>) -> Option<CancelToken> {
    if !ctx.synoe_open.load(Ordering::SeqCst) {
        return None;
    }
    if ctx.status.read().lifecycle_state == RuntimeLifecycleState::AwaitingRecovery {
        return None;
    }
    if let Some(exp) = expected_gen
        && ctx.generation.load(Ordering::SeqCst) != exp
    {
        return None;
    }
    let gate = ctx.dispatch_gate.read();
    if !gate.accepting || gate.cancel.is_cancelled() {
        return None;
    }
    if let Some(exp) = expected_gen
        && gate.generation != exp
    {
        return None;
    }
    Some(gate.cancel.clone())
}

fn matches_record_scope(
    owner: &RuntimeOwner,
    owner_id: Option<&str>,
    project_id: Option<&str>,
) -> bool {
    let eff_owner = owner_id.map(str::trim).filter(|s| !s.is_empty());
    let eff_project = project_id.map(str::trim).filter(|s| !s.is_empty());
    if eff_owner.is_none() && eff_project.is_none() {
        return true;
    }
    owner.matches_scope(eff_owner, eff_project)
}

async fn await_pre_submit_barrier(ctx: &TickContext) {
    let barrier = ctx.pre_submit_barrier.lock().clone();
    if let Some((entered, release)) = barrier {
        let notified = release.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        entered.notify_waiters();
        notified.await;
    }
}

async fn tick_once_with_ctx(
    ctx: &TickContext,
    bridge: &SessionBridge,
    now_ms: u64,
    expected_gen: Option<u64>,
) -> Result<(), SomaError> {
    if check_dispatch_allowed(ctx, expected_gen).is_none() {
        return Ok(());
    }

    let active_owner = ctx.owner.read().clone();

    let due_jobs = bridge.schedules().due_jobs(now_ms);
    for job in due_jobs {
        if check_dispatch_allowed(ctx, expected_gen).is_none() {
            return Ok(());
        }
        if !matches_record_scope(
            &active_owner,
            job.owner_id.as_deref(),
            job.project_id.as_deref(),
        ) {
            continue;
        }
        run_due_schedule(ctx, bridge, &job, now_ms, expected_gen).await;
    }

    let goals = bridge.goals().list();
    for goal in goals {
        if check_dispatch_allowed(ctx, expected_gen).is_none() {
            return Ok(());
        }
        if !matches!(goal.status, GoalStatus::Running | GoalStatus::Verifying) {
            continue;
        }
        if !matches_record_scope(
            &active_owner,
            goal.owner_id.as_deref(),
            goal.project_id.as_deref(),
        ) {
            continue;
        }
        if !ctx.in_flight_goals.lock().insert(goal.id.clone()) {
            continue;
        }
        let _guard = InFlightGoalGuard {
            in_flight: Arc::clone(&ctx.in_flight_goals),
            goal_id: goal.id.clone(),
        };
        run_goal_iteration(ctx, bridge, &goal, now_ms, expected_gen).await;
    }

    let mut st = ctx.status.write();
    st.total_ticks = st.total_ticks.saturating_add(1);
    st.last_tick_ms = Some(now_ms);
    Ok(())
}

async fn run_due_schedule(
    ctx: &TickContext,
    bridge: &SessionBridge,
    job: &ScheduleRecord,
    now_ms: u64,
    expected_gen: Option<u64>,
) {
    let sid = job
        .session_id
        .clone()
        .unwrap_or_else(|| format!("auto-{}", job.id));
    if let Err(err) = ensure_session(bridge, &sid, &job.permission_mode, now_ms) {
        record_error(&ctx.status, &err.to_string());
        return;
    }

    await_pre_submit_barrier(ctx).await;

    if check_dispatch_allowed(ctx, expected_gen).is_none() {
        return;
    }
    let _dispatch_guard = DispatchGuard::acquire(
        Arc::clone(&ctx.in_flight_dispatches),
        Arc::clone(&ctx.in_flight_sessions),
        Arc::clone(&ctx.drain_notify),
        sid.clone(),
    );
    let Some(gen_cancel) = check_dispatch_allowed(ctx, expected_gen) else {
        return;
    };

    // Advance/disable the schedule only after passing the pre-submit dispatch gate.
    let updated_sched = match bridge.schedules().trigger_run(&job.id, now_ms) {
        Ok(sched) => sched,
        Err(err) => {
            record_error(&ctx.status, &err.to_string());
            return;
        }
    };

    let run_tag = format!("sched-{}", updated_sched.run_count);
    let task_id = ensure_automation_task(
        bridge,
        TaskSeed {
            kind: TaskKind::Schedule,
            source_id: &job.id,
            title: &job.name,
            owner_id: job.owner_id.as_deref(),
            project_id: job.project_id.as_deref(),
            session_id: &sid,
        },
        now_ms,
    );
    let attempt_id = task_id
        .as_deref()
        .and_then(|tid| begin_task_attempt(bridge, tid, &run_tag, now_ms));

    let step_id = if job.cron_expr.is_none() {
        format!("sched-oneshot-{}", job.id)
    } else {
        format!("sched-{}-run-{}", job.id, updated_sched.run_count)
    };
    let skip_to_state = if updated_sched.enabled {
        TaskState::Paused
    } else {
        TaskState::Completed
    };
    let step_label = format!("schedule {run_tag}");
    if !prepare_step_or_finish(
        ctx,
        bridge,
        &StepGateContext {
            task_id: task_id.as_deref(),
            attempt_id: attempt_id.as_deref(),
            step_id: &step_id,
            skip_to_state,
            err_to_state: TaskState::Failed,
            label: &step_label,
            now_ms,
        },
    ) {
        return;
    }

    let dry_run = !bridge.gateway_status().configured;
    let req = make_turn_request(job.prompt.clone(), dry_run, now_ms);
    let (status, verdict, to_state, req_count, tokens, summary, err) = match bridge
        .submit_turn_with_cancel(&sid, req, gen_cancel, None)
        .await
    {
        Ok(outcome) => {
            let mut st = ctx.status.write();
            st.schedules_executed = st.schedules_executed.saturating_add(1);
            let to = if updated_sched.enabled {
                TaskState::Paused
            } else {
                TaskState::Completed
            };
            let sum = outcome_summary(&outcome, format!("schedule {run_tag} completed"));
            if let Some(tid) = task_id.as_deref() {
                let _ = bridge.recovery().confirm_step_completed(
                    tid,
                    &step_id,
                    attempt_id.as_deref(),
                    Some(&sum),
                    now_ms,
                );
            }
            (
                AttemptStatus::Succeeded,
                VerificationVerdict::Passed,
                to,
                u64::from(!dry_run),
                extract_tokens(&outcome),
                sum,
                None,
            )
        }
        Err(SomaError::Gateway(GatewayError::Cancelled)) => (
            AttemptStatus::Cancelled,
            VerificationVerdict::Skipped,
            TaskState::Paused,
            0,
            0,
            format!("schedule {run_tag} cancelled"),
            None,
        ),
        Err(err) => {
            let safe = record_error(&ctx.status, &err.to_string());
            (
                AttemptStatus::Failed,
                VerificationVerdict::Failed,
                TaskState::Failed,
                u64::from(!dry_run),
                0,
                format!("schedule {run_tag} failed"),
                Some(safe),
            )
        }
    };
    if let (Some(tid), Some(aid)) = (task_id.as_deref(), attempt_id.as_deref()) {
        complete_task_attempt(
            bridge,
            tid,
            aid,
            AttemptCompletion {
                status,
                verdict,
                to_state,
                req_count,
                tokens,
                summary: &summary,
                err: err.as_deref(),
            },
            now_ms,
        );
    }
}

async fn run_goal_iteration(
    ctx: &TickContext,
    bridge: &SessionBridge,
    goal: &GoalLoopRecord,
    now_ms: u64,
    expected_gen: Option<u64>,
) {
    let next_iter = goal.iteration.saturating_add(1);
    let sid = goal
        .session_id
        .clone()
        .unwrap_or_else(|| format!("goal-{}", goal.id));
    let dry_run = !bridge.gateway_status().configured;

    if let Err(err) = ensure_session(bridge, &sid, &goal.permission_mode, now_ms) {
        let safe = record_error(&ctx.status, &err.to_string());
        let summary = format!("iteration {next_iter} session error: {safe}");
        let _ = record_goal_outcome(&ctx.status, bridge, &goal.id, false, 0, &summary, now_ms);
        return;
    }

    await_pre_submit_barrier(ctx).await;

    if check_dispatch_allowed(ctx, expected_gen).is_none() {
        return;
    }
    let _dispatch_guard = DispatchGuard::acquire(
        Arc::clone(&ctx.in_flight_dispatches),
        Arc::clone(&ctx.in_flight_sessions),
        Arc::clone(&ctx.drain_notify),
        sid.clone(),
    );
    let Some(gen_cancel) = check_dispatch_allowed(ctx, expected_gen) else {
        return;
    };

    let task_id = ensure_automation_task(
        bridge,
        TaskSeed {
            kind: TaskKind::GoalLoop,
            source_id: &goal.id,
            title: &goal.title,
            owner_id: goal.owner_id.as_deref(),
            project_id: goal.project_id.as_deref(),
            session_id: &sid,
        },
        now_ms,
    );
    let attempt_id = task_id.as_deref().and_then(|tid| {
        let next_attempt = bridge
            .tasks()
            .get_task(tid)
            .map_or(1, |t| t.attempt_count.saturating_add(1));
        let run_tag = format!("goal-{next_iter}-att-{next_attempt}");
        begin_task_attempt(bridge, tid, &run_tag, now_ms)
    });

    let step_id = format!("goal-{}-iter-{next_iter}", goal.id);
    let step_label = format!("iteration {next_iter}");
    if !prepare_step_or_finish(
        ctx,
        bridge,
        &StepGateContext {
            task_id: task_id.as_deref(),
            attempt_id: attempt_id.as_deref(),
            step_id: &step_id,
            skip_to_state: TaskState::Paused,
            err_to_state: TaskState::Paused,
            label: &step_label,
            now_ms,
        },
    ) {
        return;
    }

    let req = make_turn_request(format_goal_prompt(goal, next_iter), dry_run, now_ms);
    let (status, verdict, to_state, req_count, tokens, summary, err) = match bridge
        .submit_turn_with_cancel(&sid, req, gen_cancel, None)
        .await
    {
        Ok(outcome) => {
            let tokens = extract_tokens(&outcome);
            let sum = outcome_summary(
                &outcome,
                format!("iteration {next_iter} completed (dry_run={dry_run})"),
            );
            if let Some(tid) = task_id.as_deref() {
                let _ = bridge.recovery().confirm_step_completed(
                    tid,
                    &step_id,
                    attempt_id.as_deref(),
                    Some(&sum),
                    now_ms,
                );
            }
            let updated =
                record_goal_outcome(&ctx.status, bridge, &goal.id, true, tokens, &sum, now_ms);
            let to = if updated.is_some_and(|g| g.status == GoalStatus::Completed) {
                TaskState::Completed
            } else {
                TaskState::Paused
            };
            (
                AttemptStatus::Succeeded,
                VerificationVerdict::Passed,
                to,
                u64::from(!dry_run),
                tokens,
                sum,
                None,
            )
        }
        Err(SomaError::Gateway(GatewayError::Cancelled)) => (
            AttemptStatus::Cancelled,
            VerificationVerdict::Skipped,
            TaskState::Paused,
            0,
            0,
            format!("iteration {next_iter} cancelled"),
            None,
        ),
        Err(err) => {
            let safe = record_error(&ctx.status, &err.to_string());
            let sum = format!("iteration {next_iter} failed: {safe}");
            let _ = record_goal_outcome(&ctx.status, bridge, &goal.id, false, 0, &sum, now_ms);
            (
                AttemptStatus::Failed,
                VerificationVerdict::Failed,
                TaskState::Failed,
                u64::from(!dry_run),
                0,
                sum,
                Some(safe),
            )
        }
    };
    if let (Some(tid), Some(aid)) = (task_id.as_deref(), attempt_id.as_deref()) {
        complete_task_attempt(
            bridge,
            tid,
            aid,
            AttemptCompletion {
                status,
                verdict,
                to_state,
                req_count,
                tokens,
                summary: &summary,
                err: err.as_deref(),
            },
            now_ms,
        );
    }
}

struct StepGateContext<'a> {
    task_id: Option<&'a str>,
    attempt_id: Option<&'a str>,
    step_id: &'a str,
    skip_to_state: TaskState,
    err_to_state: TaskState,
    label: &'a str,
    now_ms: u64,
}

fn prepare_step_or_finish(
    ctx: &TickContext,
    bridge: &SessionBridge,
    gate: &StepGateContext<'_>,
) -> bool {
    let Some(tid) = gate.task_id else {
        return true;
    };
    match bridge
        .recovery()
        .prepare_step_execution(tid, gate.step_id, gate.attempt_id, gate.now_ms)
    {
        Ok(StepDispatchDecision::Execute) => true,
        Ok(StepDispatchDecision::SkipAlreadyCompleted) => {
            if let Some(aid) = gate.attempt_id {
                let sum = format!("{} skipped (already completed)", gate.label);
                complete_task_attempt(
                    bridge,
                    tid,
                    aid,
                    AttemptCompletion {
                        status: AttemptStatus::Succeeded,
                        verdict: VerificationVerdict::Passed,
                        to_state: gate.skip_to_state,
                        req_count: 0,
                        tokens: 0,
                        summary: &sum,
                        err: None,
                    },
                    gate.now_ms,
                );
            }
            false
        }
        Err(err) => {
            let safe = record_error(&ctx.status, &err.to_string());
            if let Some(aid) = gate.attempt_id {
                let sum = format!("{} blocked by recovery: {safe}", gate.label);
                complete_task_attempt(
                    bridge,
                    tid,
                    aid,
                    AttemptCompletion {
                        status: AttemptStatus::Failed,
                        verdict: VerificationVerdict::Failed,
                        to_state: gate.err_to_state,
                        req_count: 0,
                        tokens: 0,
                        summary: &sum,
                        err: Some(&safe),
                    },
                    gate.now_ms,
                );
            }
            false
        }
    }
}

struct TaskSeed<'a> {
    kind: TaskKind,
    source_id: &'a str,
    title: &'a str,
    owner_id: Option<&'a str>,
    project_id: Option<&'a str>,
    session_id: &'a str,
}

fn ensure_automation_task(
    bridge: &SessionBridge,
    seed: TaskSeed<'_>,
    now_ms: u64,
) -> Option<String> {
    let tasks = bridge.tasks();
    if let Some(existing) = tasks.find_by_source(seed.kind, seed.source_id) {
        return Some(existing.id);
    }
    tasks
        .create_task(
            CreateTaskRequest {
                title: seed.title.to_string(),
                kind: Some(seed.kind),
                source_id: Some(seed.source_id.to_string()),
                owner_id: seed.owner_id.map(str::to_string),
                project_id: seed.project_id.map(str::to_string),
                session_id: Some(seed.session_id.to_string()),
                event_id: Some(format!("auto-create:{:?}:{}", seed.kind, seed.source_id)),
            },
            now_ms,
        )
        .ok()
        .map(|res| res.record.id)
}

fn begin_task_attempt(
    bridge: &SessionBridge,
    task_id: &str,
    run_tag: &str,
    now_ms: u64,
) -> Option<String> {
    let tasks = bridge.tasks();
    let task = tasks.get_task(task_id)?;
    if matches!(
        task.state,
        TaskState::Pending | TaskState::Paused | TaskState::Failed
    ) {
        let _ = tasks.transition(
            task_id,
            TransitionTaskRequest {
                to_state: TaskState::Running,
                event_id: format!("auto-run:{task_id}:{run_tag}"),
                reason: Some(format!("automation run {run_tag}")),
                actor: Some("automation_runner".to_string()),
                attempt_id: None,
                verification_id: None,
            },
            now_ms,
        );
    }
    tasks
        .start_attempt(
            task_id,
            StartAttemptRequest {
                event_id: format!("auto-att:{task_id}:{run_tag}"),
            },
            now_ms,
        )
        .ok()
        .map(|res| res.record.attempt_id)
}

struct AttemptCompletion<'a> {
    status: AttemptStatus,
    verdict: VerificationVerdict,
    to_state: TaskState,
    req_count: u64,
    tokens: u64,
    summary: &'a str,
    err: Option<&'a str>,
}

fn complete_task_attempt(
    bridge: &SessionBridge,
    task_id: &str,
    attempt_id: &str,
    done: AttemptCompletion<'_>,
    now_ms: u64,
) {
    let tasks = bridge.tasks();
    let sum = if done.summary.trim().is_empty() {
        format!("{:?}", done.status)
    } else {
        done.summary.to_string()
    };
    let _ = tasks.finish_attempt(
        task_id,
        attempt_id,
        FinishAttemptRequest {
            status: done.status,
            event_id: format!("auto-fin:{attempt_id}:{:?}", done.status),
            model_request_count: done.req_count,
            tokens_used: done.tokens,
            summary: Some(sum.clone()),
            error: done.err.map(str::to_string),
        },
        now_ms,
    );
    let verification_id = tasks
        .record_verification(
            task_id,
            RecordVerificationRequest {
                attempt_id: Some(attempt_id.to_string()),
                verdict: done.verdict,
                checker: "automation_runner".to_string(),
                summary: sum.clone(),
                details: done.err.map(str::to_string),
                event_id: format!("auto-ver:{attempt_id}:{:?}", done.verdict),
            },
            now_ms,
        )
        .ok()
        .map(|res| res.record.verification_id);
    if tasks
        .get_task(task_id)
        .is_some_and(|t| t.state.can_transition_to(done.to_state))
    {
        let _ = tasks.transition(
            task_id,
            TransitionTaskRequest {
                to_state: done.to_state,
                event_id: format!("auto-end:{attempt_id}:{:?}", done.to_state),
                reason: Some(sum),
                actor: Some("automation_runner".to_string()),
                attempt_id: Some(attempt_id.to_string()),
                verification_id,
            },
            now_ms,
        );
    }
}

fn outcome_summary(outcome: &TurnOutcome, fallback: String) -> String {
    outcome
        .output_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or(fallback, |s| truncate_chars(s, MAX_SUMMARY_CHARS))
}

fn record_goal_outcome(
    status: &Arc<RwLock<AutomationRunnerStatus>>,
    bridge: &SessionBridge,
    goal_id: &str,
    ok: bool,
    tokens: u64,
    summary: &str,
    now_ms: u64,
) -> Option<GoalLoopRecord> {
    match bridge
        .goals()
        .record_iteration(goal_id, ok, tokens, summary, now_ms)
    {
        Ok(rec) => {
            let mut st = status.write();
            st.goal_iterations_executed = st.goal_iterations_executed.saturating_add(1);
            Some(rec)
        }
        Err(err) => {
            record_error(status, &err.to_string());
            None
        }
    }
}

fn ensure_session(
    bridge: &SessionBridge,
    session_id: &str,
    permission_mode_raw: &str,
    now_ms: u64,
) -> Result<(), SomaError> {
    if bridge.resume_session(session_id).is_err() {
        let gw = bridge.gateway_status();
        let model_id = gw
            .default_model
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "axon-default".to_string());
        let provider_id = gw
            .provider_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "unconfigured".to_string());
        match bridge.create_session(CreateSessionRequest {
            session_id: session_id.to_string(),
            model_id,
            provider_id,
            timestamp_ms: now_ms,
        }) {
            Ok(_) | Err(SomaError::SessionAlreadyExists(_)) => {}
            Err(err) => return Err(err),
        }
        let mode = parse_safe_permission_mode(permission_mode_raw);
        let _ = bridge.set_runtime_permission_mode(session_id, mode);
    }
    Ok(())
}

fn parse_safe_permission_mode(raw: &str) -> PermissionMode {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("bypass") {
        return PermissionMode::SafeAuto;
    }
    PermissionMode::parse_str(&lower)
        .filter(|mode| *mode != PermissionMode::FullAuto)
        .unwrap_or(PermissionMode::SafeAuto)
}

fn make_turn_request(content: String, dry_run: bool, timestamp_ms: u64) -> SubmitTurnRequest {
    SubmitTurnRequest {
        content,
        requested_tool_names: Vec::new(),
        memory_query: None,
        dry_run,
        stream: false,
        max_tool_rounds: None,
        attachment_ids: Vec::new(),
        timestamp_ms,
    }
}

fn format_goal_prompt(goal: &GoalLoopRecord, next_iter: u32) -> String {
    let mut prompt = format!(
        "Goal '{}' (iteration {}/{}): {}",
        goal.title, next_iter, goal.max_iterations, goal.objective
    );
    if let Some(cmd) = goal
        .verify_command
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        prompt.push_str(&format!("\nVerify command: {cmd}"));
    }
    prompt
}

fn extract_tokens(outcome: &TurnOutcome) -> u64 {
    outcome.usage.as_ref().map_or(0, |u| {
        u.total_input_tokens
            .unwrap_or(0)
            .saturating_add(u.output_tokens.unwrap_or(0))
    })
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn record_error(status: &Arc<RwLock<AutomationRunnerStatus>>, raw: &str) -> String {
    let safe = redact_diagnostics_text(raw);
    status.write().last_error = Some(safe.clone());
    safe
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
