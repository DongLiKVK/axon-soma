use soma_core::{
    AxonEngineStatus, BridgeEvent, GatewayStatusView, PendingToolApproval, SessionDetail,
    SessionSummary, ViewMode,
};

/// Maximum feed entries retained in memory for O(1) TUI footprint.
pub const MAX_FEED_ENTRIES: usize = 200;

/// Compact summary of a job reported by `axon-rs :4771`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineJobSummary {
    pub job_id: String,
    pub status: String,
    pub role: String,
}

/// Visual category of an item rendered in the TUI conversation/event feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedKind {
    User,
    Assistant,
    System,
    Plan,
    Engine,
    Memory,
    Error,
}

/// Single rendered item in the conversation/event feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedEntry {
    pub kind: FeedKind,
    pub title: String,
    pub body: String,
}

/// Parsed command entered in the TUI prompt bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    NewSession(String),
    SwitchSession(String),
    SwitchMode(ViewMode),
    LiveTurn(String),
    Dispatch(String),
    EngineRefresh,
    JobsRefresh,
    GatewayInfo,
    ToolsList,
    ListFiles(Option<String>),
    ReadFile(String),
    SearchText(String),
    Approve(Option<String>),
    Reject(Option<String>),
    ExtensionsList,
    ExtensionToggle { id: String, enabled: bool },
    ExtensionRestart(String),
    WriteMemory { topic: String, content: String },
    RecallMemory(String),
    Audit,
    Help,
    Quit,
    SendTurn(String),
}

impl SlashCommand {
    /// Parses user input into a structured [`SlashCommand`], returning `None` when blank.
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return None;
        }
        if !trimmed.starts_with('/') {
            return Some(Self::SendTurn(trimmed.to_string()));
        }
        let (cmd, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((c, r)) => (c, r.trim()),
            None => (trimmed, ""),
        };
        match cmd {
            "/new" if !rest.is_empty() => Some(Self::NewSession(rest.to_string())),
            "/switch" if !rest.is_empty() => Some(Self::SwitchSession(rest.to_string())),
            "/mode" => match rest {
                "studio" => Some(Self::SwitchMode(ViewMode::Studio)),
                "geek" | "geek_tui" => Some(Self::SwitchMode(ViewMode::GeekTui)),
                "tui" | "native_tui" => Some(Self::SwitchMode(ViewMode::NativeTui)),
                _ => Some(Self::Help),
            },
            "/live" if !rest.is_empty() => Some(Self::LiveTurn(rest.to_string())),
            "/dispatch" if !rest.is_empty() => Some(Self::Dispatch(rest.to_string())),
            "/engine" => Some(Self::EngineRefresh),
            "/jobs" => Some(Self::JobsRefresh),
            "/gateway" => Some(Self::GatewayInfo),
            "/tools" => Some(Self::ToolsList),
            "/ls" => Some(Self::ListFiles(if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            })),
            "/read" if !rest.is_empty() => Some(Self::ReadFile(rest.to_string())),
            "/grep" if !rest.is_empty() => Some(Self::SearchText(rest.to_string())),
            "/approve" => Some(Self::Approve(if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            })),
            "/reject" => Some(Self::Reject(if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            })),
            "/ext" => {
                if rest.is_empty() {
                    Some(Self::ExtensionsList)
                } else if let Some((action, id)) = rest.split_once(char::is_whitespace) {
                    let id = id.trim();
                    match (action, id.is_empty()) {
                        ("on", false) => Some(Self::ExtensionToggle {
                            id: id.to_string(),
                            enabled: true,
                        }),
                        ("off", false) => Some(Self::ExtensionToggle {
                            id: id.to_string(),
                            enabled: false,
                        }),
                        ("restart", false) => Some(Self::ExtensionRestart(id.to_string())),
                        _ => Some(Self::Help),
                    }
                } else {
                    Some(Self::Help)
                }
            }
            "/mem" => {
                if let Some((topic, content)) = rest.split_once(' ') {
                    let topic = topic.trim();
                    let content = content.trim();
                    if !topic.is_empty() && !content.is_empty() {
                        return Some(Self::WriteMemory {
                            topic: topic.to_string(),
                            content: content.to_string(),
                        });
                    }
                }
                Some(Self::Help)
            }
            "/recall" if !rest.is_empty() => Some(Self::RecallMemory(rest.to_string())),
            "/audit" => Some(Self::Audit),
            "/quit" | "/exit" => Some(Self::Quit),
            _ => Some(Self::Help),
        }
    }
}

/// Complete client-side view state rendered by [`crate::render`].
#[derive(Debug, Clone)]
pub struct AppState {
    pub bridge_url: String,
    pub client_id: String,
    pub active_session: Option<SessionSummary>,
    pub sessions: Vec<SessionSummary>,
    pub engine_status: Option<AxonEngineStatus>,
    pub engine_jobs: Vec<EngineJobSummary>,
    pub gateway_status: Option<GatewayStatusView>,
    pub pending_approvals: Vec<PendingToolApproval>,
    pub feed: Vec<FeedEntry>,
    pub input: String,
    pub scroll: u16,
    pub show_sidebar: bool,
    pub status_line: String,
    pub real_billed_receipts: u64,
    pub simulated_receipts: u64,
    pub should_quit: bool,
    streaming_turn_index: Option<u64>,
}

impl AppState {
    /// Creates an empty initial [`AppState`] bound to `bridge_url`.
    #[must_use]
    pub fn new(bridge_url: impl Into<String>, client_id: impl Into<String>) -> Self {
        Self {
            bridge_url: bridge_url.into(),
            client_id: client_id.into(),
            active_session: None,
            sessions: Vec::new(),
            engine_status: None,
            engine_jobs: Vec::new(),
            gateway_status: None,
            pending_approvals: Vec::new(),
            feed: vec![FeedEntry {
                kind: FeedKind::System,
                title: "AXON SOMA READY".to_string(),
                body: "Connected to local soma-core bridge. Type a message or /help for commands."
                    .to_string(),
            }],
            input: String::new(),
            scroll: 0,
            show_sidebar: true,
            status_line: "Ready".to_string(),
            real_billed_receipts: 0,
            simulated_receipts: 0,
            should_quit: false,
            streaming_turn_index: None,
        }
    }

    /// Applies a full [`SessionDetail`] snapshot returned by `attach_client` or `resume_session`.
    pub fn apply_session_detail(&mut self, detail: SessionDetail) {
        self.real_billed_receipts = detail.real_billed_receipts;
        self.simulated_receipts = detail.simulated_receipts;
        let summary = detail.summary;
        self.upsert_session(summary.clone());
        self.active_session = Some(summary);
    }

    /// Merges a real-time SSE [`BridgeEvent`] into UI state and appends a feed entry when relevant.
    pub fn apply_bridge_event(&mut self, event: BridgeEvent) {
        match event {
            BridgeEvent::SessionCreated { summary } | BridgeEvent::SessionResumed { summary } => {
                self.upsert_session(summary.clone());
                if self
                    .active_session
                    .as_ref()
                    .is_some_and(|s| s.session_id == summary.session_id)
                {
                    self.active_session = Some(summary);
                }
            }
            BridgeEvent::ClientAttached { session_id, client } => {
                if let Some(active) = self
                    .active_session
                    .as_mut()
                    .filter(|s| s.session_id == session_id)
                    && !active
                        .attached_clients
                        .iter()
                        .any(|c| c.client_id == client.client_id)
                {
                    active.attached_clients.push(client.clone());
                }
                self.push_feed(
                    FeedKind::System,
                    "CLIENT ATTACHED",
                    format!(
                        "{} ({:?}) joined {}",
                        client.client_id, client.surface, session_id
                    ),
                );
            }
            BridgeEvent::ClientDetached {
                session_id,
                client_id,
            } => {
                if let Some(active) = self
                    .active_session
                    .as_mut()
                    .filter(|s| s.session_id == session_id)
                {
                    active.attached_clients.retain(|c| c.client_id != client_id);
                }
                self.push_feed(
                    FeedKind::System,
                    "CLIENT DETACHED",
                    format!("{client_id} left {session_id}"),
                );
            }
            BridgeEvent::ViewModeSwitched {
                session_id,
                view_mode,
            } => {
                if let Some(active) = self
                    .active_session
                    .as_mut()
                    .filter(|s| s.session_id == session_id)
                {
                    active.view_mode = view_mode;
                }
                self.status_line = format!("ViewMode -> {}", view_mode_label(view_mode));
                self.push_feed(
                    FeedKind::System,
                    "VIEW MODE",
                    format!("{session_id} switched to {}", view_mode_label(view_mode)),
                );
            }
            BridgeEvent::PromptPlanned {
                turn_index,
                prefix_sha256,
                prefix_bytes,
                compacted,
                folded_segments,
                ..
            } => {
                let short_hash = prefix_sha256.get(..8).unwrap_or(&prefix_sha256);
                let comp = if compacted {
                    format!(" | live-cut folded {folded_segments}")
                } else {
                    String::new()
                };
                self.push_feed(
                    FeedKind::Plan,
                    format!("PLAN · TURN {turn_index}"),
                    format!("prefix={short_hash} bytes={prefix_bytes}{comp}"),
                );
            }
            BridgeEvent::TurnDelta {
                turn_index, delta, ..
            } => {
                if self.streaming_turn_index == Some(turn_index)
                    && let Some(last) = self.feed.last_mut()
                {
                    last.body.push_str(&delta);
                } else {
                    self.streaming_turn_index = Some(turn_index);
                    self.push_feed(
                        FeedKind::Assistant,
                        format!("STREAMING · TURN {turn_index}"),
                        delta,
                    );
                }
            }
            BridgeEvent::TurnCompleted {
                turn_index,
                output_text,
                confirmed_watermark,
                ..
            } => {
                if let Some(active) = self.active_session.as_mut() {
                    active.turn_count = confirmed_watermark.turn_index;
                    active.confirmed_watermark = Some(confirmed_watermark);
                }
                if self.streaming_turn_index == Some(turn_index)
                    && let Some(last) = self.feed.last_mut()
                {
                    last.title = format!("ASSISTANT · TURN {turn_index}");
                    last.body = output_text;
                } else {
                    self.push_feed(
                        FeedKind::Assistant,
                        format!("ASSISTANT · TURN {turn_index}"),
                        output_text,
                    );
                }
                self.streaming_turn_index = None;
            }
            BridgeEvent::TurnFailed {
                turn_index, error, ..
            } => {
                self.streaming_turn_index = None;
                self.push_feed(FeedKind::Error, format!("TURN {turn_index} FAILED"), error);
            }
            BridgeEvent::EngineDispatched {
                job_id,
                role,
                max_cost_tier,
                ..
            } => {
                self.push_feed(
                    FeedKind::Engine,
                    "AXON-RS DISPATCH",
                    format!("job={job_id} role={role} tier={max_cost_tier}"),
                );
            }
            BridgeEvent::ToolCallProposed {
                tool_name,
                access_mode,
                arguments_preview,
                ..
            } => {
                self.push_feed(
                    FeedKind::Plan,
                    format!("TOOL · {tool_name} ({access_mode:?})"),
                    arguments_preview,
                );
            }
            BridgeEvent::ApprovalRequested { approval, .. } => {
                let mut body = format!(
                    "id={} | {}\n{}",
                    approval.approval_id, approval.reason, approval.summary
                );
                if let Some(diff) = &approval.unified_diff {
                    body.push('\n');
                    body.push_str(diff);
                }
                self.pending_approvals.push(approval);
                self.push_feed(FeedKind::Engine, "APPROVAL REQUIRED", body);
            }
            BridgeEvent::ApprovalResolved {
                approval_id,
                approved,
                reason,
                ..
            } => {
                self.pending_approvals
                    .retain(|a| a.approval_id != approval_id);
                let label = if approved { "APPROVED" } else { "REJECTED" };
                self.push_feed(
                    FeedKind::System,
                    format!("APPROVAL {label}"),
                    format!("id={approval_id} {}", reason.unwrap_or_default()),
                );
            }
            BridgeEvent::ToolCallFinished {
                tool_name,
                ok,
                output_preview,
                ..
            } => {
                self.push_feed(
                    if ok {
                        FeedKind::Assistant
                    } else {
                        FeedKind::Error
                    },
                    format!("TOOL RESULT · {tool_name}"),
                    output_preview,
                );
            }
            BridgeEvent::ExtensionStateChanged {
                extension_id,
                enabled,
                status,
                ..
            } => {
                self.push_feed(
                    FeedKind::System,
                    format!("EXT · {extension_id}"),
                    format!("enabled={enabled} status={status}"),
                );
            }
        }
    }

    pub fn push_feed(&mut self, kind: FeedKind, title: impl Into<String>, body: impl Into<String>) {
        self.feed.push(FeedEntry {
            kind,
            title: title.into(),
            body: body.into(),
        });
        if self.feed.len() > MAX_FEED_ENTRIES {
            let drain = self.feed.len() - MAX_FEED_ENTRIES;
            self.feed.drain(0..drain);
        }
    }

    #[must_use]
    pub fn next_view_mode(&self) -> ViewMode {
        match self.active_session.as_ref().map(|s| s.view_mode) {
            Some(ViewMode::NativeTui) | None => ViewMode::Studio,
            Some(ViewMode::Studio) => ViewMode::GeekTui,
            Some(ViewMode::GeekTui) => ViewMode::NativeTui,
        }
    }

    pub fn handle_input_char(&mut self, ch: char) {
        self.input.push(ch);
    }

    pub fn handle_backspace(&mut self) {
        self.input.pop();
    }

    pub fn take_input(&mut self) -> String {
        std::mem::take(&mut self.input)
    }

    fn upsert_session(&mut self, summary: SessionSummary) {
        if let Some(existing) = self
            .sessions
            .iter_mut()
            .find(|s| s.session_id == summary.session_id)
        {
            *existing = summary;
        } else {
            self.sessions.push(summary);
        }
    }
}

/// Parses `active` and `recent` jobs from `GET /v1/engine/jobs` (capped at 6 items).
#[must_use]
pub fn parse_engine_jobs(payload: &serde_json::Value) -> Vec<EngineJobSummary> {
    let mut out = Vec::new();
    for key in ["active", "recent", "jobs"] {
        if let Some(arr) = payload.get(key).and_then(serde_json::Value::as_array) {
            for item in arr {
                let job_id = item
                    .get("jobId")
                    .or_else(|| item.get("job_id"))
                    .or_else(|| item.get("id"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("job")
                    .to_string();
                let status = item
                    .get("status")
                    .or_else(|| item.get("state"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let role = item
                    .get("role")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("-")
                    .to_string();
                out.push(EngineJobSummary {
                    job_id,
                    status,
                    role,
                });
                if out.len() >= 6 {
                    return out;
                }
            }
        }
    }
    out
}

/// Human-readable short badge for a [`ViewMode`].
#[must_use]
pub fn view_mode_label(mode: ViewMode) -> &'static str {
    match mode {
        ViewMode::Studio => "STUDIO",
        ViewMode::GeekTui => "GEEK-TUI",
        ViewMode::NativeTui => "NATIVE-TUI",
    }
}
