use std::time::Instant;

use crossterm::event::{KeyCode, KeyModifiers};
use soma_core::{
    PendingToolApproval, PermissionMode, PlanReviewItem, PlanReviewStatus, WorkspaceCheckpoint,
};

/// Double-`Esc` window (ms) for opening the quick checkpoint rewind picker.
pub const DOUBLE_ESC_WINDOW_MS: u64 = 500;

/// Double-`Ctrl+C` window (ms) for confirming exit when idle with an empty input.
pub const DOUBLE_CTRL_C_WINDOW_MS: u64 = 1500;

/// Number of trailing output lines shown by default inside a collapsed tool output card.
pub const TOOL_COLLAPSED_TAIL_LINES: usize = 8;

/// Maximum UTF-8 bytes kept inside a single streaming tool output card buffer.
pub const MAX_TOOL_STREAM_BYTES: usize = 64 * 1024;

/// Action produced by pressing `Esc` in the prioritized `Esc` state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscAction {
    ClosedOverlay,
    CancelTurn,
    ClearedInput,
    ArmedDoubleEsc,
    OpenRewindPicker,
}

/// Action produced by pressing `Ctrl+C` in the safe quit state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtrlCAction {
    CancelTurn,
    ClearedInput,
    ArmedQuit,
    Quit,
}

/// State of the quick checkpoint rewind picker triggered by double-`Esc`.
#[derive(Debug, Clone)]
pub struct RewindPickerState {
    pub checkpoints: Vec<WorkspaceCheckpoint>,
    pub selected: usize,
}

impl RewindPickerState {
    /// Creates a picker initialized on the most recent checkpoint.
    #[must_use]
    pub fn new(checkpoints: Vec<WorkspaceCheckpoint>) -> Self {
        let selected = checkpoints.len().saturating_sub(1);
        Self {
            checkpoints,
            selected,
        }
    }

    /// Moves selection up one checkpoint, wrapping around.
    pub fn select_prev(&mut self) {
        if self.checkpoints.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = if self.selected == 0 {
            self.checkpoints.len() - 1
        } else {
            self.selected - 1
        };
    }

    /// Moves selection down one checkpoint, wrapping around.
    pub fn select_next(&mut self) {
        if self.checkpoints.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1) % self.checkpoints.len();
    }

    /// Returns the currently highlighted checkpoint.
    #[must_use]
    pub fn selected_checkpoint(&self) -> Option<&WorkspaceCheckpoint> {
        self.checkpoints.get(self.selected)
    }
}

/// Focus & modal state for the inline single-key approval bar.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovalFocusState {
    pub selected_idx: usize,
    pub reject_reason_for: Option<String>,
    pub diff_modal_open: bool,
    pub diff_scroll: u16,
}

/// Single-key action emitted by the inline approval bar router.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalKeyAction {
    ApproveOnce(String),
    ApproveSession(String),
    ApproveAlways(String),
    Reject(String),
    EnterRejectReason(String),
    ToggleDiffView,
    CycleNext,
    CyclePrev,
}

/// Routes a key event through the inline single-key approval bar when eligible.
#[must_use]
pub fn route_approval_key(
    pending: &[PendingToolApproval],
    focus: &ApprovalFocusState,
    input_empty: bool,
    has_blocking_overlay: bool,
    code: KeyCode,
    modifiers: KeyModifiers,
) -> Option<ApprovalKeyAction> {
    if pending.is_empty()
        || !input_empty
        || has_blocking_overlay
        || focus.reject_reason_for.is_some()
    {
        return None;
    }
    let idx = focus.selected_idx.min(pending.len() - 1);
    let selected_id = pending[idx].approval_id.clone();

    match (modifiers, code) {
        (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('y' | 'Y')) => {
            Some(ApprovalKeyAction::ApproveOnce(selected_id))
        }
        (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('s' | 'S')) => {
            Some(ApprovalKeyAction::ApproveSession(selected_id))
        }
        (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('a' | 'A')) => {
            Some(ApprovalKeyAction::ApproveAlways(selected_id))
        }
        (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('n' | 'N')) => {
            Some(ApprovalKeyAction::Reject(selected_id))
        }
        (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('e' | 'E')) => {
            Some(ApprovalKeyAction::EnterRejectReason(selected_id))
        }
        (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('v' | 'V')) => {
            Some(ApprovalKeyAction::ToggleDiffView)
        }
        (KeyModifiers::NONE, KeyCode::Tab) => Some(ApprovalKeyAction::CycleNext),
        (_, KeyCode::BackTab) => Some(ApprovalKeyAction::CyclePrev),
        _ => None,
    }
}

/// Single-key action emitted by the inline Plan Review banner router.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanReviewKeyAction {
    Approve(String),
    Reject(String),
}

/// Routes `[p]`/`[r]` through the inline Plan Review banner when no approvals or overlays block.
#[must_use]
pub fn route_plan_review_key(
    plan: Option<&PlanReviewItem>,
    pending_approvals_empty: bool,
    input_empty: bool,
    has_blocking_overlay: bool,
    code: KeyCode,
    modifiers: KeyModifiers,
) -> Option<PlanReviewKeyAction> {
    let plan = plan?;
    if plan.status != PlanReviewStatus::Pending
        || !pending_approvals_empty
        || !input_empty
        || has_blocking_overlay
    {
        return None;
    }
    match (modifiers, code) {
        (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('p' | 'P')) => {
            Some(PlanReviewKeyAction::Approve(plan.plan_id.clone()))
        }
        (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char('r' | 'R')) => {
            Some(PlanReviewKeyAction::Reject(plan.plan_id.clone()))
        }
        _ => None,
    }
}

/// Execution lifecycle state for an inline streaming tool card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCardStatus {
    Running,
    Success,
    Failed,
}

/// Live streaming metadata and buffered output attached to a tool feed entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCardMeta {
    pub call_id: String,
    pub tool_name: String,
    pub access_mode: Option<String>,
    pub arguments_preview: String,
    pub status: ToolCardStatus,
    pub started_at: Option<Instant>,
    pub elapsed_ms: Option<u64>,
    pub sandbox_badge: Option<String>,
    pub stream_output: String,
    pub collapsed: bool,
}

impl ToolCardMeta {
    /// Appends a live output chunk, keeping the trailing `MAX_TOOL_STREAM_BYTES` on a UTF-8 boundary.
    pub fn append_chunk(&mut self, chunk: &str) {
        self.stream_output.push_str(chunk);
        if self.stream_output.len() > MAX_TOOL_STREAM_BYTES {
            let mut start = self.stream_output.len() - MAX_TOOL_STREAM_BYTES;
            while start < self.stream_output.len() && !self.stream_output.is_char_boundary(start) {
                start += 1;
            }
            self.stream_output.drain(..start);
        }
    }

    /// Returns `(hidden_line_count, visible_lines)` respecting `collapsed` (last 8 lines).
    #[must_use]
    pub fn visible_output_lines(&self) -> (usize, Vec<&str>) {
        if self.stream_output.is_empty() {
            return (0, Vec::new());
        }
        let all: Vec<&str> = self.stream_output.lines().collect();
        if self.collapsed && all.len() > TOOL_COLLAPSED_TAIL_LINES {
            let hidden = all.len() - TOOL_COLLAPSED_TAIL_LINES;
            (hidden, all[hidden..].to_vec())
        } else {
            (0, all)
        }
    }
}

/// Startup session resolution strategy determined by CLI flags (`--session`, `--continue`, `--resume`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupSessionMode {
    Named(String),
    ContinueMostRecent,
    ResumeExact(String),
    InteractivePicker,
}

/// Resolves startup session mode from CLI arguments.
#[must_use]
pub fn resolve_startup_mode(
    session: &str,
    continue_last: bool,
    resume: Option<&str>,
) -> StartupSessionMode {
    if continue_last {
        StartupSessionMode::ContinueMostRecent
    } else if let Some(r) = resume {
        let trimmed = r.trim();
        if trimmed.is_empty() {
            StartupSessionMode::InteractivePicker
        } else {
            StartupSessionMode::ResumeExact(trimmed.to_string())
        }
    } else {
        StartupSessionMode::Named(session.to_string())
    }
}

/// Enriched summary row displayed inside the interactive `--resume` session picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPickerEntry {
    pub session_id: String,
    pub turn_count: u64,
    pub model_id: String,
    pub provider_id: String,
    pub permission_mode: PermissionMode,
    pub last_seq: u64,
    pub last_activity_ms: u64,
    pub last_activity_summary: String,
}

/// Interactive state for the `--resume` session selection modal.
#[derive(Debug, Clone)]
pub struct SessionPickerState {
    pub entries: Vec<SessionPickerEntry>,
    pub selected: usize,
}

impl SessionPickerState {
    /// Creates a new picker ordered from most recently active to oldest.
    #[must_use]
    pub fn new(mut entries: Vec<SessionPickerEntry>) -> Self {
        sort_sessions_most_recent(&mut entries);
        Self {
            entries,
            selected: 0,
        }
    }

    /// Moves selection up one session, wrapping around.
    pub fn select_prev(&mut self) {
        if self.entries.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = if self.selected == 0 {
            self.entries.len() - 1
        } else {
            self.selected - 1
        };
    }

    /// Moves selection down one session, wrapping around.
    pub fn select_next(&mut self) {
        if self.entries.is_empty() {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected + 1) % self.entries.len();
    }

    /// Returns the currently highlighted session entry.
    #[must_use]
    pub fn selected_entry(&self) -> Option<&SessionPickerEntry> {
        self.entries.get(self.selected)
    }
}

/// Sorts session picker entries from most recently active to oldest.
pub fn sort_sessions_most_recent(entries: &mut [SessionPickerEntry]) {
    entries.sort_by(|a, b| {
        b.last_activity_ms
            .cmp(&a.last_activity_ms)
            .then_with(|| b.last_seq.cmp(&a.last_seq))
            .then_with(|| b.turn_count.cmp(&a.turn_count))
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
}

/// Returns the single most recently active session entry without mutating the slice.
#[must_use]
pub fn select_most_recent_session(entries: &[SessionPickerEntry]) -> Option<&SessionPickerEntry> {
    entries.iter().max_by(|a, b| {
        a.last_activity_ms
            .cmp(&b.last_activity_ms)
            .then_with(|| a.last_seq.cmp(&b.last_seq))
            .then_with(|| a.turn_count.cmp(&b.turn_count))
            .then_with(|| b.session_id.cmp(&a.session_id))
    })
}

/// Extracts `(max_timestamp_ms, one_line_summary)` from serialized rollout `(timestamp_ms, event_json)` pairs.
#[must_use]
pub fn summarize_rollout_records_json(records: &[(u64, serde_json::Value)]) -> (u64, String) {
    let max_ts = records.iter().map(|(ts, _)| *ts).max().unwrap_or(0);
    for (_, ev) in records.iter().rev() {
        let Some(kind) = ev.get("type").and_then(serde_json::Value::as_str) else {
            continue;
        };
        match kind {
            "turn_appended" => {
                if let Some(segs) = ev.get("segments").and_then(serde_json::Value::as_array) {
                    for seg in segs.iter().rev() {
                        let seg_kind = seg
                            .get("kind")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        if matches!(seg_kind, "user_message" | "assistant_message")
                            && let Some(content) =
                                seg.get("content").and_then(serde_json::Value::as_str)
                        {
                            let one_line = collapse_one_line(content, 72);
                            if !one_line.is_empty() {
                                return (max_ts, one_line);
                            }
                        }
                    }
                }
            }
            "tool_call_recorded" => {
                let name = ev
                    .get("request")
                    .and_then(|r| r.get("tool_name"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("tool");
                return (max_ts, format!("tool: {name}"));
            }
            "tool_result_recorded" => {
                let name = ev
                    .get("result")
                    .and_then(|r| r.get("tool_name"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("tool");
                return (max_ts, format!("result: {name}"));
            }
            "session_started" => {
                let model = ev
                    .get("model_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown");
                return (max_ts, format!("session started ({model})"));
            }
            _ => {}
        }
    }
    (max_ts, "idle".to_string())
}

fn collapse_one_line(raw: &str, max_chars: usize) -> String {
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut out: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}
