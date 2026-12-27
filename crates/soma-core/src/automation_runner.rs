//! Background automation runner for due schedules and active goal loops.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::goal_loop::{GoalLoopRecord, GoalStatus};
use crate::scheduler::ScheduleRecord;
use crate::{
    CreateSessionRequest, PermissionMode, SessionBridge, SomaError, SubmitTurnRequest, TurnOutcome,
    redact_diagnostics_text,
};

const MIN_TICK_INTERVAL_MS: u64 = 25;
const MAX_SUMMARY_CHARS: usize = 200;

/// Status snapshot returned by `GET /v1/automation/status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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

/// Real Tokio background runner executing due schedules and active goal loops.
#[derive(Debug, Default)]
pub struct AutomationRunner {
    task: Mutex<Option<JoinHandle<()>>>,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    status: Arc<RwLock<AutomationRunnerStatus>>,
    in_flight_goals: Arc<Mutex<HashSet<String>>>,
}

impl AutomationRunner {
    /// Creates an idle automation runner.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

    /// Starts (or restarts) the background automation loop against `bridge`.
    ///
    /// Clamps `tick_interval` to at least 25ms and stops cleanly when `bridge` is dropped.
    pub fn start(
        &self,
        bridge: Weak<SessionBridge>,
        tick_interval: Duration,
    ) -> Result<(), SomaError> {
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| SomaError::InvalidRequest("tokio runtime unavailable".to_string()))?;

        self.stop();

        let clamped = tick_interval.max(Duration::from_millis(MIN_TICK_INTERVAL_MS));
        let tick_ms = u64::try_from(clamped.as_millis()).unwrap_or(u64::MAX);
        let my_gen = self
            .generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);

        self.running.store(true, Ordering::SeqCst);
        {
            let mut st = self.status.write();
            st.running = true;
            st.tick_interval_ms = tick_ms;
            st.last_error = None;
        }

        let running = Arc::clone(&self.running);
        let generation = Arc::clone(&self.generation);
        let status = Arc::clone(&self.status);
        let in_flight = Arc::clone(&self.in_flight_goals);

        let join = handle.spawn(async move {
            let mut ticker = tokio::time::interval(clamped);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

            loop {
                ticker.tick().await;
                if !running.load(Ordering::SeqCst) || generation.load(Ordering::SeqCst) != my_gen {
                    break;
                }
                let Some(arc_bridge) = bridge.upgrade() else {
                    if generation.load(Ordering::SeqCst) == my_gen {
                        running.store(false, Ordering::SeqCst);
                        status.write().running = false;
                    }
                    break;
                };
                if let Err(err) =
                    tick_once_with_state(&status, &in_flight, &arc_bridge, now_ms()).await
                {
                    let safe = redact_diagnostics_text(&err.to_string());
                    status.write().last_error = Some(safe);
                }
            }
        });

        *self.task.lock() = Some(join);
        Ok(())
    }

    /// Stops any active background execution loop.
    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
        if let Some(handle) = self.task.lock().take() {
            handle.abort();
        }
        self.status.write().running = false;
    }

    /// Executes a single automation tick for due schedules and active goal loops.
    pub async fn tick_once(&self, bridge: &SessionBridge, now_ms: u64) -> Result<(), SomaError> {
        tick_once_with_state(&self.status, &self.in_flight_goals, bridge, now_ms).await
    }
}

impl Drop for AutomationRunner {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn tick_once_with_state(
    status: &Arc<RwLock<AutomationRunnerStatus>>,
    in_flight_goals: &Arc<Mutex<HashSet<String>>>,
    bridge: &SessionBridge,
    now_ms: u64,
) -> Result<(), SomaError> {
    let due_jobs = bridge.schedules().due_jobs(now_ms);
    for job in due_jobs {
        run_due_schedule(status, bridge, &job, now_ms).await;
    }

    let goals = bridge.goals().list();
    for goal in goals {
        if !matches!(goal.status, GoalStatus::Running | GoalStatus::Verifying) {
            continue;
        }
        if !in_flight_goals.lock().insert(goal.id.clone()) {
            continue;
        }
        let _guard = InFlightGoalGuard {
            in_flight: Arc::clone(in_flight_goals),
            goal_id: goal.id.clone(),
        };
        run_goal_iteration(status, bridge, &goal, now_ms).await;
    }

    let mut st = status.write();
    st.total_ticks = st.total_ticks.saturating_add(1);
    st.last_tick_ms = Some(now_ms);
    Ok(())
}

async fn run_due_schedule(
    status: &Arc<RwLock<AutomationRunnerStatus>>,
    bridge: &SessionBridge,
    job: &ScheduleRecord,
    now_ms: u64,
) {
    // Advance/disable the schedule before executing to prevent double-firing.
    if let Err(err) = bridge.schedules().trigger_run(&job.id, now_ms) {
        record_error(status, &err.to_string());
        return;
    }

    let sid = job
        .session_id
        .clone()
        .unwrap_or_else(|| format!("auto-{}", job.id));
    if let Err(err) = ensure_session(bridge, &sid, &job.permission_mode, now_ms) {
        record_error(status, &err.to_string());
        return;
    }

    let dry_run = !bridge.gateway_status().configured;
    let req = make_turn_request(job.prompt.clone(), dry_run, now_ms);
    match bridge.submit_turn(&sid, req).await {
        Ok(_) => {
            let mut st = status.write();
            st.schedules_executed = st.schedules_executed.saturating_add(1);
        }
        Err(err) => {
            let _ = record_error(status, &err.to_string());
        }
    }
}

async fn run_goal_iteration(
    status: &Arc<RwLock<AutomationRunnerStatus>>,
    bridge: &SessionBridge,
    goal: &GoalLoopRecord,
    now_ms: u64,
) {
    let next_iter = goal.iteration.saturating_add(1);
    let sid = goal
        .session_id
        .clone()
        .unwrap_or_else(|| format!("goal-{}", goal.id));
    let dry_run = !bridge.gateway_status().configured;

    let (ok, tokens, summary) = match ensure_session(bridge, &sid, &goal.permission_mode, now_ms) {
        Err(err) => {
            let safe = record_error(status, &err.to_string());
            (
                false,
                0,
                format!("iteration {next_iter} session error: {safe}"),
            )
        }
        Ok(()) => {
            let req = make_turn_request(format_goal_prompt(goal, next_iter), dry_run, now_ms);
            match bridge.submit_turn(&sid, req).await {
                Ok(outcome) => {
                    let tokens = extract_tokens(&outcome);
                    let summary = outcome
                        .output_text
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map_or_else(
                            || format!("iteration {next_iter} completed (dry_run={dry_run})"),
                            |s| truncate_chars(s, MAX_SUMMARY_CHARS),
                        );
                    (true, tokens, summary)
                }
                Err(err) => {
                    let safe = record_error(status, &err.to_string());
                    (false, 0, format!("iteration {next_iter} failed: {safe}"))
                }
            }
        }
    };

    match bridge
        .goals()
        .record_iteration(&goal.id, ok, tokens, &summary, now_ms)
    {
        Ok(_) => {
            let mut st = status.write();
            st.goal_iterations_executed = st.goal_iterations_executed.saturating_add(1);
        }
        Err(err) => {
            record_error(status, &err.to_string());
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
        let _ = bridge.set_permission_mode(session_id, mode);
    }
    Ok(())
}

fn parse_safe_permission_mode(raw: &str) -> PermissionMode {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("bypass") {
        return PermissionMode::SafeAuto;
    }
    PermissionMode::parse_str(&lower).unwrap_or(PermissionMode::SafeAuto)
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
