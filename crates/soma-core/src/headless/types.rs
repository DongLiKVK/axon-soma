use std::path::PathBuf;

use axon_budget::CallUsageRecord;
use axon_ops_adapter::PermissionMode;
use axon_protocol::UsageProvenance;
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::{CreatedWorktree, SessionBridge};

/// Successful turn execution (including `plan_only` dry runs).
pub const EXIT_OK: i32 = 0;

/// Turn paused because a tool call requires interactive approval.
pub const EXIT_APPROVAL_BLOCKED: i32 = 2;

/// Turn exceeded configured timeout, round limit, or budget limit.
pub const EXIT_LIMIT_EXCEEDED: i32 = 3;

/// Gateway was unconfigured (for non-`plan_only` runs) or failed during turn execution.
pub const EXIT_GATEWAY_ERROR: i32 = 4;

/// Invalid CLI arguments, missing/empty prompt, or malformed configuration.
pub const EXIT_CONFIG_ERROR: i32 = 5;

/// Default wall-clock timeout for a single headless run in seconds.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Maximum bytes read from piped stdin when combined with `-p` or used directly (128 KiB).
pub const MAX_PIPED_STDIN_BYTES: usize = 128 * 1024;

/// Output serialization format for `soma-core run`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadlessOutputFormat {
    #[default]
    Text,
    Json,
    Jsonl,
}

/// CLI arguments for `soma-core run`.
#[derive(Debug, Clone, Args)]
pub struct HeadlessRunArgs {
    /// Prompt text to execute.
    #[arg(short = 'p', long)]
    pub prompt: Option<String>,

    /// Path to a UTF-8 prompt file (`-` reads from stdin).
    #[arg(long)]
    pub prompt_file: Option<PathBuf>,

    /// Workspace root directory exposed to workspace tools.
    #[arg(long)]
    pub workspace: Option<PathBuf>,

    /// Persistent data directory for sessions, traces, and memory.
    #[arg(long, default_value = ".soma")]
    pub data_dir: PathBuf,

    /// Explicit session identifier (a UUID-based ID is generated if omitted).
    #[arg(long)]
    pub session: Option<String>,

    /// Permission mode (`plan_only`, `safe_auto`, `auto_edit`, `full_auto`, `ask_all`).
    #[arg(long)]
    pub permission_mode: Option<String>,

    /// Override the model identifier used for the session/gateway.
    #[arg(long)]
    pub model: Option<String>,

    /// Maximum automatic tool-call rounds for this turn.
    #[arg(long)]
    pub max_rounds: Option<usize>,

    /// Wall-clock timeout in seconds for the turn.
    #[arg(long, default_value = "120")]
    pub timeout_secs: Option<u64>,

    /// Output format (`text`, `json`, or `jsonl`).
    #[arg(long, value_enum, default_value_t = HeadlessOutputFormat::Text)]
    pub output_format: HeadlessOutputFormat,

    /// Disable connecting to the local `axon-rs` compute engine.
    #[arg(long)]
    pub no_engine: bool,

    /// Continue the most recently updated session stored in `--data-dir`.
    #[arg(long = "continue")]
    pub continue_latest: bool,

    /// Resume an existing persisted session by ID (fails if not found).
    #[arg(long)]
    pub resume: Option<String>,

    /// Execute inside a newly created isolated git worktree (`soma-ci/<name>`).
    #[arg(long)]
    pub worktree: Option<String>,

    /// Comma-separated allowlist of tool names permitted during this run.
    #[arg(long, value_delimiter = ',')]
    pub allowed_tools: Vec<String>,

    /// Comma-separated denylist of tool names blocked during this run.
    #[arg(long, value_delimiter = ',')]
    pub disallowed_tools: Vec<String>,

    /// Hard spending cap in USD for this run (returns exit code 3 when exceeded).
    #[arg(long)]
    pub max_budget_usd: Option<f64>,

    /// Path to a JSON Schema file used to validate the final assistant output.
    #[arg(long)]
    pub json_schema: Option<PathBuf>,
}

/// Summary of an isolated git worktree created for `soma-core run --worktree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadlessWorktreeSummary {
    pub name: String,
    pub branch: String,
    pub path: String,
    pub clean: bool,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub diff_stat: String,
    pub diff_preview: String,
}

/// Structured event emitted during a headless run (`json` / `jsonl`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeadlessEvent {
    pub event: String,
    pub timestamp_ms: u64,
    pub session_id: String,
    pub payload: serde_json::Value,
}

/// Machine-readable HarnessTax summary emitted in [`HeadlessRunReport`] and `final` events.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HarnessTaxSummary {
    pub total_rounds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_round_prompt_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_round_prefix_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_round_prefix_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_round_plan_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tool_count: Option<usize>,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_rate_pct: Option<f64>,
    pub usage_provenance: String,
    pub tool_call_count: u64,
    pub tool_failure_count: u64,
    pub wall_clock_ms: u64,
}

/// Final report returned by [`super::execute_headless_run`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeadlessRunReport {
    pub ok: bool,
    pub exit_code: i32,
    pub dry_run: bool,
    pub session_id: String,
    pub model_id: String,
    pub permission_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_tax: Option<HarnessTaxSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<HeadlessWorktreeSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_valid: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    pub events: Vec<HeadlessEvent>,
}

#[derive(Debug, Default)]
pub(super) struct CollectedTelemetry {
    pub(super) events: Vec<HeadlessEvent>,
    pub(super) approval_blocked: bool,
    pub(super) turn_failed_reason: Option<String>,
    pub(super) first_prompt_plan: Option<(u64, String)>,
    pub(super) tool_call_count: u64,
    pub(super) tool_failure_count: u64,
}

pub(super) struct ValidatedHeadlessInputs {
    pub(super) session_id: String,
    pub(super) fallback_model: String,
    pub(super) cli_permission_mode: Option<PermissionMode>,
    pub(super) timeout_secs: u64,
    pub(super) json_schema: Option<serde_json::Value>,
    pub(super) prompt: String,
}

pub(super) struct PreparedHeadlessSession {
    pub(super) bridge: SessionBridge,
    pub(super) session_id: String,
    pub(super) model_id: String,
    pub(super) permission_mode_str: String,
    pub(super) dry_run: bool,
    pub(super) fallback_provenance: Option<UsageProvenance>,
    pub(super) effective_max_rounds: Option<usize>,
    pub(super) allowed_set: Vec<String>,
    pub(super) created_worktree: Option<(String, CreatedWorktree)>,
    pub(super) prompt: String,
    pub(super) prompt_bytes: usize,
    pub(super) baseline_usage_calls: usize,
    pub(super) events: Vec<HeadlessEvent>,
    pub(super) json_schema: Option<serde_json::Value>,
    pub(super) timeout_secs: u64,
    pub(super) max_budget_usd: Option<f64>,
}

pub(super) struct HarnessTaxInput<'a> {
    pub(super) dry_run: bool,
    pub(super) prompt_bytes: usize,
    pub(super) run_calls: &'a [CallUsageRecord],
    pub(super) fallback_provenance: Option<UsageProvenance>,
    pub(super) first_prompt_plan: Option<(u64, String)>,
    pub(super) plan_fingerprint: Option<String>,
    pub(super) active_tool_count: Option<usize>,
    pub(super) tool_call_count: u64,
    pub(super) tool_failure_count: u64,
    pub(super) wall_clock_ms: u64,
}
