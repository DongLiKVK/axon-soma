use soma_core::{AxonEngineStatus, BridgeEvent, SessionDetail, SessionSummary, ViewMode};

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
    SwitchMode(ViewMode),
    Dispatch(String),
    EngineRefresh,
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
            "/mode" => match rest {
                "studio" => Some(Self::SwitchMode(ViewMode::Studio)),
                "geek" | "geek_tui" => Some(Self::SwitchMode(ViewMode::GeekTui)),
                "tui" | "native_tui" => Some(Self::SwitchMode(ViewMode::NativeTui)),
                _ => Some(Self::Help),
            },
            "/dispatch" if !rest.is_empty() => Some(Self::Dispatch(rest.to_string())),
            "/engine" => Some(Self::EngineRefresh),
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
    pub feed: Vec<FeedEntry>,
    pub input: String,
    pub scroll: u16,
    pub show_sidebar: bool,
    pub status_line: String,
    pub real_billed_receipts: u64,
    pub simulated_receipts: u64,
    pub should_quit: bool,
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
            BridgeEvent::TurnCompleted {
                output_text,
                confirmed_watermark,
                ..
            } => {
                if let Some(active) = self.active_session.as_mut() {
                    active.turn_count = confirmed_watermark.turn_index;
                    active.confirmed_watermark = Some(confirmed_watermark);
                }
                self.push_feed(FeedKind::Assistant, "ASSISTANT", output_text);
            }
            BridgeEvent::TurnFailed {
                turn_index, error, ..
            } => {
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
        }
    }

    pub fn push_feed(&mut self, kind: FeedKind, title: impl Into<String>, body: impl Into<String>) {
        self.feed.push(FeedEntry {
            kind,
            title: title.into(),
            body: body.into(),
        });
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

/// Human-readable short badge for a [`ViewMode`].
#[must_use]
pub fn view_mode_label(mode: ViewMode) -> &'static str {
    match mode {
        ViewMode::Studio => "STUDIO",
        ViewMode::GeekTui => "GEEK-TUI",
        ViewMode::NativeTui => "NATIVE-TUI",
    }
}
