//! Task lifecycle state machine types, persistence records, and request/response DTOs.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::SomaError;

/// Lifecycle state of a tracked task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Task has been created and is waiting to start.
    #[default]
    Pending,
    /// Task is actively executing.
    Running,
    /// Task is blocked waiting for human approval.
    WaitingApproval,
    /// Task is blocked waiting for an external resource or slot.
    WaitingResource,
    /// Task execution is paused and may be resumed later.
    Paused,
    /// Task failed and may be retried or cancelled.
    Failed,
    /// Task was cancelled and will not run again.
    Cancelled,
    /// Task completed successfully.
    Completed,
}

impl TaskState {
    /// Returns `true` when this state is terminal (`Cancelled` or `Completed`).
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Cancelled | Self::Completed)
    }

    /// Returns `true` when transitioning from `self` to `target` is permitted.
    #[must_use]
    pub const fn can_transition_to(self, target: Self) -> bool {
        match self {
            Self::Pending => matches!(
                target,
                Self::Running
                    | Self::WaitingApproval
                    | Self::WaitingResource
                    | Self::Paused
                    | Self::Failed
                    | Self::Cancelled
            ),
            Self::Running => matches!(
                target,
                Self::WaitingApproval
                    | Self::WaitingResource
                    | Self::Paused
                    | Self::Failed
                    | Self::Cancelled
                    | Self::Completed
            ),
            Self::WaitingApproval | Self::WaitingResource => matches!(
                target,
                Self::Running | Self::Paused | Self::Failed | Self::Cancelled
            ),
            Self::Paused | Self::Failed => {
                matches!(target, Self::Pending | Self::Running | Self::Cancelled)
            }
            Self::Cancelled | Self::Completed => false,
        }
    }

    /// Returns the canonical `snake_case` name of this state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::WaitingResource => "waiting_resource",
            Self::Paused => "paused",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Completed => "completed",
        }
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskState {
    type Err = SomaError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "waiting_approval" => Ok(Self::WaitingApproval),
            "waiting_resource" => Ok(Self::WaitingResource),
            "paused" => Ok(Self::Paused),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "completed" => Ok(Self::Completed),
            _ => Err(SomaError::InvalidRequest(format!(
                "unknown task state: {s}"
            ))),
        }
    }
}

/// Origin category of a task.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// Task created from a scheduled trigger.
    Schedule,
    /// Task created from an autonomous goal loop.
    GoalLoop,
    /// Task created manually by a user or client.
    #[default]
    Manual,
    /// Internal system maintenance task.
    System,
}

/// Outcome status of a single execution attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptStatus {
    /// Attempt has started and is currently in flight.
    Started,
    /// Attempt finished successfully.
    Succeeded,
    /// Attempt finished with an error.
    Failed,
    /// Attempt was cancelled before completion.
    Cancelled,
    /// Attempt exceeded its execution time budget.
    TimedOut,
    /// Attempt ended with an indeterminate status.
    Unknown,
}

/// Verdict produced by a verification check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationVerdict {
    /// Verification succeeded.
    Passed,
    /// Verification failed.
    Failed,
    /// Verification was intentionally skipped.
    Skipped,
    /// Verification could not reach a definitive conclusion.
    Inconclusive,
}

/// Persistent top-level record for a tracked task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    /// Unique task identifier (`task_<12hex>`).
    pub id: String,
    /// Human-readable task title.
    pub title: String,
    /// Origin kind of this task.
    pub kind: TaskKind,
    /// Optional identifier of the upstream source object (e.g., schedule or goal ID).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    /// Optional owner scope identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    /// Optional project scope identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Optional bound session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Current lifecycle state.
    pub state: TaskState,
    /// Identifier of the current or most recent execution attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_attempt_id: Option<String>,
    /// Total number of execution attempts started for this task.
    pub attempt_count: u32,
    /// Identifier of the most recent verification record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verification_id: Option<String>,
    /// Optional reason captured when entering a terminal state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_reason: Option<String>,
    /// Creation idempotency event identifier, if supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_event_id: Option<String>,
    /// Most recent mutation event identifier applied to this task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_id: Option<String>,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: u64,
    /// Last modification timestamp in Unix milliseconds.
    pub updated_at_ms: u64,
}

/// Persistent record for a single execution attempt of a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionAttemptRecord {
    /// Unique attempt identifier (`att_<12hex>`).
    pub attempt_id: String,
    /// Parent task identifier.
    pub task_id: String,
    /// 1-based sequence number of this attempt within the task.
    pub attempt_number: u32,
    /// Current or terminal attempt status.
    pub status: AttemptStatus,
    /// Idempotency event identifier used to start this attempt.
    pub event_id: String,
    /// Idempotency event identifier used to finish this attempt, if finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_event_id: Option<String>,
    /// Start timestamp in Unix milliseconds.
    pub started_at_ms: u64,
    /// Completion timestamp in Unix milliseconds, if finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    /// Number of model requests made during this attempt.
    pub model_request_count: u64,
    /// Total tokens consumed during this attempt.
    pub tokens_used: u64,
    /// Optional human-readable completion summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Optional error message if the attempt failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Persistent record for a verification check executed against a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationResultRecord {
    /// Unique verification identifier (`ver_<12hex>`).
    pub verification_id: String,
    /// Parent task identifier.
    pub task_id: String,
    /// Optional associated execution attempt identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    /// Outcome verdict of the verification check.
    pub verdict: VerificationVerdict,
    /// Name or identifier of the checker that produced this result.
    pub checker: String,
    /// Short human-readable summary of the verification outcome.
    pub summary: String,
    /// Optional extended diagnostic details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    /// Idempotency event identifier used to record this verification.
    pub event_id: String,
    /// Recording timestamp in Unix milliseconds.
    pub recorded_at_ms: u64,
}

/// Append-only audit log entry recording a task state transition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskTransitionEvent {
    /// Monotonically increasing 1-based global sequence number.
    pub seq: u64,
    /// Idempotency event identifier for this transition.
    pub event_id: String,
    /// Parent task identifier.
    pub task_id: String,
    /// State prior to the transition.
    pub from_state: TaskState,
    /// State after the transition.
    pub to_state: TaskState,
    /// Optional reason explaining why the transition occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Optional actor that initiated the transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// Optional attempt identifier linked to the transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    /// Optional verification identifier linked to the transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_id: Option<String>,
    /// Transition timestamp in Unix milliseconds.
    pub timestamp_ms: u64,
}

/// Request payload to create a new task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTaskRequest {
    /// Human-readable task title.
    pub title: String,
    /// Optional task origin kind (defaults to [`TaskKind::Manual`]).
    #[serde(default)]
    pub kind: Option<TaskKind>,
    /// Optional upstream source identifier.
    #[serde(default)]
    pub source_id: Option<String>,
    /// Optional owner scope identifier.
    #[serde(default)]
    pub owner_id: Option<String>,
    /// Optional project scope identifier.
    #[serde(default)]
    pub project_id: Option<String>,
    /// Optional bound session identifier.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Optional idempotency event identifier for deduplicating task creation.
    #[serde(default)]
    pub event_id: Option<String>,
}

/// Request payload to transition an existing task to a new state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionTaskRequest {
    /// Target lifecycle state.
    pub to_state: TaskState,
    /// Required idempotency event identifier.
    pub event_id: String,
    /// Optional transition reason.
    #[serde(default)]
    pub reason: Option<String>,
    /// Optional actor initiating the transition.
    #[serde(default)]
    pub actor: Option<String>,
    /// Optional attempt identifier associated with the transition.
    #[serde(default)]
    pub attempt_id: Option<String>,
    /// Optional verification identifier associated with the transition.
    #[serde(default)]
    pub verification_id: Option<String>,
}

/// Request payload to start a new execution attempt for a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartAttemptRequest {
    /// Required idempotency event identifier.
    pub event_id: String,
}

/// Request payload to finish an in-flight execution attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishAttemptRequest {
    /// Final status of the attempt.
    pub status: AttemptStatus,
    /// Required idempotency event identifier.
    pub event_id: String,
    /// Total model requests issued during the attempt.
    #[serde(default)]
    pub model_request_count: u64,
    /// Total tokens consumed during the attempt.
    #[serde(default)]
    pub tokens_used: u64,
    /// Optional human-readable completion summary.
    #[serde(default)]
    pub summary: Option<String>,
    /// Optional error description.
    #[serde(default)]
    pub error: Option<String>,
}

/// Request payload to record a verification result for a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordVerificationRequest {
    /// Optional associated attempt identifier.
    #[serde(default)]
    pub attempt_id: Option<String>,
    /// Outcome verdict of the verification check.
    pub verdict: VerificationVerdict,
    /// Name or identifier of the checker.
    pub checker: String,
    /// Short summary of the verification result.
    pub summary: String,
    /// Optional extended diagnostic details.
    #[serde(default)]
    pub details: Option<String>,
    /// Required idempotency event identifier.
    pub event_id: String,
}

/// Aggregated task view including attempts, verifications, and transition history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskDetailView {
    /// Top-level task record.
    pub task: TaskRecord,
    /// Execution attempts recorded for this task.
    pub attempts: Vec<ExecutionAttemptRecord>,
    /// Verification results recorded for this task.
    pub verifications: Vec<VerificationResultRecord>,
    /// State transition audit log entries for this task.
    pub transitions: Vec<TaskTransitionEvent>,
}

/// Idempotent mutation result wrapper returned by [`crate::TaskStore`] write operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventApplyResult<T> {
    /// `true` when the mutation was newly applied and persisted.
    pub applied: bool,
    /// `true` when the `event_id` was already seen and the existing record was returned.
    pub deduplicated: bool,
    /// Newly written or previously persisted record.
    pub record: T,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_state_transitions_and_terminal_flags() {
        assert!(!TaskState::Pending.is_terminal());
        assert!(!TaskState::Running.is_terminal());
        assert!(!TaskState::Failed.is_terminal());
        assert!(TaskState::Cancelled.is_terminal());
        assert!(TaskState::Completed.is_terminal());

        assert!(TaskState::Pending.can_transition_to(TaskState::Running));
        assert!(!TaskState::Pending.can_transition_to(TaskState::Completed));
        assert!(!TaskState::Pending.can_transition_to(TaskState::Pending));

        assert!(TaskState::Running.can_transition_to(TaskState::Completed));
        assert!(!TaskState::Running.can_transition_to(TaskState::Pending));

        assert!(TaskState::WaitingApproval.can_transition_to(TaskState::Running));
        assert!(!TaskState::WaitingApproval.can_transition_to(TaskState::Completed));
        assert!(TaskState::WaitingResource.can_transition_to(TaskState::Paused));

        assert!(TaskState::Paused.can_transition_to(TaskState::Pending));
        assert!(TaskState::Failed.can_transition_to(TaskState::Running));
        assert!(!TaskState::Failed.can_transition_to(TaskState::Completed));

        assert!(!TaskState::Cancelled.can_transition_to(TaskState::Pending));
        assert!(!TaskState::Completed.can_transition_to(TaskState::Running));
    }

    #[test]
    fn task_state_from_str_roundtrip() {
        let all = [
            TaskState::Pending,
            TaskState::Running,
            TaskState::WaitingApproval,
            TaskState::WaitingResource,
            TaskState::Paused,
            TaskState::Failed,
            TaskState::Cancelled,
            TaskState::Completed,
        ];
        for state in all {
            assert_eq!(state.as_str().parse::<TaskState>().unwrap(), state);
        }
        assert!("invalid_state".parse::<TaskState>().is_err());
    }
}
