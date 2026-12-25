use std::time::Instant;

use axon_observability::PrefillHeartbeat;
use axon_protocol::UsageProvenance;
use soma_core::{
    AxonEngineStatus, BridgeEvent, DiffAnnotation, ExtensionRecordView, ExtensionsOverview,
    GatewayStatusView, PendingToolApproval, SessionDetail, SessionSummary, SwarmProjection,
    ViewMode,
};

use crate::{extract_trailing_at_fragment, filter_workspace_completions};

/// Maximum feed entries retained in memory for O(1) TUI footprint.
pub const MAX_FEED_ENTRIES: usize = 200;

/// Minimum width (columns) allowed for the resizable right workspace panel.
pub const MIN_SIDEBAR_WIDTH: u16 = 24;

/// Maximum width (columns) allowed for the resizable right workspace panel.
pub const MAX_SIDEBAR_WIDTH: u16 = 48;

/// Default width (columns) for the right workspace panel.
pub const DEFAULT_SIDEBAR_WIDTH: u16 = 32;

const CONTEXT_GAUGE_TARGET_BYTES: u64 = 64 * 1024;

/// Active tab shown inside the resizable right workspace panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SidebarPanel {
    Sessions,
    Approvals,
    Jobs,
    Extensions,
}

impl SidebarPanel {
    /// Short tab label displayed in the right panel header bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sessions => "Sess",
            Self::Approvals => "Appr",
            Self::Jobs => "Jobs",
            Self::Extensions => "Ext",
        }
    }

    /// Parses `/panel <name>` arguments into a [`SidebarPanel`].
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sessions" | "session" | "sess" | "1" => Some(Self::Sessions),
            "approvals" | "approval" | "appr" | "2" => Some(Self::Approvals),
            "jobs" | "engine" | "swarm" | "4771" | "3" => Some(Self::Jobs),
            "ext" | "extensions" | "extension" | "4" => Some(Self::Extensions),
            _ => None,
        }
    }
}

/// Real, provenance-tagged context, cache, and streaming throughput telemetry.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TelemetryState {
    pub prefix_bytes: u64,
    pub compacted: bool,
    pub folded_segments: usize,
    pub last_plan_turn: Option<u64>,
    pub is_streaming: bool,
    pub streaming_started_at: Option<Instant>,
    pub streaming_bytes: usize,
    pub streaming_chars: usize,
    pub last_stream_chars_per_sec: Option<f64>,
    pub last_total_input_tokens: Option<u64>,
    pub last_cached_input_tokens: Option<u64>,
    pub last_output_tokens: Option<u64>,
    pub last_provenance: Option<UsageProvenance>,
    pub prefill_heartbeat: Option<PrefillHeartbeat>,
}

impl TelemetryState {
    /// Computes cache hit percentage ONLY from real/simulated receipts with `total > 0` and `cached.is_some()`.
    #[must_use]
    pub fn cache_hit_rate_pct(&self) -> Option<f64> {
        if matches!(
            self.last_provenance,
            Some(UsageProvenance::EstimatedUnavailable) | None
        ) {
            return None;
        }
        let total = self.last_total_input_tokens?;
        let cached = self.last_cached_input_tokens?;
        if total == 0 {
            return None;
        }
        Some((cached as f64 / total as f64) * 100.0)
    }

    /// Honest cache hit rate label (`Cache: 75.0% (real)` / `(sim)` / `Cache: n/a`).
    #[must_use]
    pub fn cache_hit_label(&self) -> String {
        match (self.cache_hit_rate_pct(), self.last_provenance) {
            (Some(pct), Some(UsageProvenance::RealProviderReceipt)) => {
                format!("Cache: {pct:.1}% (real)")
            }
            (Some(pct), Some(UsageProvenance::SimulatedMockServer)) => {
                format!("Cache: {pct:.1}% (sim)")
            }
            _ => "Cache: n/a".to_string(),
        }
    }

    /// Compact observed token usage summary (`Tok: in/out` or `Tok: n/a`).
    #[must_use]
    pub fn token_summary_label(&self) -> String {
        if matches!(
            self.last_provenance,
            Some(UsageProvenance::EstimatedUnavailable) | None
        ) {
            return "Tok: n/a".to_string();
        }
        match (self.last_total_input_tokens, self.last_output_tokens) {
            (Some(inp), Some(out)) => format!("Tok: {inp}/{out}"),
            (Some(inp), None) => format!("Tok: {inp}/-"),
            (None, Some(out)) => format!("Tok: -/{out}"),
            (None, None) => "Tok: n/a".to_string(),
        }
    }

    /// Streaming speed label (`Thinking... Xs · ~Y tokens`, `Live: X ch/s`, `Last: X ch/s`, or `Idle`).
    #[must_use]
    pub fn speed_label(&self) -> String {
        if let Some(hb) = &self.prefill_heartbeat {
            return hb.status_label();
        }
        if self.is_streaming {
            let elapsed = self
                .streaming_started_at
                .map_or(0.001, |t| t.elapsed().as_secs_f64().max(0.001));
            let rate = self.streaming_chars as f64 / elapsed;
            format!("Live: {rate:.0} ch/s ({}B)", self.streaming_bytes)
        } else if let Some(rate) = self.last_stream_chars_per_sec {
            format!("Last: {rate:.0} ch/s")
        } else {
            "Idle".to_string()
        }
    }

    /// Segmented block bar visualizing stable prompt prefix occupancy relative to a 64 KiB window.
    #[must_use]
    pub fn context_gauge_bar(&self, width: usize) -> String {
        if width == 0 {
            return String::new();
        }
        let ratio = (self.prefix_bytes as f64 / CONTEXT_GAUGE_TARGET_BYTES as f64).clamp(0.0, 1.0);
        let filled = (ratio * width as f64).round() as usize;
        let filled = filled.min(width);
        let mut out = String::with_capacity(width * 3);
        for _ in 0..filled {
            out.push('█');
        }
        for _ in filled..width {
            out.push('░');
        }
        out
    }
}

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
    pub diff: Option<String>,
}

/// Parsed command entered in the TUI prompt bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    NewSession(String),
    SwitchSession(String),
    SwitchMode(ViewMode),
    SwitchPanel(SidebarPanel),
    LiveTurn(String),
    Dispatch(String),
    EngineRefresh,
    JobsRefresh,
    GatewayInfo,
    Doctor,
    ToolsList,
    ListFiles(Option<String>),
    ReadFile(String),
    SearchText(String),
    RunCommand(String),
    Approve(Option<String>),
    Reject(Option<String>),
    ExtensionsList,
    ExtensionToggle {
        id: String,
        enabled: bool,
    },
    ExtensionRestart(String),
    WriteMemory {
        topic: String,
        content: String,
    },
    RecallMemory(String),
    Audit,
    Compact(Option<String>),
    CacheEconomics,
    Cancel,
    AddNote {
        file_path: String,
        start_line: usize,
        end_line: usize,
        comment: String,
    },
    ListNotes,
    ClearNotes,
    FeedNotes(Option<String>),
    WorkspaceDiff,
    ApplyWorktree {
        worktree_path: String,
        owned_files: Vec<String>,
        confirmed: bool,
    },
    Commit {
        message: String,
        confirmed: bool,
    },
    PrDraft(Option<String>),
    SwarmRefresh,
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
        if let Some(cmd) = trimmed.strip_prefix('!') {
            let cmd = cmd.trim();
            return if cmd.is_empty() {
                Some(Self::Help)
            } else {
                Some(Self::RunCommand(cmd.to_string()))
            };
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
            "/panel" => SidebarPanel::parse(rest)
                .map(Self::SwitchPanel)
                .or(Some(Self::Help)),
            "/live" if !rest.is_empty() => Some(Self::LiveTurn(rest.to_string())),
            "/dispatch" if !rest.is_empty() => Some(Self::Dispatch(rest.to_string())),
            "/engine" => Some(Self::EngineRefresh),
            "/jobs" => Some(Self::JobsRefresh),
            "/gateway" => Some(Self::GatewayInfo),
            "/doctor" => Some(Self::Doctor),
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
            "/compact" => Some(Self::Compact(if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            })),
            "/cache" | "/economics" => Some(Self::CacheEconomics),
            "/cancel" | "/stop" => Some(Self::Cancel),
            "/note" => parse_note_slash(rest).or(Some(Self::Help)),
            "/notes" => Some(Self::ListNotes),
            "/notes-clear" => Some(Self::ClearNotes),
            "/feed-notes" => Some(Self::FeedNotes(if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            })),
            "/diff" => Some(Self::WorkspaceDiff),
            "/apply" => parse_apply_slash(rest).or(Some(Self::Help)),
            "/commit" => parse_commit_slash(rest).or(Some(Self::Help)),
            "/pr-draft" => Some(Self::PrDraft(if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            })),
            "/swarm" => Some(Self::SwarmRefresh),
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
    pub swarm_projection: Option<SwarmProjection>,
    pub staged_annotations: Vec<DiffAnnotation>,
    pub gateway_status: Option<GatewayStatusView>,
    pub pending_approvals: Vec<PendingToolApproval>,
    pub extensions: Vec<ExtensionRecordView>,
    pub extensions_dirty: bool,
    pub telemetry: TelemetryState,
    pub workspace_files_cache: Option<Vec<String>>,
    pub feed: Vec<FeedEntry>,
    pub input: String,
    pub scroll: u16,
    pub show_sidebar: bool,
    pub sidebar_width: u16,
    pub active_panel: SidebarPanel,
    pub status_line: String,
    pub real_billed_receipts: u64,
    pub simulated_receipts: u64,
    pub is_turn_running: bool,
    pub should_quit: bool,
    streaming_turn_index: Option<u64>,
    at_complete_prefix_idx: Option<usize>,
    at_complete_matches: Vec<String>,
    at_complete_idx: usize,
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
            swarm_projection: None,
            staged_annotations: Vec::new(),
            gateway_status: None,
            pending_approvals: Vec::new(),
            extensions: Vec::new(),
            extensions_dirty: false,
            telemetry: TelemetryState::default(),
            workspace_files_cache: None,
            feed: vec![FeedEntry {
                kind: FeedKind::System,
                title: "AXON SOMA READY".to_string(),
                body: "Connected to local soma-core bridge. Type a message, @file#L1-20, !cmd, or /help."
                    .to_string(),
                diff: None,
            }],
            input: String::new(),
            scroll: 0,
            show_sidebar: true,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            active_panel: SidebarPanel::Sessions,
            status_line: "Ready".to_string(),
            real_billed_receipts: 0,
            simulated_receipts: 0,
            is_turn_running: false,
            should_quit: false,
            streaming_turn_index: None,
            at_complete_prefix_idx: None,
            at_complete_matches: Vec::new(),
            at_complete_idx: 0,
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

    /// Replaces the cached extension catalog and clears the dirty flag.
    pub fn apply_extensions_overview(&mut self, ov: ExtensionsOverview) {
        self.extensions = ov.extensions;
        self.extensions_dirty = false;
    }

    /// Adjusts the right workspace panel width, clamped to `24..=48` columns.
    pub fn resize_sidebar(&mut self, delta: i16) {
        let next = i32::from(self.sidebar_width) + i32::from(delta);
        self.sidebar_width =
            next.clamp(i32::from(MIN_SIDEBAR_WIDTH), i32::from(MAX_SIDEBAR_WIDTH)) as u16;
        self.status_line = format!("Panel width: {}", self.sidebar_width);
    }

    /// Switches the active tab in the right workspace panel.
    pub fn set_panel(&mut self, panel: SidebarPanel) {
        self.active_panel = panel;
        self.status_line = format!("Panel: {}", panel.label());
    }

    /// Adds or replaces a pending approval without duplicating entries.
    pub fn upsert_pending_approval(&mut self, approval: PendingToolApproval) {
        if let Some(existing) = self
            .pending_approvals
            .iter_mut()
            .find(|a| a.approval_id == approval.approval_id)
        {
            *existing = approval;
        } else {
            self.pending_approvals.push(approval);
        }
    }

    /// Cycles Tab completion for a trailing `@<fragment>` token using cached workspace files.
    pub fn complete_at_file(&mut self) -> bool {
        let Some((at_idx, fragment)) = extract_trailing_at_fragment(&self.input) else {
            self.reset_at_completion();
            return false;
        };
        let Some(files) = self.workspace_files_cache.as_deref() else {
            return false;
        };

        let same_cycle =
            self.at_complete_prefix_idx == Some(at_idx) && !self.at_complete_matches.is_empty();
        if same_cycle {
            self.at_complete_idx = (self.at_complete_idx + 1) % self.at_complete_matches.len();
        } else {
            let matches = filter_workspace_completions(files, fragment);
            if matches.is_empty() {
                self.reset_at_completion();
                return false;
            }
            self.at_complete_prefix_idx = Some(at_idx);
            self.at_complete_matches = matches;
            self.at_complete_idx = 0;
        }

        let chosen = self.at_complete_matches[self.at_complete_idx].clone();
        self.input.truncate(at_idx);
        self.input.push('@');
        self.input.push_str(&chosen);
        self.status_line = format!(
            "Complete {}/{}: {chosen}",
            self.at_complete_idx + 1,
            self.at_complete_matches.len()
        );
        true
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
                self.telemetry.prefix_bytes = prefix_bytes;
                self.telemetry.compacted = compacted;
                self.telemetry.folded_segments = folded_segments;
                self.telemetry.last_plan_turn = Some(turn_index);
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
                self.is_turn_running = true;
                self.telemetry.prefill_heartbeat = None;
                if !self.telemetry.is_streaming || self.streaming_turn_index != Some(turn_index) {
                    self.telemetry.is_streaming = true;
                    self.telemetry.streaming_started_at = Some(Instant::now());
                    self.telemetry.streaming_bytes = 0;
                    self.telemetry.streaming_chars = 0;
                }
                self.telemetry.streaming_bytes += delta.len();
                self.telemetry.streaming_chars += delta.chars().count();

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
                usage,
                confirmed_watermark,
                ..
            } => {
                self.is_turn_running = false;
                self.telemetry.prefill_heartbeat = None;
                if self.telemetry.is_streaming {
                    let elapsed = self
                        .telemetry
                        .streaming_started_at
                        .map_or(0.001, |t| t.elapsed().as_secs_f64().max(0.001));
                    self.telemetry.last_stream_chars_per_sec =
                        Some(self.telemetry.streaming_chars as f64 / elapsed);
                    self.telemetry.is_streaming = false;
                    self.telemetry.streaming_started_at = None;
                }
                self.telemetry.last_total_input_tokens = usage.total_input_tokens;
                self.telemetry.last_cached_input_tokens = usage.cached_input_tokens;
                self.telemetry.last_output_tokens = usage.output_tokens;
                self.telemetry.last_provenance = Some(usage.provenance);
                match usage.provenance {
                    UsageProvenance::RealProviderReceipt => {
                        self.real_billed_receipts = self.real_billed_receipts.saturating_add(1);
                    }
                    UsageProvenance::SimulatedMockServer => {
                        self.simulated_receipts = self.simulated_receipts.saturating_add(1);
                    }
                    UsageProvenance::EstimatedUnavailable => {}
                }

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
                self.is_turn_running = false;
                self.telemetry.prefill_heartbeat = None;
                self.telemetry.is_streaming = false;
                self.telemetry.streaming_started_at = None;
                self.telemetry.streaming_bytes = 0;
                self.telemetry.streaming_chars = 0;
                self.streaming_turn_index = None;
                self.push_feed(FeedKind::Error, format!("TURN {turn_index} FAILED"), error);
            }
            BridgeEvent::ReasoningDelta { .. } => {
                self.is_turn_running = true;
                self.status_line = "Thinking...".to_string();
            }
            BridgeEvent::TurnCancelled {
                turn_index, reason, ..
            } => {
                self.is_turn_running = false;
                self.telemetry.prefill_heartbeat = None;
                self.telemetry.is_streaming = false;
                self.telemetry.streaming_started_at = None;
                self.telemetry.streaming_bytes = 0;
                self.telemetry.streaming_chars = 0;
                self.streaming_turn_index = None;
                self.status_line = "Turn cancelled".to_string();
                self.push_feed(
                    FeedKind::System,
                    "TURN CANCELLED",
                    format!("turn #{turn_index}: {reason}"),
                );
            }
            BridgeEvent::ToolOutputDelta { tool_name, .. } => {
                self.status_line = format!("Running {tool_name}...");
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
                let body = format!(
                    "id={} | {}\n{}",
                    approval.approval_id, approval.reason, approval.summary
                );
                let diff = approval.unified_diff.clone();
                self.upsert_pending_approval(approval);
                self.push_feed_with_diff(FeedKind::Engine, "APPROVAL REQUIRED", body, diff);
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
                unified_diff,
                ..
            } => {
                self.push_feed_with_diff(
                    if ok {
                        FeedKind::Assistant
                    } else {
                        FeedKind::Error
                    },
                    format!("TOOL RESULT · {tool_name}"),
                    output_preview,
                    unified_diff,
                );
            }
            BridgeEvent::ExtensionStateChanged {
                extension_id,
                enabled,
                status,
                ..
            } => {
                self.extensions_dirty = true;
                self.push_feed(
                    FeedKind::System,
                    format!("EXT · {extension_id}"),
                    format!("enabled={enabled} status={status}"),
                );
            }
            BridgeEvent::PermissionModeSwitched {
                permission_mode, ..
            } => {
                if let Some(active) = self.active_session.as_mut() {
                    active.permission_mode = permission_mode;
                }
                self.status_line = format!("Permission -> {}", permission_mode.as_str());
                self.push_feed(
                    FeedKind::System,
                    "PERMISSION MODE",
                    format!("switched to {}", permission_mode.as_str()),
                );
            }
            BridgeEvent::SubagentStatusUpdated {
                job_id,
                status,
                summary,
                ..
            } => {
                let body = match summary {
                    Some(text) if !text.is_empty() => {
                        format!("job={job_id} status={status}\n{text}")
                    }
                    _ => format!("job={job_id} status={status}"),
                };
                self.push_feed(FeedKind::Engine, "SUBAGENT STATUS", body);
            }
            BridgeEvent::HookExecuted {
                extension_id,
                event,
                allowed,
                detail,
                ..
            } => {
                let verdict = if allowed { "allow" } else { "deny" };
                let body = match detail {
                    Some(text) if !text.is_empty() => {
                        format!("event={event:?} verdict={verdict} | {text}")
                    }
                    _ => format!("event={event:?} verdict={verdict}"),
                };
                self.push_feed(
                    if allowed {
                        FeedKind::System
                    } else {
                        FeedKind::Error
                    },
                    format!("HOOK · {extension_id}"),
                    body,
                );
            }
            BridgeEvent::PrefillHeartbeat {
                turn_index,
                elapsed_secs,
                estimated_context_tokens,
                ..
            } => {
                self.is_turn_running = true;
                let hb = PrefillHeartbeat {
                    turn_index,
                    elapsed_secs,
                    estimated_context_tokens,
                };
                self.status_line = hb.status_label();
                self.telemetry.prefill_heartbeat = Some(hb);
            }
            BridgeEvent::CompactionStarted {
                compaction_id,
                turn_index,
                trigger_reason,
                ..
            } => {
                self.push_feed(
                    FeedKind::System,
                    "COMPACTION STARTED",
                    format!("id={compaction_id} turn={turn_index} reason={trigger_reason}"),
                );
            }
            BridgeEvent::CompactionFinished {
                compaction_id,
                turn_index,
                status,
                detail,
                ..
            } => {
                let extra = detail.map(|d| format!(" ({d})")).unwrap_or_default();
                self.push_feed(
                    FeedKind::System,
                    "COMPACTION FINISHED",
                    format!("id={compaction_id} turn={turn_index} status={status:?}{extra}"),
                );
            }
            BridgeEvent::DiffAnnotationsUpdated { count, .. } => {
                self.status_line = format!("Annotations: {count}");
            }
            BridgeEvent::SwarmProjected { projection, .. } => {
                self.swarm_projection = Some(projection);
            }
            BridgeEvent::CallUsageRecorded { record, .. } => {
                self.status_line = format!(
                    "Call {} · {} ({:?})",
                    record.model_id, record.latency_ms, record.provenance
                );
            }
            BridgeEvent::CheckpointCreated {
                checkpoint_id,
                turn_index,
                ..
            } => {
                self.status_line = format!("Checkpoint {checkpoint_id} @ turn {turn_index}");
            }
            BridgeEvent::SessionRewound { checkpoint_id, .. } => {
                self.push_feed(
                    FeedKind::System,
                    "SESSION REWOUND",
                    format!("restored checkpoint {checkpoint_id}"),
                );
            }
            BridgeEvent::BackgroundProcessUpdated {
                proc_id, status, ..
            } => {
                self.status_line = format!("BG {proc_id}: {status}");
            }
        }
    }

    pub fn push_feed(&mut self, kind: FeedKind, title: impl Into<String>, body: impl Into<String>) {
        self.push_feed_with_diff(kind, title, body, None);
    }

    pub fn push_feed_with_diff(
        &mut self,
        kind: FeedKind,
        title: impl Into<String>,
        body: impl Into<String>,
        diff: Option<String>,
    ) {
        self.feed.push(FeedEntry {
            kind,
            title: title.into(),
            body: body.into(),
            diff,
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
            Some(ViewMode::Studio) | Some(ViewMode::GeekTui) => ViewMode::NativeTui,
        }
    }

    pub fn handle_input_char(&mut self, ch: char) {
        self.reset_at_completion();
        self.input.push(ch);
    }

    pub fn handle_backspace(&mut self) {
        self.reset_at_completion();
        self.input.pop();
    }

    pub fn take_input(&mut self) -> String {
        self.reset_at_completion();
        std::mem::take(&mut self.input)
    }

    fn reset_at_completion(&mut self) {
        self.at_complete_prefix_idx = None;
        self.at_complete_matches.clear();
        self.at_complete_idx = 0;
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

fn parse_note_slash(rest: &str) -> Option<SlashCommand> {
    let (target, comment) = rest.split_once(char::is_whitespace)?;
    let comment = comment.trim();
    if comment.is_empty() {
        return None;
    }
    let (file_path, range) = target.rsplit_once(':')?;
    if file_path.trim().is_empty() {
        return None;
    }
    let (start_line, end_line) = if let Some((s, e)) = range.split_once('-') {
        let s = s.parse::<usize>().ok()?;
        let e = e.parse::<usize>().ok()?;
        (s.max(1), e.max(s.max(1)))
    } else {
        let s = range.parse::<usize>().ok()?;
        (s.max(1), s.max(1))
    };
    Some(SlashCommand::AddNote {
        file_path: file_path.trim().to_string(),
        start_line,
        end_line,
        comment: comment.to_string(),
    })
}

fn parse_apply_slash(rest: &str) -> Option<SlashCommand> {
    let mut parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let mut confirmed = false;
    parts.retain(|p| {
        if *p == "--confirm" {
            confirmed = true;
            false
        } else {
            true
        }
    });
    if parts.len() < 2 {
        return None;
    }
    let worktree_path = parts[0].to_string();
    let owned_files = parts[1..].iter().map(|s| (*s).to_string()).collect();
    Some(SlashCommand::ApplyWorktree {
        worktree_path,
        owned_files,
        confirmed,
    })
}

fn parse_commit_slash(rest: &str) -> Option<SlashCommand> {
    let confirmed = rest.split_whitespace().any(|t| t == "--confirm");
    let message = rest.replace("--confirm", "").trim().to_string();
    if message.is_empty() {
        return None;
    }
    Some(SlashCommand::Commit { message, confirmed })
}
