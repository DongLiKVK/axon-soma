//! Background automation runner for due schedules and running goal loops (populated by W4-A).

use serde::{Deserialize, Serialize};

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

/// Placeholder automation runner created during Wave 4 Stage-0 scaffold.
#[derive(Debug, Default)]
pub struct AutomationRunner;

impl AutomationRunner {
    /// Creates an idle automation runner.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Returns the current runner status.
    #[must_use]
    pub fn status(&self) -> AutomationRunnerStatus {
        AutomationRunnerStatus::default()
    }

    /// Stops any active background execution loop.
    pub fn stop(&self) {}
}
