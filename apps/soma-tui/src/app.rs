use std::path::Path;
use std::time::{Duration, Instant};

use axon_memory::CandidateLesson;
use axon_observability::PrefillHeartbeat;
use axon_protocol::{UsageProvenance, base64_encode};
use soma_core::skills_discovery::expand_custom_command;
use soma_core::{
    ApprovalScope, AttachmentMetaView, AxonEngineStatus, BackgroundProcessInfo,
    BestOfNSelectionReport, BridgeEvent, CallUsageRecord, ConfigResponseView, CustomCommandEntry,
    DiffAnnotation, ExtensionHealth, ExtensionRecordView, ExtensionsOverview, GatewayStatusView,
    HealthySlotsResponse, LspStatusOverview, McpRuntimeStatus, ModelTier, ModelTierView,
    PendingToolApproval, PlanReviewItem, PlanReviewStatus, SessionDetail, SessionSummary,
    SkillIndexEntry, SwarmProjection, ToolsOverview, UploadAttachmentRequest, UsageBreakdown,
    UsageCallsResponse, ViewMode,
};

use crate::{
    ApprovalFocusState, CtrlCAction, DOUBLE_CTRL_C_WINDOW_MS, DOUBLE_ESC_WINDOW_MS, EscAction,
    HISTORY_FILENAME, InputComposer, PaletteState, RewindPickerState, SessionPickerState,
    TOOL_COLLAPSED_TAIL_LINES, ToolCardMeta, ToolCardStatus, compute_palette,
    extract_trailing_at_fragment, filter_workspace_completions, format_doctor_report,
};

/// Maximum image attachment size accepted by `/attach` (8 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 8 * 1024 * 1024;

/// Maximum feed entries retained in memory for O(1) TUI footprint.
pub const MAX_FEED_ENTRIES: usize = 200;

/// Minimum width (columns) allowed for the resizable right workspace panel.
pub const MIN_SIDEBAR_WIDTH: u16 = 24;

/// Maximum width (columns) allowed for the resizable right workspace panel.
pub const MAX_SIDEBAR_WIDTH: u16 = 48;

/// Default width (columns) for the right workspace panel.
pub const DEFAULT_SIDEBAR_WIDTH: u16 = 32;

/// Concise keyboard shortcuts quick-reference shown via `?:Keys` or `/keys`.
pub const KEYBOARD_SHORTCUTS_CHEATSHEET: &str = "\
Enter        Send message or slash command
Shift/Alt+↵  Insert newline (bracketed paste folds large blocks)
Ctrl+A/E     Move cursor to start / end of current line
Ctrl+W/U/K   Delete prev word / clear to start / clear to end
Up / Down    Move across lines or browse input history
Tab / / / @  Floating slash command & @file fuzzy palette
Esc          Close overlay / cancel turn / clear input (2x Esc: Rewind)
Ctrl+C       Cancel turn / clear input (2x Ctrl+C: Quit when idle)
Ctrl+D       Quit when input is empty (otherwise Delete char)
y/s/a/n/e/v  [y] 一次  [s] 本会话  [a] 永久规则  [n] 拒绝  [e] 拒绝并反馈  [v] Diff  [Tab] 下一个
p / r        Plan review banner ([p] 批准执行  [r] 驳回计划)
Ctrl+O       Expand / collapse latest streaming tool output card
Ctrl+B       Toggle right workspace panel
Alt+1..5     Switch panel (1:Sess 2:Appr 3:Jobs 4:Ext 5:Usage)
Alt+[ / ]    Narrow / widen right panel (or [ / ] when input empty)
Ctrl+T       Cycle ViewMode (native_tui <-> studio)
PgUp / PgDn  Scroll conversation feed
?            Show this keyboard shortcuts cheatsheet (when input empty)
Commands     /doctor | /reflect | /tier | /plan-approve | /usage | /perm <mode> | /keys";

const CONTEXT_GAUGE_TARGET_BYTES: u64 = 64 * 1024;

/// Active tab shown inside the resizable right workspace panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SidebarPanel {
    Sessions,
    Approvals,
    Jobs,
    Extensions,
    Usage,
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
            Self::Usage => "Usage",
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
            "usage" | "calls" | "tokens" | "cost" | "5" => Some(Self::Usage),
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
    pub tool_card: Option<ToolCardMeta>,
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
    Setup,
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
    Slots,
    Race,
    Rewind {
        target: Option<String>,
        preview: bool,
    },
    Fork(String),
    Usage,
    Skills,
    Rules,
    BgList,
    BgStop(String),
    Attach(String),
    Model(String),
    ModelTier(Option<ModelTier>),
    PlanApprove,
    PlanReject(Option<String>),
    Reflect,
    ReflectPromote(String),
    ReflectRollback(String),
    Keys,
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
            "/setup" | "/onboarding" => Some(Self::Setup),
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
            "/slots" => Some(Self::Slots),
            "/race" => Some(Self::Race),
            "/rewind" => Some(parse_rewind_slash(rest)),
            "/fork" if !rest.is_empty() => Some(Self::Fork(rest.to_string())),
            "/usage" => Some(Self::Usage),
            "/skills" => Some(Self::Skills),
            "/rules" => Some(Self::Rules),
            "/bg" => parse_bg_slash(rest).or(Some(Self::Help)),
            "/attach" if !rest.is_empty() => Some(Self::Attach(rest.to_string())),
            "/model" if !rest.is_empty() => Some(Self::Model(rest.to_string())),
            "/tier" => {
                if rest.is_empty() {
                    Some(Self::ModelTier(None))
                } else {
                    parse_model_tier(rest)
                        .map(|t| Self::ModelTier(Some(t)))
                        .or(Some(Self::Help))
                }
            }
            "/plan-approve" => Some(Self::PlanApprove),
            "/plan-reject" => Some(Self::PlanReject(if rest.is_empty() {
                None
            } else {
                Some(rest.to_string())
            })),
            "/reflect" => parse_reflect_slash(rest).or(Some(Self::Help)),
            "/keys" | "/shortcuts" => Some(Self::Keys),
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
    pub healthy_slots: Option<HealthySlotsResponse>,
    pub last_race_report: Option<BestOfNSelectionReport>,
    pub staged_annotations: Vec<DiffAnnotation>,
    pub gateway_status: Option<GatewayStatusView>,
    pub pending_approvals: Vec<PendingToolApproval>,
    pub pending_plan_review: Option<PlanReviewItem>,
    pub extensions: Vec<ExtensionRecordView>,
    pub extensions_dirty: bool,
    pub usage_calls: Vec<CallUsageRecord>,
    pub usage_breakdown: Option<UsageBreakdown>,
    pub custom_commands: Vec<CustomCommandEntry>,
    pub staged_attachments: Vec<AttachmentMetaView>,
    pub background_processes: Vec<BackgroundProcessInfo>,
    pub sandbox_probe: Option<soma_core::SandboxProbeReport>,
    pub telemetry: TelemetryState,
    pub workspace_files_cache: Option<Vec<String>>,
    pub feed: Vec<FeedEntry>,
    pub composer: InputComposer,
    pub palette: Option<PaletteState>,
    palette_dismissed_token: Option<String>,
    pub approval_focus: ApprovalFocusState,
    pub rewind_picker: Option<RewindPickerState>,
    pub session_picker: Option<SessionPickerState>,
    last_esc_at: Option<Instant>,
    last_ctrl_c_at: Option<Instant>,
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
            healthy_slots: None,
            last_race_report: None,
            staged_annotations: Vec::new(),
            gateway_status: None,
            pending_approvals: Vec::new(),
            pending_plan_review: None,
            extensions: Vec::new(),
            extensions_dirty: false,
            usage_calls: Vec::new(),
            usage_breakdown: None,
            custom_commands: Vec::new(),
            staged_attachments: Vec::new(),
            background_processes: Vec::new(),
            sandbox_probe: None,
            telemetry: TelemetryState::default(),
            workspace_files_cache: None,
            feed: vec![FeedEntry {
                kind: FeedKind::System,
                title: "AXON SOMA READY".to_string(),
                body: "Connected to local soma-core bridge. Type a message, @file#L1-20, !cmd, or /help."
                    .to_string(),
                diff: None,
                tool_card: None,
            }],
            composer: InputComposer::new(),
            palette: None,
            palette_dismissed_token: None,
            approval_focus: ApprovalFocusState::default(),
            rewind_picker: None,
            session_picker: None,
            last_esc_at: None,
            last_ctrl_c_at: None,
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

    /// Updates cached OS sandbox capability probe from `GET /v1/config`.
    pub fn apply_config_view(&mut self, cfg: &ConfigResponseView) {
        self.sandbox_probe = Some(cfg.sandbox_probe.clone());
    }

    /// Replaces per-call usage history and breakdown from `GET /v1/sessions/{id}/usage-calls`.
    pub fn apply_usage_calls(&mut self, resp: UsageCallsResponse) {
        self.usage_calls = resp.calls;
        if self.usage_calls.len() > MAX_FEED_ENTRIES {
            let drain = self.usage_calls.len() - MAX_FEED_ENTRIES;
            self.usage_calls.drain(0..drain);
        }
        self.usage_breakdown = Some(resp.breakdown);
    }

    /// Expands a discovered custom `/command [args]` template when `input` matches a loaded
    /// [`CustomCommandEntry`]. Returns `(command_name, expanded_prompt)`.
    #[must_use]
    pub fn expand_custom_slash(&self, input: &str) -> Option<(String, String)> {
        let trimmed = input.trim();
        let after_slash = trimmed.strip_prefix('/')?;
        let (name, args) = match after_slash.split_once(char::is_whitespace) {
            Some((n, a)) => (n.trim(), a.trim()),
            None => (after_slash.trim(), ""),
        };
        if name.is_empty() {
            return None;
        }
        let entry = self
            .custom_commands
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))?;
        Some((entry.name.clone(), expand_custom_command(entry, args)))
    }

    /// Drains all staged attachment IDs to include in the next `SubmitTurnRequest`.
    pub fn take_staged_attachment_ids(&mut self) -> Vec<String> {
        std::mem::take(&mut self.staged_attachments)
            .into_iter()
            .map(|a| a.id)
            .collect()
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

    /// Returns the raw visible text currently in the prompt composer.
    #[must_use]
    pub fn input_text(&self) -> &str {
        self.composer.text()
    }

    /// Binds composer input history persistence to `<data_dir>/tui_history.jsonl`.
    pub fn init_history(&mut self, data_dir: &Path) {
        self.composer = InputComposer::with_history_path(data_dir.join(HISTORY_FILENAME));
    }

    /// Returns `true` when any modal or floating completion overlay is currently open.
    #[must_use]
    pub fn has_blocking_overlay(&self) -> bool {
        self.session_picker.is_some()
            || self.rewind_picker.is_some()
            || self.approval_focus.diff_modal_open
            || self.palette.is_some()
    }

    /// Recomputes the floating `/` command palette or `@file` fuzzy selector from the composer.
    pub fn refresh_palette(&mut self) {
        let next = compute_palette(
            self.composer.text(),
            self.composer.cursor(),
            &self.custom_commands,
            self.workspace_files_cache.as_deref(),
        );
        let Some(mut next_pal) = next else {
            self.palette = None;
            self.palette_dismissed_token = None;
            return;
        };
        let key = next_pal.trigger_key();
        if self.palette_dismissed_token.as_deref() == Some(key.as_str()) {
            self.palette = None;
            return;
        }
        self.palette_dismissed_token = None;
        if let Some(prev) = &self.palette
            && prev.mode == next_pal.mode
            && prev.replace_start == next_pal.replace_start
            && prev.selected < next_pal.items.len()
        {
            next_pal.selected = prev.selected;
        }
        self.palette = Some(next_pal);
    }

    /// Closes the floating palette and remembers the dismissed trigger until the token changes.
    pub fn dismiss_palette(&mut self) {
        if let Some(pal) = self.palette.take() {
            self.palette_dismissed_token = Some(pal.trigger_key());
        }
    }

    /// Applies the prioritized `Esc` state machine without exiting the program.
    pub fn handle_esc(&mut self, now: Instant) -> EscAction {
        if self.session_picker.is_some() {
            self.session_picker = None;
            self.last_esc_at = None;
            return EscAction::ClosedOverlay;
        }
        if self.rewind_picker.is_some() {
            self.rewind_picker = None;
            self.last_esc_at = None;
            return EscAction::ClosedOverlay;
        }
        if self.approval_focus.diff_modal_open {
            self.approval_focus.diff_modal_open = false;
            self.last_esc_at = None;
            return EscAction::ClosedOverlay;
        }
        if self.approval_focus.reject_reason_for.is_some() {
            self.approval_focus.reject_reason_for = None;
            self.composer.clear();
            self.refresh_palette();
            self.status_line = "Cancelled rejection feedback".to_string();
            self.last_esc_at = None;
            return EscAction::ClosedOverlay;
        }
        if self.palette.is_some() {
            self.dismiss_palette();
            self.last_esc_at = None;
            return EscAction::ClosedOverlay;
        }
        if self.is_turn_running {
            self.last_esc_at = None;
            self.status_line = "Cancelling active turn...".to_string();
            return EscAction::CancelTurn;
        }
        if !self.composer.is_empty() {
            self.composer.clear();
            self.reset_at_completion();
            self.refresh_palette();
            self.status_line = "Input cleared".to_string();
            self.last_esc_at = None;
            return EscAction::ClearedInput;
        }
        if let Some(prev) = self.last_esc_at
            && now.saturating_duration_since(prev) <= Duration::from_millis(DOUBLE_ESC_WINDOW_MS)
        {
            self.last_esc_at = None;
            self.status_line = "Loading checkpoints for rewind...".to_string();
            return EscAction::OpenRewindPicker;
        }
        self.last_esc_at = Some(now);
        self.status_line = "Press Esc again within 500ms to rewind".to_string();
        EscAction::ArmedDoubleEsc
    }

    /// Applies the safe `Ctrl+C` state machine (cancel turn -> clear input -> double-press quit).
    pub fn handle_ctrl_c(&mut self, now: Instant) -> CtrlCAction {
        if self.is_turn_running {
            self.last_ctrl_c_at = None;
            self.status_line = "Cancelling active turn...".to_string();
            return CtrlCAction::CancelTurn;
        }
        if !self.composer.is_empty() {
            self.composer.clear();
            self.reset_at_completion();
            self.refresh_palette();
            self.last_ctrl_c_at = None;
            self.status_line = "Input cleared (Ctrl+C twice to quit)".to_string();
            return CtrlCAction::ClearedInput;
        }
        if let Some(prev) = self.last_ctrl_c_at
            && now.saturating_duration_since(prev) <= Duration::from_millis(DOUBLE_CTRL_C_WINDOW_MS)
        {
            self.last_ctrl_c_at = None;
            self.should_quit = true;
            return CtrlCAction::Quit;
        }
        self.last_ctrl_c_at = Some(now);
        self.status_line = "Press Ctrl+C again (or Ctrl+D) to quit".to_string();
        CtrlCAction::ArmedQuit
    }

    /// Keeps inline approval focus valid after approval list mutations.
    pub fn clamp_approval_focus(&mut self) {
        if self.pending_approvals.is_empty() {
            self.approval_focus = ApprovalFocusState::default();
            return;
        }
        if self.approval_focus.selected_idx >= self.pending_approvals.len() {
            self.approval_focus.selected_idx = self.pending_approvals.len() - 1;
        }
        if let Some(id) = self.approval_focus.reject_reason_for.as_deref()
            && !self.pending_approvals.iter().any(|a| a.approval_id == id)
        {
            self.approval_focus.reject_reason_for = None;
        }
    }

    /// Returns the currently focused pending approval item, if any.
    #[must_use]
    pub fn focused_approval(&self) -> Option<&PendingToolApproval> {
        if self.pending_approvals.is_empty() {
            return None;
        }
        let idx = self
            .approval_focus
            .selected_idx
            .min(self.pending_approvals.len() - 1);
        self.pending_approvals.get(idx)
    }

    /// Toggles collapsed/expanded state on the most recent tool output card.
    ///
    /// Prefers the latest card with more than `TOOL_COLLAPSED_TAIL_LINES` lines.
    pub fn toggle_latest_tool_card_fold(&mut self) -> bool {
        let target_idx = self
            .feed
            .iter()
            .rposition(|e| {
                e.tool_card
                    .as_ref()
                    .is_some_and(|c| c.stream_output.lines().count() > TOOL_COLLAPSED_TAIL_LINES)
            })
            .or_else(|| self.feed.iter().rposition(|e| e.tool_card.is_some()));
        let Some(idx) = target_idx else {
            return false;
        };
        if let Some(card) = self.feed[idx].tool_card.as_mut() {
            card.collapsed = !card.collapsed;
            self.status_line = if card.collapsed {
                format!("Collapsed {} output", card.tool_name)
            } else {
                format!("Expanded {} output", card.tool_name)
            };
            true
        } else {
            false
        }
    }

    /// Replays recent user/assistant messages from a resumed [`SessionDetail`] into the feed.
    pub fn replay_session_records(&mut self, detail: &SessionDetail) {
        let mut replayed = Vec::new();
        for rec in &detail.records {
            let Ok(ev) = serde_json::to_value(&rec.event) else {
                continue;
            };
            if ev.get("type").and_then(serde_json::Value::as_str) != Some("turn_appended") {
                continue;
            }
            let turn_idx = ev
                .get("turn_index")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            if let Some(segs) = ev.get("segments").and_then(serde_json::Value::as_array) {
                for seg in segs {
                    let kind = seg
                        .get("kind")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let Some(content) = seg.get("content").and_then(serde_json::Value::as_str)
                    else {
                        continue;
                    };
                    if content.trim().is_empty() {
                        continue;
                    }
                    match kind {
                        "user_message" => replayed.push((
                            FeedKind::User,
                            format!("YOU · TURN {turn_idx}"),
                            content.to_string(),
                        )),
                        "assistant_message" => replayed.push((
                            FeedKind::Assistant,
                            format!("ASSISTANT · TURN {turn_idx}"),
                            content.to_string(),
                        )),
                        _ => {}
                    }
                }
            }
        }
        let start = replayed.len().saturating_sub(16);
        for (kind, title, body) in replayed.into_iter().skip(start) {
            self.push_feed(kind, title, body);
        }
    }

    fn current_sandbox_badge(&self) -> Option<String> {
        self.sandbox_probe
            .as_ref()
            .map(|sp| soma_core::sandbox::sandbox_badge_label(sp.active, sp, true).to_string())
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
        self.clamp_approval_focus();
    }

    /// Cycles Tab completion for a trailing `@<fragment>` token using cached workspace files.
    pub fn complete_at_file(&mut self) -> bool {
        let Some((at_idx, fragment)) = extract_trailing_at_fragment(self.composer.text()) else {
            self.reset_at_completion();
            return false;
        };
        let Some(files) = self.workspace_files_cache.as_deref() else {
            return false;
        };
        let (path_frag, suffix) = match fragment.split_once('#') {
            Some((p, rest)) => (p, format!("#{rest}")),
            None => (fragment, String::new()),
        };

        let same_cycle =
            self.at_complete_prefix_idx == Some(at_idx) && !self.at_complete_matches.is_empty();
        if same_cycle {
            self.at_complete_idx = (self.at_complete_idx + 1) % self.at_complete_matches.len();
        } else {
            let matches = filter_workspace_completions(files, path_frag);
            if matches.is_empty() {
                self.reset_at_completion();
                return false;
            }
            self.at_complete_prefix_idx = Some(at_idx);
            self.at_complete_matches = matches;
            self.at_complete_idx = 0;
        }

        let chosen = self.at_complete_matches[self.at_complete_idx].clone();
        let replacement = format!("@{chosen}{suffix}");
        let end = self.composer.text().len();
        self.composer.replace_range(at_idx, end, &replacement);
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
            BridgeEvent::ToolOutputDelta {
                call_id,
                tool_name,
                stream,
                chunk,
                ..
            } => {
                self.status_line = format!("Running {tool_name} ({stream})...");
                if let Some(entry) = self
                    .feed
                    .iter_mut()
                    .rev()
                    .find(|e| e.tool_card.as_ref().is_some_and(|c| c.call_id == call_id))
                    && let Some(card) = entry.tool_card.as_mut()
                {
                    card.append_chunk(&chunk);
                    entry.body = card.stream_output.clone();
                } else {
                    let mut card = ToolCardMeta {
                        call_id,
                        tool_name: tool_name.clone(),
                        access_mode: None,
                        arguments_preview: String::new(),
                        status: ToolCardStatus::Running,
                        started_at: Some(Instant::now()),
                        elapsed_ms: None,
                        sandbox_badge: self.current_sandbox_badge(),
                        stream_output: String::new(),
                        collapsed: true,
                    };
                    card.append_chunk(&chunk);
                    let body = card.stream_output.clone();
                    self.push_tool_card(
                        FeedKind::Plan,
                        format!("TOOL · {tool_name}"),
                        body,
                        None,
                        card,
                    );
                }
            }
            BridgeEvent::EngineDispatched {
                job_id,
                role,
                max_cost_tier,
                ..
            } => self.push_feed(
                FeedKind::Engine,
                "AXON-RS DISPATCH",
                format!("job={job_id} role={role} tier={max_cost_tier}"),
            ),
            BridgeEvent::EngineMissionUpdated { .. } => {}
            BridgeEvent::ToolCallProposed {
                call_id,
                tool_name,
                access_mode,
                arguments_preview,
                ..
            } => {
                let card = ToolCardMeta {
                    call_id,
                    tool_name: tool_name.clone(),
                    access_mode: Some(format!("{access_mode:?}")),
                    arguments_preview: arguments_preview.clone(),
                    status: ToolCardStatus::Running,
                    started_at: Some(Instant::now()),
                    elapsed_ms: None,
                    sandbox_badge: self.current_sandbox_badge(),
                    stream_output: String::new(),
                    collapsed: true,
                };
                self.push_tool_card(
                    FeedKind::Plan,
                    format!("TOOL · {tool_name} ({access_mode:?})"),
                    arguments_preview,
                    None,
                    card,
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
                scope,
                reason,
                ..
            } => {
                self.pending_approvals
                    .retain(|a| a.approval_id != approval_id);
                self.clamp_approval_focus();
                let label = if approved { "APPROVED" } else { "REJECTED" };
                let scope_tag = match scope {
                    ApprovalScope::Once => "once",
                    ApprovalScope::Session => "session",
                    ApprovalScope::AlwaysRule => "always_rule",
                };
                let extra = reason.unwrap_or_default();
                let body = if extra.is_empty() {
                    format!("id={approval_id} scope={scope_tag}")
                } else {
                    format!("id={approval_id} scope={scope_tag} {extra}")
                };
                self.push_feed(FeedKind::System, format!("APPROVAL {label}"), body);
            }
            BridgeEvent::ToolCallFinished {
                call_id,
                tool_name,
                ok,
                output_preview,
                unified_diff,
                sandbox_probe,
                ..
            } => {
                let badge = sandbox_probe
                    .as_ref()
                    .or(self.sandbox_probe.as_ref())
                    .map(|sp| {
                        soma_core::sandbox::sandbox_badge_label(sp.active, sp, true).to_string()
                    });
                let feed_kind = if ok {
                    FeedKind::Assistant
                } else {
                    FeedKind::Error
                };
                if let Some(entry) = self
                    .feed
                    .iter_mut()
                    .rev()
                    .find(|e| e.tool_card.as_ref().is_some_and(|c| c.call_id == call_id))
                    && let Some(card) = entry.tool_card.as_mut()
                {
                    card.status = if ok {
                        ToolCardStatus::Success
                    } else {
                        ToolCardStatus::Failed
                    };
                    card.elapsed_ms = card.started_at.map(|t| t.elapsed().as_millis() as u64);
                    if let Some(badge) = badge {
                        card.sandbox_badge = Some(badge);
                    }
                    if card.stream_output.is_empty() && !output_preview.is_empty() {
                        card.append_chunk(&output_preview);
                    }
                    entry.kind = feed_kind;
                    entry.title = format!("TOOL RESULT · {tool_name}");
                    entry.body = if card.stream_output.is_empty() {
                        output_preview
                    } else {
                        card.stream_output.clone()
                    };
                    if unified_diff.is_some() {
                        entry.diff = unified_diff;
                    }
                } else {
                    let mut card = ToolCardMeta {
                        call_id,
                        tool_name: tool_name.clone(),
                        access_mode: None,
                        arguments_preview: String::new(),
                        status: if ok {
                            ToolCardStatus::Success
                        } else {
                            ToolCardStatus::Failed
                        },
                        started_at: None,
                        elapsed_ms: None,
                        sandbox_badge: badge,
                        stream_output: String::new(),
                        collapsed: true,
                    };
                    if !output_preview.is_empty() {
                        card.append_chunk(&output_preview);
                    }
                    self.push_tool_card(
                        feed_kind,
                        format!("TOOL RESULT · {tool_name}"),
                        output_preview,
                        unified_diff,
                        card,
                    );
                }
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
            BridgeEvent::ModelTierSwitched {
                session_id,
                tier,
                model_id,
            } => {
                if let Some(active) = self
                    .active_session
                    .as_mut()
                    .filter(|s| s.session_id == session_id)
                {
                    active.model_tier = tier;
                }
                let tier_name = model_tier_label(tier);
                self.status_line = format!("Tier -> {tier_name} ({model_id})");
                self.push_feed(
                    FeedKind::System,
                    "MODEL TIER",
                    format!("{session_id} switched to {tier_name} ({model_id})"),
                );
            }
            BridgeEvent::PlanReviewProposed { session_id, plan } => {
                let title = plan.title.clone();
                let step_count = plan.steps.len();
                let summary = plan.summary.clone();
                self.pending_plan_review = Some(plan);
                self.status_line = format!("Plan review pending: {title} ({step_count} steps)");
                self.push_feed(
                    FeedKind::Plan,
                    format!("PLAN REVIEW · {title} ({step_count} steps)"),
                    format!("{summary}\n[p] 批准执行  [r] 驳回计划  ({session_id})"),
                );
            }
            BridgeEvent::PlanReviewResolved {
                session_id,
                plan_id,
                approved,
                permission_mode,
                feedback,
            } => {
                if let Some(active) = self
                    .active_session
                    .as_mut()
                    .filter(|s| s.session_id == session_id)
                {
                    active.permission_mode = permission_mode;
                }
                if let Some(plan) = self
                    .pending_plan_review
                    .as_mut()
                    .filter(|p| p.plan_id == plan_id)
                {
                    plan.status = if approved {
                        PlanReviewStatus::Approved
                    } else {
                        PlanReviewStatus::Rejected
                    };
                    plan.feedback.clone_from(&feedback);
                }
                let verdict = if approved { "APPROVED" } else { "REJECTED" };
                self.status_line = format!("Plan {verdict} ({})", permission_mode.as_str());
                let fb = feedback
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(" | {s}"))
                    .unwrap_or_default();
                self.push_feed(
                    FeedKind::Plan,
                    format!("PLAN {verdict}"),
                    format!("id={plan_id} mode={}{fb}", permission_mode.as_str()),
                );
            }
            BridgeEvent::ReflectionCompleted {
                session_id,
                candidate_count,
                new_candidates,
            } => {
                self.status_line =
                    format!("Reflection: {candidate_count} candidate(s), {new_candidates} new");
                self.push_feed(
                    FeedKind::Memory,
                    "REFLECTION COMPLETED",
                    format!(
                        "{session_id}: {candidate_count} candidate(s), {new_candidates} new (run /reflect)"
                    ),
                );
            }
            BridgeEvent::MemoryCandidateUpdated {
                session_id,
                candidate_id,
                status,
            } => {
                self.status_line = format!("Memory candidate {candidate_id}: {status}");
                self.push_feed(
                    FeedKind::Memory,
                    "MEMORY CANDIDATE",
                    format!("{candidate_id} -> {status} ({session_id})"),
                );
            }
            BridgeEvent::Notification {
                session_id,
                kind,
                message,
            } => {
                self.status_line = format!("[{kind}] {message}");
                let feed_kind = if kind.to_ascii_lowercase().contains("err") {
                    FeedKind::Error
                } else {
                    FeedKind::System
                };
                self.push_feed(
                    feed_kind,
                    format!("NOTIFY · {kind}"),
                    format!("{message} ({session_id})"),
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
                let prov_badge = usage_provenance_badge(record.provenance);
                let in_tok = record
                    .input_tokens
                    .map_or_else(|| "-".to_string(), |v| v.to_string());
                let out_tok = record
                    .output_tokens
                    .map_or_else(|| "-".to_string(), |v| v.to_string());
                self.status_line = format!(
                    "Call {} · {in_tok}/{out_tok} tok · {}ms ({prov_badge})",
                    record.model_id, record.latency_ms
                );
                self.record_usage_call(record);
            }
            BridgeEvent::CheckpointCreated {
                checkpoint_id,
                turn_index,
                ..
            } => {
                self.status_line = format!("Checkpoint {checkpoint_id} @ turn {turn_index}");
                self.push_feed(
                    FeedKind::System,
                    "CHECKPOINT CREATED",
                    format!("{checkpoint_id} (turn #{turn_index})"),
                );
            }
            BridgeEvent::SessionRewound { checkpoint_id, .. } => {
                self.status_line = format!("Rewound to {checkpoint_id}");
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
                if let Some(proc_info) = self
                    .background_processes
                    .iter_mut()
                    .find(|p| p.proc_id == proc_id)
                {
                    proc_info.running = status.eq_ignore_ascii_case("running");
                }
                self.push_feed(
                    FeedKind::System,
                    "BG PROCESS",
                    format!("{proc_id}: {status}"),
                );
            }
            BridgeEvent::TodoUpdated { todos, .. } => {
                let done = todos
                    .iter()
                    .filter(|t| t.status == soma_core::TodoStatus::Completed)
                    .count();
                self.status_line = format!("Todos: {done}/{}", todos.len());
            }
            BridgeEvent::AskUserRequested { question, .. } => {
                self.status_line = format!("Question pending: {}", question.question);
                self.push_feed(FeedKind::System, "ASK USER", question.question);
            }
            BridgeEvent::PlanReadyForReview {
                plan_id,
                path,
                summary,
                ..
            } => {
                self.status_line = format!("Plan ready ({plan_id}): {path}");
                self.push_feed(
                    FeedKind::System,
                    "PLAN READY",
                    format!("{plan_id} ({path}): {summary}"),
                );
            }
            BridgeEvent::PlanDecisionApplied {
                plan_id, action, ..
            } => {
                self.status_line = format!("Plan {plan_id}: {action:?}");
                self.push_feed(
                    FeedKind::System,
                    "PLAN DECISION",
                    format!("{plan_id}: {action:?}"),
                );
            }
            BridgeEvent::BestOfNRaceCompleted { report, .. } => {
                let winner_label = report
                    .winner
                    .as_ref()
                    .map_or("none", |w| w.candidate_id.as_str());
                self.status_line = format!(
                    "Race completed: winner={winner_label} ({} evaluated, auto_merged=false)",
                    report.evaluated_count
                );
                let body = format_best_of_n_race_report(Some(&report));
                let diff = report.winner_unified_diff.clone();
                self.last_race_report = Some(report);
                self.push_feed_with_diff(FeedKind::Plan, "BEST-OF-N RACE COMPLETED", body, diff);
            }
            BridgeEvent::CoprocessorSummaryReady {
                tool_name,
                archive_ref,
                slot_id,
                summary,
                ..
            } => {
                self.status_line = format!("Coprocessor ({slot_id}) summarized {tool_name}");
                self.push_feed(
                    FeedKind::Engine,
                    format!("COPROCESSOR · {slot_id}"),
                    format!("[{tool_name} · {archive_ref}]\n{summary}"),
                );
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
            tool_card: None,
        });
        if self.feed.len() > MAX_FEED_ENTRIES {
            let drain = self.feed.len() - MAX_FEED_ENTRIES;
            self.feed.drain(0..drain);
        }
    }

    pub fn push_tool_card(
        &mut self,
        kind: FeedKind,
        title: impl Into<String>,
        body: impl Into<String>,
        diff: Option<String>,
        tool_card: ToolCardMeta,
    ) {
        self.feed.push(FeedEntry {
            kind,
            title: title.into(),
            body: body.into(),
            diff,
            tool_card: Some(tool_card),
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
        self.composer.insert_char(ch);
        self.refresh_palette();
    }

    pub fn handle_backspace(&mut self) {
        self.reset_at_completion();
        self.composer.backspace();
        self.refresh_palette();
    }

    pub fn take_input(&mut self) -> String {
        self.reset_at_completion();
        let expanded = self.composer.take_submission();
        self.palette = None;
        self.palette_dismissed_token = None;
        expanded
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

    fn record_usage_call(&mut self, record: CallUsageRecord) {
        if let Some(bd) = self.usage_breakdown.as_mut() {
            bd.total_calls = bd.total_calls.saturating_add(1);
            match record.provenance {
                UsageProvenance::RealProviderReceipt => {
                    bd.real_billed_calls = bd.real_billed_calls.saturating_add(1);
                }
                UsageProvenance::SimulatedMockServer => {
                    bd.simulated_calls = bd.simulated_calls.saturating_add(1);
                }
                UsageProvenance::EstimatedUnavailable => {
                    bd.estimated_calls = bd.estimated_calls.saturating_add(1);
                }
            }
            bd.total_input_tokens = bd
                .total_input_tokens
                .saturating_add(record.input_tokens.unwrap_or(0));
            bd.total_cached_input_tokens = bd
                .total_cached_input_tokens
                .saturating_add(record.cached_input_tokens.unwrap_or(0));
            bd.total_cache_creation_tokens = bd
                .total_cache_creation_tokens
                .saturating_add(record.cache_creation_tokens.unwrap_or(0));
            bd.total_output_tokens = bd
                .total_output_tokens
                .saturating_add(record.output_tokens.unwrap_or(0));
            bd.total_reasoning_tokens = bd
                .total_reasoning_tokens
                .saturating_add(record.reasoning_tokens.unwrap_or(0));
            if let Some(cost) = record.estimated_cost_usd {
                bd.total_estimated_cost_usd =
                    Some(bd.total_estimated_cost_usd.unwrap_or(0.0) + cost);
            }
        }
        self.usage_calls.push(record);
        if self.usage_calls.len() > MAX_FEED_ENTRIES {
            let drain = self.usage_calls.len() - MAX_FEED_ENTRIES;
            self.usage_calls.drain(0..drain);
        }
    }
}

/// Short provenance label distinguishing real provider receipts from simulated/estimated calls.
#[must_use]
pub const fn usage_provenance_badge(provenance: UsageProvenance) -> &'static str {
    match provenance {
        UsageProvenance::RealProviderReceipt => "REAL",
        UsageProvenance::SimulatedMockServer => "MOCK",
        UsageProvenance::EstimatedUnavailable => "EST",
    }
}

/// Reads a local image file (`png`/`jpg`/`jpeg`/`webp`, <= 8 MiB) and prepares an
/// [`UploadAttachmentRequest`] encoded with `axon_protocol::base64_encode`.
pub fn prepare_image_attachment(path: &Path) -> Result<UploadAttachmentRequest, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let media_type = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        other => {
            return Err(format!(
                "unsupported image extension '.{other}'; expected png, jpg, jpeg, or webp"
            ));
        }
    };
    let meta = std::fs::metadata(path)
        .map_err(|err| format!("failed to read '{}': {err}", path.display()))?;
    if meta.len() == 0 {
        return Err(format!("image file '{}' is empty", path.display()));
    }
    if meta.len() > MAX_ATTACHMENT_BYTES as u64 {
        return Err(format!(
            "image '{}' is {} bytes; max allowed is {} bytes (8 MiB)",
            path.display(),
            meta.len(),
            MAX_ATTACHMENT_BYTES
        ));
    }
    let bytes =
        std::fs::read(path).map_err(|err| format!("failed to read '{}': {err}", path.display()))?;
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("attachment")
        .to_string();
    Ok(UploadAttachmentRequest {
        filename,
        media_type: media_type.to_string(),
        data_base64: base64_encode(&bytes),
    })
}

/// Formats a concise single-screen bilingual (Chinese / English) first-run setup guide
/// for developers starting `soma-tui` without a configured model API key or `:4771` pool.
#[must_use]
pub fn format_setup_guide(
    gateway: Option<&GatewayStatusView>,
    engine: Option<&AxonEngineStatus>,
) -> String {
    let model_line = match gateway {
        Some(gw) if gw.configured => format!(
            "Model / 模型: {} @ {} ({})",
            gw.provider_id.as_deref().unwrap_or("-"),
            gw.default_model.as_deref().unwrap_or("-"),
            gw.endpoint_url.as_deref().unwrap_or("-")
        ),
        _ => "Model / 模型: 未配置 / Not configured (Dry-Run preview only)".to_string(),
    };
    let pool_line = match engine {
        Some(st) if st.ok => format!(
            "Pool / 算力池: 4771 ONLINE ({} free writer / {} readonly)",
            st.free_writer_idle, st.free_readonly_idle
        ),
        _ => "Pool / 算力池: 独立单机模式 / Standalone (4771 optional)".to_string(),
    };
    [
        model_line,
        pool_line,
        String::new(),
        "30 秒连接模型 / Quick 30s Setup:".to_string(),
        "1) Env var auto-detect (环境变量自动识别，重启即生效):".to_string(),
        "   OPENAI_API_KEY | ANTHROPIC_API_KEY | DEEPSEEK_API_KEY | GEMINI_API_KEY".to_string(),
        "   PowerShell: $env:DEEPSEEK_API_KEY=\"your_key\"; .\\soma-tui.exe --embedded".to_string(),
        "   Bash/Zsh:   export DEEPSEEK_API_KEY=\"your_key\" && ./soma-tui --embedded".to_string(),
        "2) Ollama / Custom OpenAI-compatible (本地或自定义兼容端点):".to_string(),
        "   Edit .soma/config.json (api_key_env only, never raw keys) or use Desktop 「30 秒连接模型」.".to_string(),
        "3) Commands (常用命令): /live <msg> | /gateway | /doctor | /setup | /help".to_string(),
    ]
    .join("\n")
}

/// Formats an expanded Harness v3 `/doctor` report including config source, OS sandbox probe,
/// discovered `SKILL.md` count, and HTTP MCP / extension status.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn format_doctor_report_v3(
    health: Result<&serde_json::Value, &str>,
    engine: Result<&AxonEngineStatus, &str>,
    gateway: Result<&GatewayStatusView, &str>,
    tools: Result<&ToolsOverview, &str>,
    extensions: Result<&ExtensionsOverview, &str>,
    config: Result<&ConfigResponseView, &str>,
    skills: Result<&[SkillIndexEntry], &str>,
) -> String {
    let mut lines = vec![format_doctor_report(
        health, engine, gateway, tools, extensions,
    )];

    match config {
        Ok(cfg) => {
            let sr = &cfg.source_report;
            let files = if sr.loaded_files.is_empty() {
                "none".to_string()
            } else {
                sr.loaded_files.join(", ")
            };
            let env_ov = if sr.env_overrides_applied.is_empty() {
                "none".to_string()
            } else {
                sr.env_overrides_applied.join(", ")
            };
            let auto_prov = sr.auto_detected_provider.as_deref().unwrap_or("none");
            lines.push(format!(
                "Config:   files=[{files}] | env_overrides=[{env_ov}] | auto_provider={auto_prov}"
            ));

            let sp = &cfg.sandbox_probe;
            let fail_closed = cfg.config.sandbox_fail_closed;
            let status = soma_core::sandbox::sandbox_badge_label(sp.active, sp, fail_closed);
            lines.push(format!(
                "OS Sbox:  {status} | backend={} | active={} (req={}) | fail_closed={fail_closed}",
                sp.backend,
                sp.active.as_str(),
                sp.requested.as_str()
            ));
            if let Some(reason) = sp.degraded_reason.as_deref() {
                lines.push(format!("  [!] degraded_reason: {reason}"));
            }
        }
        Err(err) => {
            lines.push(format!("Config:   ERR ({err})"));
            lines.push(format!("OS Sbox:  ERR ({err})"));
        }
    }

    match skills {
        Ok(list) => {
            let ws_count = list.iter().filter(|s| s.scope == "workspace").count();
            let global_count = list.len().saturating_sub(ws_count);
            lines.push(format!(
                "Skills:   discovered={} (workspace={ws_count}, global={global_count})",
                list.len()
            ));
        }
        Err(err) => lines.push(format!("Skills:   ERR ({err})")),
    }

    match extensions {
        Ok(ov) => {
            let mcp_exts: Vec<&ExtensionRecordView> = ov
                .extensions
                .iter()
                .filter(|e| e.mcp_servers_count > 0)
                .collect();
            let running = mcp_exts
                .iter()
                .filter(|e| e.mcp_runtime_status == Some(McpRuntimeStatus::Running))
                .count();
            let degraded = mcp_exts
                .iter()
                .filter(|e| {
                    e.mcp_runtime_status == Some(McpRuntimeStatus::Degraded)
                        || matches!(e.health, ExtensionHealth::Degraded)
                })
                .count();
            let total_mcp_tools: usize = mcp_exts.iter().map(|e| e.mcp_tools_count).sum();
            let http_mcp_tools = tools
                .ok()
                .map(|t| {
                    t.tool_sources
                        .iter()
                        .filter(|s| s.source_kind.to_ascii_lowercase().contains("http"))
                        .count()
                })
                .unwrap_or(0);
            lines.push(format!(
                "MCP/HTTP: servers={} (running={running}, degraded={degraded}) | ext_tools={total_mcp_tools} | http_tools={http_mcp_tools}",
                mcp_exts.len()
            ));
        }
        Err(err) => lines.push(format!("MCP/HTTP: ERR ({err})")),
    }

    lines.push(
        "Keys:     Enter Send | Shift/Alt+Enter Newline | / & @ Palette | Ctrl+O Tools | y/n/e/v Approval | Esc Cancel/Clear (2x Rewind) | Ctrl+D Quit"
            .to_string(),
    );

    lines.join("\n")
}

/// Appends autonomy diagnostics (`LSP`, `Tier`, `Evolve`) to a `/doctor` report.
pub fn append_autonomy_doctor_lines(
    report: &mut String,
    lsp: Result<&LspStatusOverview, &str>,
    tier: Result<&ModelTierView, &str>,
    candidates: Result<&[CandidateLesson], &str>,
) {
    let lsp_line = match lsp {
        Ok(ov) => {
            let summary = if ov.servers.is_empty() {
                "none".to_string()
            } else {
                ov.servers
                    .iter()
                    .map(|s| format!("{}:{}", s.server_name, s.status))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            format!(
                "LSP:      {summary} (errors={}, warnings={})",
                ov.total_errors, ov.total_warnings
            )
        }
        Err(err) => format!("LSP:      ERR ({err})"),
    };
    let tier_line = match tier {
        Ok(view) => format!(
            "Tier:     {} ({})",
            model_tier_label(view.tier),
            view.effective_model
        ),
        Err(err) => format!("Tier:     ERR ({err})"),
    };
    let evolve_line = match candidates {
        Ok(list) => format!(
            "Evolve:   {} candidate(s) (run /reflect to review/promote)",
            list.len()
        ),
        Err(err) => format!("Evolve:   ERR ({err})"),
    };
    report.push('\n');
    report.push_str(&lsp_line);
    report.push('\n');
    report.push_str(&tier_line);
    report.push('\n');
    report.push_str(&evolve_line);
}

/// Canonical lowercase label for a [`ModelTier`].
#[must_use]
pub const fn model_tier_label(tier: ModelTier) -> &'static str {
    match tier {
        ModelTier::Planner => "planner",
        ModelTier::Executor => "executor",
        ModelTier::Fast => "fast",
        ModelTier::Fallback => "fallback",
    }
}

/// Parses a `/tier <name>` argument into a [`ModelTier`].
#[must_use]
pub fn parse_model_tier(raw: &str) -> Option<ModelTier> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "planner" => Some(ModelTier::Planner),
        "executor" => Some(ModelTier::Executor),
        "fast" => Some(ModelTier::Fast),
        "fallback" => Some(ModelTier::Fallback),
        _ => None,
    }
}

fn parse_reflect_slash(rest: &str) -> Option<SlashCommand> {
    if rest.is_empty() {
        return Some(SlashCommand::Reflect);
    }
    let (action, id) = rest.split_once(char::is_whitespace)?;
    let id = id.trim();
    if id.is_empty() {
        return None;
    }
    match action.to_ascii_lowercase().as_str() {
        "promote" => Some(SlashCommand::ReflectPromote(id.to_string())),
        "rollback" => Some(SlashCommand::ReflectRollback(id.to_string())),
        _ => None,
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

fn parse_rewind_slash(rest: &str) -> SlashCommand {
    let mut preview = false;
    let mut target: Option<String> = None;
    for tok in rest.split_whitespace() {
        if tok == "--preview" || tok == "-p" {
            preview = true;
        } else if target.is_none() {
            target = Some(tok.to_string());
        }
    }
    SlashCommand::Rewind { target, preview }
}

fn parse_bg_slash(rest: &str) -> Option<SlashCommand> {
    if rest.is_empty() {
        return Some(SlashCommand::BgList);
    }
    let (action, proc_id) = rest.split_once(char::is_whitespace)?;
    let proc_id = proc_id.trim();
    if action.eq_ignore_ascii_case("stop") && !proc_id.is_empty() {
        Some(SlashCommand::BgStop(proc_id.to_string()))
    } else {
        None
    }
}

/// Formats a [`HealthySlotsResponse`] into a concise multi-line report for `/slots`.
#[must_use]
pub fn format_healthy_slots_report(resp: &HealthySlotsResponse) -> String {
    let cp_toggle = if resp.local_coprocessor_enabled {
        "enabled"
    } else {
        "disabled"
    };
    if resp.standalone_mode || !resp.online {
        let reason = resp
            .reason
            .as_deref()
            .unwrap_or(":4771 offline or not configured");
        return format!(
            "Mode: standalone_mode ({reason})\nCoprocessor: {cp_toggle} (none — offline)"
        );
    }

    let mut lines = Vec::new();
    lines.push(format!("Mode: {} (online=true)", resp.mode));

    let format_decision =
        |label: &str, dec: &soma_core::SlotHealthRoutingDecision| -> Vec<String> {
            let mut out = Vec::new();
            let healthy = if dec.healthy_slots.is_empty() {
                "(none)".to_string()
            } else {
                dec.healthy_slots
                    .iter()
                    .map(|s| {
                        let p95 = s
                            .profile
                            .as_ref()
                            .map_or_else(|| "n/a".to_string(), |p| format!("{}ms", p.p95_ms));
                        format!("{} (score={:.1}, p95={p95})", s.slot_id, s.score)
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            out.push(format!("{label} healthy: {healthy}"));
            if dec.all_degraded_fallback {
                out.push(format!("{label} fallback: {}", dec.diagnostic));
            }
            if !dec.exclusions.is_empty() {
                let excl = dec
                    .exclusions
                    .iter()
                    .map(|e| format!("{} [{}]", e.slot_id, e.reason))
                    .collect::<Vec<_>>()
                    .join("; ");
                let active_excl = if dec.exclude_slots.is_empty() {
                    "none (non-deadlocking fallback)".to_string()
                } else {
                    dec.exclude_slots.join(", ")
                };
                out.push(format!("{label} exclude_slots: {active_excl}"));
                out.push(format!("{label} bad-slot reasons: {excl}"));
            } else {
                out.push(format!("{label} exclude_slots: (none)"));
            }
            out
        };

    if let Some(ref w) = resp.writer {
        lines.extend(format_decision("Writer", w));
    }
    if let Some(ref r) = resp.readonly {
        lines.extend(format_decision("Readonly", r));
    }

    match &resp.local_coprocessor {
        Some(cp) => {
            let locality = if cp.is_lan_or_local {
                "LAN/local"
            } else {
                "non-LAN"
            };
            let p95 = cp
                .p95_ms
                .map_or_else(|| "unknown".to_string(), |ms| format!("{ms}ms"));
            lines.push(format!(
                "Coprocessor ({cp_toggle}): {} [{locality}, p95={p95}] — {}",
                cp.slot_id, cp.reason
            ));
        }
        None => {
            lines.push(format!(
                "Coprocessor ({cp_toggle}): (no healthy readonly slot available)"
            ));
        }
    }

    lines.join("\n")
}

/// Formats the latest [`BestOfNSelectionReport`] into a concise review report for `/race`.
#[must_use]
pub fn format_best_of_n_race_report(report: Option<&BestOfNSelectionReport>) -> String {
    let Some(r) = report else {
        return "(no Best-of-N race recorded in this session yet)\nRun POST /v1/sessions/{id}/race or invoke race_worktree_candidates first.".to_string();
    };

    let mut lines = Vec::new();
    lines.push(format!(
        "Verify: {} (timeout={}ms) | evaluated={} | auto_merged={}",
        r.verify_command, r.timeout_ms, r.evaluated_count, r.auto_merged
    ));

    if let Some(ref w) = r.winner {
        let code = w
            .exit_code
            .map_or_else(|| "none".to_string(), |c| c.to_string());
        let slot = w.slot_id.as_deref().unwrap_or("-");
        lines.push(format!(
            "Winner: {} | +{} -{} ({} lines) | exit_code={code} | {}ms | slot={slot}",
            w.candidate_id,
            w.added_lines,
            w.removed_lines,
            w.total_changed_lines,
            w.total_duration_ms
        ));
        lines.push(format!("  worktree: {}", w.worktree_path));
        let files_arg = if w.changed_files.is_empty() && w.untracked_files.is_empty() {
            "<owned_files...>".to_string()
        } else {
            w.changed_files
                .iter()
                .chain(w.untracked_files.iter())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
        };
        lines.push(format!(
            "Apply hint: /apply {} {} --confirm (manual confirmation required; never auto-merged)",
            w.worktree_path, files_arg
        ));
    } else {
        lines.push("Winner: (none — all candidates failed or violated boundaries)".to_string());
    }

    if r.eliminated.is_empty() {
        lines.push("Eliminated: (none)".to_string());
    } else {
        lines.push(format!("Eliminated ({}):", r.eliminated.len()));
        for e in &r.eliminated {
            let code = e
                .exit_code
                .map_or_else(|| "none".to_string(), |c| c.to_string());
            let reason = e.elimination_reason.as_deref().unwrap_or("eliminated");
            lines.push(format!(
                "  - {} | {} lines | exit_code={code} | reason: {reason}",
                e.candidate_id, e.total_changed_lines
            ));
        }
    }

    lines.join("\n")
}
