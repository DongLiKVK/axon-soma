//! Headless CLI runner for automated benchmarks and CI evaluation in Harness v3.

use std::fs;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axon_budget::{BudgetLimits, CallUsageRecord};
use axon_gateway::ProviderAuth;
use axon_ops_adapter::PermissionMode;
use axon_protocol::{SegmentKind, UsageProvenance};
use axon_session::RolloutEvent;
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use url::{Host, Url};
use uuid::Uuid;

use crate::config::load_effective_config_with_env;
use crate::{
    AxonEngineConfig, BridgeConfig, BridgeEvent, ConfigureGatewayRequest, CreateSessionRequest,
    DEFAULT_AXON_ENGINE_URL, GatewayApiFormat, MAX_ALLOWED_AUTO_TOOL_ROUNDS, SessionBridge,
    SomaError, SubmitTurnRequest, validate_session_id,
};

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

    /// Permission mode (`plan_only`, `safe_auto`, `auto_edit`, `ask_all`).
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

/// Final report returned by [`execute_headless_run`].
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
struct CollectedTelemetry {
    events: Vec<HeadlessEvent>,
    approval_blocked: bool,
    turn_failed_reason: Option<String>,
    first_prompt_plan: Option<(u64, String)>,
    tool_call_count: u64,
    tool_failure_count: u64,
}

fn provenance_label(provenance: UsageProvenance) -> &'static str {
    match provenance {
        UsageProvenance::RealProviderReceipt => "real_provider_receipt",
        UsageProvenance::SimulatedMockServer => "simulated_mock_server",
        UsageProvenance::EstimatedUnavailable => "estimated_unavailable",
    }
}

fn is_loopback_or_unspecified_endpoint(endpoint_url: &str) -> bool {
    let Ok(parsed) = Url::parse(endpoint_url.trim()) else {
        return false;
    };
    match parsed.host() {
        Some(Host::Domain(domain)) => {
            let lower = domain.to_ascii_lowercase();
            lower == "localhost" || lower.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified(),
        None => false,
    }
}

fn is_mock_provider_id(provider_id: &str) -> bool {
    let lower = provider_id.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "mock" | "simulated" | "offline" | "local-mock"
    ) || lower.starts_with("mock-")
        || lower.starts_with("mock_")
        || lower.starts_with("sim-")
}

/// Prevents loopback/mock gateways from ever reporting `RealProviderReceipt`.
fn enforce_honest_provenance<F>(gw: &mut axon_gateway::GatewayConfig, env_lookup: &F)
where
    F: Fn(&str) -> Option<String>,
{
    let is_mock_target = is_loopback_or_unspecified_endpoint(&gw.endpoint_url)
        || is_mock_provider_id(&gw.provider_id);
    if is_mock_target {
        gw.expected_provenance = UsageProvenance::SimulatedMockServer;
    }

    if let Some(raw) = env_lookup("SOMA_USAGE_PROVENANCE") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "simulated_mock_server" => {
                gw.expected_provenance = UsageProvenance::SimulatedMockServer;
            }
            "estimated_unavailable" => {
                gw.expected_provenance = UsageProvenance::EstimatedUnavailable;
            }
            "real_provider_receipt" if !is_mock_target => {
                gw.expected_provenance = UsageProvenance::RealProviderReceipt;
            }
            _ => {}
        }
    }
}

fn aggregate_usage_provenance(
    dry_run: bool,
    run_calls: &[CallUsageRecord],
    fallback_provenance: Option<UsageProvenance>,
) -> String {
    if dry_run {
        return "plan_only".to_string();
    }
    if !run_calls.is_empty() {
        if run_calls
            .iter()
            .any(|c| c.provenance == UsageProvenance::SimulatedMockServer)
        {
            return "simulated_mock_server".to_string();
        }
        if run_calls
            .iter()
            .any(|c| c.provenance == UsageProvenance::EstimatedUnavailable)
        {
            return "estimated_unavailable".to_string();
        }
        return "real_provider_receipt".to_string();
    }
    fallback_provenance
        .map(|p| provenance_label(p).to_string())
        .unwrap_or_else(|| "none".to_string())
}

#[allow(clippy::too_many_arguments)]
fn build_harness_tax_summary(
    dry_run: bool,
    prompt_bytes: usize,
    run_calls: &[CallUsageRecord],
    fallback_provenance: Option<UsageProvenance>,
    first_prompt_plan: Option<(u64, String)>,
    plan_fingerprint: Option<String>,
    active_tool_count: Option<usize>,
    tool_call_count: u64,
    tool_failure_count: u64,
    wall_clock_ms: u64,
) -> HarnessTaxSummary {
    let input_tokens: u64 = run_calls.iter().filter_map(|c| c.input_tokens).sum();
    let cached_tokens: u64 = run_calls.iter().filter_map(|c| c.cached_input_tokens).sum();
    let output_tokens: u64 = run_calls.iter().filter_map(|c| c.output_tokens).sum();
    let cache_hit_rate_pct = if input_tokens > 0 {
        Some((cached_tokens as f64 / input_tokens as f64) * 100.0)
    } else {
        None
    };
    let (first_round_prefix_bytes, first_round_prefix_sha256) = match first_prompt_plan {
        Some((bytes, sha)) => (Some(bytes), Some(sha)),
        None => (None, None),
    };
    let first_round_prompt_bytes =
        first_round_prefix_bytes.map(|pb| pb.saturating_add(prompt_bytes as u64));

    HarnessTaxSummary {
        total_rounds: run_calls.len() as u64,
        first_round_prompt_bytes,
        first_round_prefix_bytes,
        first_round_prefix_sha256,
        first_round_plan_fingerprint: plan_fingerprint,
        active_tool_count,
        input_tokens,
        cached_tokens,
        output_tokens,
        cache_hit_rate_pct,
        usage_provenance: aggregate_usage_provenance(dry_run, run_calls, fallback_provenance),
        tool_call_count,
        tool_failure_count,
        wall_clock_ms,
    }
}

fn last_assistant_has_unexecuted_tool_calls(bridge: &SessionBridge, session_id: &str) -> bool {
    let Ok(detail) = bridge.resume_session(session_id) else {
        return false;
    };
    for rec in detail.records.iter().rev() {
        if let RolloutEvent::TurnAppended { segments, .. } = &rec.event {
            return segments.last().is_some_and(|seg| {
                seg.kind == SegmentKind::AssistantMessage && !seg.tool_calls.is_empty()
            });
        }
    }
    false
}

fn empty_error_harness_tax(wall_clock_ms: u64, usage_provenance: &str) -> HarnessTaxSummary {
    HarnessTaxSummary {
        usage_provenance: usage_provenance.to_string(),
        wall_clock_ms,
        ..HarnessTaxSummary::default()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn make_event(session_id: &str, event: &str, payload: serde_json::Value) -> HeadlessEvent {
    HeadlessEvent {
        event: event.to_string(),
        timestamp_ms: now_ms(),
        session_id: session_id.to_string(),
        payload,
    }
}

fn build_error_report(
    exit_code: i32,
    session_id: String,
    model_id: String,
    permission_mode: String,
    error: String,
    mut events: Vec<HeadlessEvent>,
    harness_tax: HarnessTaxSummary,
) -> HeadlessRunReport {
    events.push(make_event(
        &session_id,
        "final",
        serde_json::json!({
            "ok": false,
            "exit_code": exit_code,
            "dry_run": false,
            "error": error,
            "harness_tax": harness_tax,
        }),
    ));
    HeadlessRunReport {
        ok: false,
        exit_code,
        dry_run: false,
        session_id,
        model_id,
        permission_mode,
        output_text: None,
        error: Some(error),
        harness_tax: Some(harness_tax),
        worktree: None,
        schema_valid: None,
        estimated_cost_usd: None,
        events,
    }
}

/// Resolves the prompt from `--prompt`, `--prompt-file` (`-` reads stdin), and optional piped stdin.
///
/// When both `--prompt` and non-empty piped stdin are provided, stdin is wrapped inside a bounded
/// `<piped_stdin_context>` block ahead of the prompt text.
pub fn resolve_prompt_with_piped_stdin(
    args: &HeadlessRunArgs,
    piped_stdin: Option<&str>,
) -> Result<String, String> {
    if args.prompt.is_some() && args.prompt_file.is_some() {
        return Err("cannot specify both --prompt and --prompt-file".to_string());
    }

    if let Some(ref prompt) = args.prompt {
        if prompt.trim().is_empty() {
            return Err("prompt must not be empty".to_string());
        }
        if let Some(raw_stdin) = piped_stdin.filter(|s| !s.trim().is_empty()) {
            let (bounded, truncated) = truncate_utf8_bytes(raw_stdin, MAX_PIPED_STDIN_BYTES);
            return Ok(format!(
                "<piped_stdin_context bytes=\"{}\" truncated=\"{truncated}\">\n{bounded}\n</piped_stdin_context>\n\n{prompt}",
                raw_stdin.len()
            ));
        }
        return Ok(prompt.clone());
    }

    if let Some(ref path) = args.prompt_file {
        let content = if path == Path::new("-") {
            match piped_stdin {
                Some(text) => text.to_string(),
                None => {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|err| format!("failed to read prompt from stdin: {err}"))?;
                    buf
                }
            }
        } else {
            fs::read_to_string(path)
                .map_err(|err| format!("failed to read prompt file '{}': {err}", path.display()))?
        };

        if content.trim().is_empty() {
            return Err(format!(
                "prompt from '{}' must not be empty",
                path.display()
            ));
        }
        return Ok(content);
    }

    if let Some(raw_stdin) = piped_stdin.filter(|s| !s.trim().is_empty()) {
        let (bounded, _) = truncate_utf8_bytes(raw_stdin, MAX_PIPED_STDIN_BYTES);
        return Ok(bounded);
    }

    Err(
        "missing prompt: specify --prompt <TEXT>, --prompt-file <PATH|->, or pipe stdin"
            .to_string(),
    )
}

/// Resolves the prompt from `--prompt` or `--prompt-file` (`-` reads stdin).
///
/// Rejects missing, conflicting, unreadable, or empty/whitespace-only prompts.
pub fn resolve_prompt(args: &HeadlessRunArgs, stdin_text: Option<&str>) -> Result<String, String> {
    resolve_prompt_with_piped_stdin(args, stdin_text)
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

fn read_piped_stdin_if_available(args: &HeadlessRunArgs) -> Option<String> {
    if args.prompt_file.is_some() {
        return None;
    }
    if std::io::stdin().is_terminal() {
        return None;
    }
    // When `-p` is already supplied, probe briefly for a piped stream on a detached thread so an
    // inherited non-TTY idle pipe (common under CI/test runners without stdin=DEVNULL) cannot hang.
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut chunk = [0u8; 4096];
        loop {
            match stdin.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(chunk[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let first_wait = if args.prompt.is_some() {
        Duration::from_millis(200)
    } else {
        Duration::from_secs(10)
    };
    let Ok(first) = rx.recv_timeout(first_wait) else {
        return None;
    };
    let mut buf = first;
    let deadline = Instant::now() + Duration::from_secs(5);
    while buf.len() <= MAX_PIPED_STDIN_BYTES {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining) {
            Ok(part) => {
                let take = part.len().min((MAX_PIPED_STDIN_BYTES + 1) - buf.len());
                buf.extend_from_slice(&part[..take]);
                if take < part.len() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if buf.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&buf).to_string())
    }
}

fn validate_worktree_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty()
        || name.starts_with('-')
        || name.contains("..")
        || name.contains('\\')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
    {
        return Err(format!(
            "invalid --worktree name '{raw}': use [A-Za-z0-9._/-], no '..' or leading '-'"
        ));
    }
    Ok(name.to_string())
}

fn find_latest_session_id(data_dir: &Path) -> Result<String, String> {
    let sessions_dir = data_dir.join("sessions");
    let entries = fs::read_dir(&sessions_dir).map_err(|_| {
        format!(
            "no sessions directory found at '{}'",
            sessions_dir.display()
        )
    })?;
    let mut latest: Option<(SystemTime, String)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        if latest.as_ref().is_none_or(|(t, _)| mtime >= *t) {
            latest = Some((mtime, stem.to_string()));
        }
    }
    latest
        .map(|(_, id)| id)
        .ok_or_else(|| "no existing sessions found to --continue".to_string())
}

/// Executes a headless run using process environment variables and the default user config path.
pub async fn execute_headless_run(args: HeadlessRunArgs) -> HeadlessRunReport {
    let user_cfg = crate::config::default_user_config_path();
    let piped = read_piped_stdin_if_available(&args);
    execute_headless_run_with_env_and_stdin(args, user_cfg.as_deref(), piped.as_deref(), |k| {
        std::env::var(k).ok()
    })
    .await
}

/// Executes a headless run with an injectable environment lookup and user config path.
///
/// Used by deterministic tests so host environment variables cannot leak into test runs.
pub async fn execute_headless_run_with_env<F>(
    args: HeadlessRunArgs,
    user_config_path: Option<&Path>,
    env_lookup: F,
) -> HeadlessRunReport
where
    F: Fn(&str) -> Option<String>,
{
    execute_headless_run_with_env_and_stdin(args, user_config_path, None, env_lookup).await
}

/// Executes a headless run with injectable user config path, piped stdin text, and env lookup.
pub async fn execute_headless_run_with_env_and_stdin<F>(
    args: HeadlessRunArgs,
    user_config_path: Option<&Path>,
    piped_stdin: Option<&str>,
    env_lookup: F,
) -> HeadlessRunReport
where
    F: Fn(&str) -> Option<String>,
{
    let started = Instant::now();
    let fallback_model = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unconfigured")
        .to_string();
    let mode_label = args
        .permission_mode
        .clone()
        .unwrap_or_else(|| PermissionMode::SafeAuto.as_str().to_string());

    // Validate mutually exclusive session selection flags.
    let explicit_selectors = usize::from(args.continue_latest)
        + usize::from(args.resume.is_some())
        + usize::from(args.session.is_some());
    if explicit_selectors > 1 {
        return build_error_report(
            EXIT_CONFIG_ERROR,
            "invalid".to_string(),
            fallback_model,
            mode_label,
            "cannot combine --continue, --resume, and --session".to_string(),
            Vec::new(),
            empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
        );
    }

    let (session_id, must_exist) = if args.continue_latest {
        match find_latest_session_id(&args.data_dir) {
            Ok(id) => (id, true),
            Err(err) => {
                return build_error_report(
                    EXIT_CONFIG_ERROR,
                    "continue".to_string(),
                    fallback_model,
                    mode_label,
                    err,
                    Vec::new(),
                    empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
                );
            }
        }
    } else if let Some(ref resume_id) = args.resume {
        (resume_id.clone(), true)
    } else {
        (
            args.session
                .clone()
                .unwrap_or_else(|| format!("headless-{}", Uuid::new_v4())),
            false,
        )
    };

    if let Err(err) = validate_session_id(&session_id) {
        return build_error_report(
            EXIT_CONFIG_ERROR,
            session_id,
            fallback_model,
            args.permission_mode
                .clone()
                .unwrap_or_else(|| PermissionMode::SafeAuto.as_str().to_string()),
            err.to_string(),
            Vec::new(),
            empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
        );
    }

    let cli_permission_mode = match args.permission_mode.as_deref() {
        Some(raw) => match PermissionMode::parse_str(raw) {
            Some(mode) => Some(mode),
            None => {
                return build_error_report(
                    EXIT_CONFIG_ERROR,
                    session_id,
                    fallback_model,
                    raw.to_string(),
                    format!(
                        "invalid --permission-mode '{raw}': expected one of plan_only, safe_auto, auto_edit, ask_all"
                    ),
                    Vec::new(),
                    empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
                );
            }
        },
        None => None,
    };

    if let Some(rounds) = args.max_rounds
        && (rounds == 0 || rounds > MAX_ALLOWED_AUTO_TOOL_ROUNDS)
    {
        return build_error_report(
            EXIT_CONFIG_ERROR,
            session_id,
            fallback_model,
            cli_permission_mode
                .unwrap_or(PermissionMode::SafeAuto)
                .as_str()
                .to_string(),
            format!(
                "--max-rounds must be between 1 and {MAX_ALLOWED_AUTO_TOOL_ROUNDS}, got {rounds}"
            ),
            Vec::new(),
            empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
        );
    }

    let timeout_secs = args.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
    if timeout_secs == 0 {
        return build_error_report(
            EXIT_CONFIG_ERROR,
            session_id,
            fallback_model,
            cli_permission_mode
                .unwrap_or(PermissionMode::SafeAuto)
                .as_str()
                .to_string(),
            "--timeout-secs must be greater than 0".to_string(),
            Vec::new(),
            empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
        );
    }

    if let Some(budget_usd) = args.max_budget_usd
        && (!budget_usd.is_finite() || budget_usd <= 0.0)
    {
        return build_error_report(
            EXIT_CONFIG_ERROR,
            session_id,
            fallback_model,
            cli_permission_mode
                .unwrap_or(PermissionMode::SafeAuto)
                .as_str()
                .to_string(),
            format!("--max-budget-usd must be a positive finite number, got {budget_usd}"),
            Vec::new(),
            empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
        );
    }

    let json_schema = match args.json_schema.as_deref() {
        Some(schema_path) => {
            let raw = match fs::read_to_string(schema_path) {
                Ok(text) => text,
                Err(err) => {
                    return build_error_report(
                        EXIT_CONFIG_ERROR,
                        session_id,
                        fallback_model,
                        cli_permission_mode
                            .unwrap_or(PermissionMode::SafeAuto)
                            .as_str()
                            .to_string(),
                        format!(
                            "failed to read --json-schema '{}': {err}",
                            schema_path.display()
                        ),
                        Vec::new(),
                        empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
                    );
                }
            };
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(val) if val.is_object() => Some(val),
                Ok(_) => {
                    return build_error_report(
                        EXIT_CONFIG_ERROR,
                        session_id,
                        fallback_model,
                        cli_permission_mode
                            .unwrap_or(PermissionMode::SafeAuto)
                            .as_str()
                            .to_string(),
                        "--json-schema file must contain a top-level JSON object".to_string(),
                        Vec::new(),
                        empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
                    );
                }
                Err(err) => {
                    return build_error_report(
                        EXIT_CONFIG_ERROR,
                        session_id,
                        fallback_model,
                        cli_permission_mode
                            .unwrap_or(PermissionMode::SafeAuto)
                            .as_str()
                            .to_string(),
                        format!("invalid JSON in --json-schema file: {err}"),
                        Vec::new(),
                        empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
                    );
                }
            }
        }
        None => None,
    };

    if must_exist {
        let session_path = args
            .data_dir
            .join("sessions")
            .join(format!("{session_id}.jsonl"));
        if !session_path.is_file() {
            return build_error_report(
                EXIT_CONFIG_ERROR,
                session_id.clone(),
                fallback_model,
                cli_permission_mode
                    .unwrap_or(PermissionMode::SafeAuto)
                    .as_str()
                    .to_string(),
                format!(
                    "session '{session_id}' not found in '{}'",
                    args.data_dir.display()
                ),
                Vec::new(),
                empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
            );
        }
    }

    let mut prompt = match resolve_prompt_with_piped_stdin(&args, piped_stdin) {
        Ok(text) => text,
        Err(err) => {
            return build_error_report(
                EXIT_CONFIG_ERROR,
                session_id,
                fallback_model,
                cli_permission_mode
                    .unwrap_or(PermissionMode::SafeAuto)
                    .as_str()
                    .to_string(),
                err,
                Vec::new(),
                empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
            );
        }
    };

    let resolved = match load_effective_config_with_env(
        args.workspace.as_deref(),
        user_config_path,
        &env_lookup,
    ) {
        Ok(cfg) => cfg,
        Err(err) => {
            return build_error_report(
                EXIT_CONFIG_ERROR,
                session_id,
                fallback_model,
                cli_permission_mode
                    .unwrap_or(PermissionMode::SafeAuto)
                    .as_str()
                    .to_string(),
                format!("configuration error: {err}"),
                Vec::new(),
                empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
            );
        }
    };

    let permission_mode = cli_permission_mode
        .or(resolved.config.default_permission_mode)
        .unwrap_or(PermissionMode::SafeAuto);
    let permission_mode_str = permission_mode.as_str().to_string();

    let mut gateway_config = resolved.gateway_config.clone();
    if let Some(ref mut gw) = gateway_config {
        if let Some(model_override) = args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            gw.default_model = model_override.to_string();
        }
        enforce_honest_provenance(gw, &env_lookup);
    }

    let fallback_provenance = gateway_config.as_ref().map(|gw| gw.expected_provenance);
    let (model_id, provider_id) = match gateway_config.as_ref() {
        Some(gw) => (gw.default_model.clone(), gw.provider_id.clone()),
        None => (fallback_model, "none".to_string()),
    };

    let dry_run = if gateway_config.is_none() {
        if permission_mode == PermissionMode::PlanOnly {
            true
        } else {
            return build_error_report(
                EXIT_GATEWAY_ERROR,
                session_id,
                model_id,
                permission_mode_str,
                "no LLM gateway configured; set a provider API key or .soma/config.json, or use --permission-mode plan_only for dry-run planning".to_string(),
                Vec::new(),
                empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
            );
        }
    } else {
        false
    };
    let error_provenance_label = if dry_run {
        "plan_only"
    } else {
        fallback_provenance.map_or("none", provenance_label)
    };

    let created_worktree = if let Some(ref raw_wt_name) = args.worktree {
        let wt_name = match validate_worktree_name(raw_wt_name) {
            Ok(n) => n,
            Err(err) => {
                return build_error_report(
                    EXIT_CONFIG_ERROR,
                    session_id,
                    model_id,
                    permission_mode_str,
                    err,
                    Vec::new(),
                    empty_error_harness_tax(
                        started.elapsed().as_millis() as u64,
                        error_provenance_label,
                    ),
                );
            }
        };
        let base_ws = args
            .workspace
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| args.data_dir.clone());
        let safe_dir = wt_name.replace('/', "__");
        let target_dir = args.data_dir.join("worktrees").join(safe_dir);
        let branch_name = format!("soma-ci/{wt_name}");
        match crate::create_isolated_git_worktree(&base_ws, &target_dir, &branch_name) {
            Ok(wt) => Some((wt_name, wt)),
            Err(err) => {
                return build_error_report(
                    EXIT_CONFIG_ERROR,
                    session_id,
                    model_id,
                    permission_mode_str,
                    err.to_string(),
                    Vec::new(),
                    empty_error_harness_tax(
                        started.elapsed().as_millis() as u64,
                        error_provenance_label,
                    ),
                );
            }
        }
    } else {
        None
    };

    let effective_workspace = created_worktree
        .as_ref()
        .map(|(_, wt)| wt.worktree_path.clone())
        .or_else(|| args.workspace.clone());

    let budget_limits = BudgetLimits {
        hard_cost_micros_limit: args
            .max_budget_usd
            .and_then(axon_budget::usd_to_micros_ceil),
        ..BudgetLimits::default()
    };

    let engine = if args.no_engine {
        None
    } else {
        Some(AxonEngineConfig {
            base_url: DEFAULT_AXON_ENGINE_URL.to_string(),
            mcp_token: env_lookup("AXON_MCP_TOKEN"),
            ..AxonEngineConfig::default()
        })
    };

    let bridge = match SessionBridge::open(BridgeConfig {
        data_dir: args.data_dir.clone(),
        workspace_root: effective_workspace,
        gateway: gateway_config.clone(),
        engine,
        budget_limits,
    }) {
        Ok(bridge) => bridge,
        Err(err) => {
            return build_error_report(
                EXIT_CONFIG_ERROR,
                session_id,
                model_id,
                permission_mode_str,
                format!("failed to open session bridge: {err}"),
                Vec::new(),
                empty_error_harness_tax(
                    started.elapsed().as_millis() as u64,
                    error_provenance_label,
                ),
            );
        }
    };
    if args.no_engine {
        bridge.disable_daemon_sandbox();
    }

    let reasoning_effort = resolved
        .config
        .gateway
        .as_ref()
        .and_then(|g| g.reasoning_effort.clone());
    let thinking_budget_tokens = resolved
        .config
        .gateway
        .as_ref()
        .and_then(|g| g.thinking_budget_tokens);
    let api_format = resolved
        .gateway_api_format
        .unwrap_or(GatewayApiFormat::OpenaiCompat);
    if let Some(gw) = &gateway_config
        && (api_format != GatewayApiFormat::OpenaiCompat
            || reasoning_effort.is_some()
            || thinking_budget_tokens.is_some())
    {
        let api_key = match &gw.auth {
            ProviderAuth::Bearer(secret) => Some(secret.clone()),
            ProviderAuth::None => None,
        };
        if let Err(err) = bridge.configure_gateway(ConfigureGatewayRequest {
            clear: false,
            provider_id: Some(gw.provider_id.clone()),
            endpoint_url: Some(gw.endpoint_url.clone()),
            default_model: Some(gw.default_model.clone()),
            api_format,
            api_key,
            api_key_env: None,
            timeout_ms: Some(gw.timeout_ms),
            expected_provenance: Some(gw.expected_provenance),
            reasoning_effort,
            thinking_budget_tokens,
        }) {
            return build_error_report(
                EXIT_CONFIG_ERROR,
                session_id,
                model_id,
                permission_mode_str,
                format!("failed to configure gateway format: {err}"),
                Vec::new(),
                empty_error_harness_tax(
                    started.elapsed().as_millis() as u64,
                    error_provenance_label,
                ),
            );
        }
    }

    let effective_max_rounds = args.max_rounds.or(resolved.config.max_auto_tool_rounds);
    if let Some(rounds) = effective_max_rounds {
        bridge.set_max_auto_tool_rounds(rounds);
    }
    bridge.set_tool_loading_mode(resolved.config.tool_loading_mode);

    // Apply --allowed-tools / --disallowed-tools strictly through WorkspacePermissionRules.
    let allowed_set: Vec<String> = args
        .allowed_tools
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let disallowed_set: Vec<String> = args
        .disallowed_tools
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !allowed_set.is_empty() || !disallowed_set.is_empty() {
        let mut rules = bridge.permission_rules();
        for t in &disallowed_set {
            if !rules.deny_tools.iter().any(|d| d == t) {
                rules.deny_tools.push(t.clone());
            }
        }
        if !allowed_set.is_empty()
            && let Ok(overview) = bridge.tools_overview()
        {
            for tool in overview.tools {
                if !allowed_set.iter().any(|a| a == &tool.name)
                    && !rules.deny_tools.iter().any(|d| d == &tool.name)
                {
                    rules.deny_tools.push(tool.name);
                }
            }
        }
        bridge.apply_runtime_permission_rules(rules);
    }

    if let Some(ref schema) = json_schema
        && !dry_run
    {
        let schema_str = serde_json::to_string(schema).unwrap_or_default();
        prompt.push_str(&format!(
            "\n\nRespond with ONLY valid JSON matching this JSON Schema:\n{schema_str}"
        ));
    }

    let create_res = bridge.create_session(CreateSessionRequest {
        session_id: session_id.clone(),
        model_id: model_id.clone(),
        provider_id,
        timestamp_ms: now_ms(),
    });
    match create_res {
        Ok(_) => {}
        Err(SomaError::SessionAlreadyExists(_)) => {
            if let Err(err) = bridge.resume_session(&session_id) {
                return build_error_report(
                    EXIT_CONFIG_ERROR,
                    session_id,
                    model_id,
                    permission_mode_str,
                    format!("failed to resume existing session: {err}"),
                    Vec::new(),
                    empty_error_harness_tax(
                        started.elapsed().as_millis() as u64,
                        error_provenance_label,
                    ),
                );
            }
        }
        Err(err) => {
            return build_error_report(
                EXIT_CONFIG_ERROR,
                session_id,
                model_id,
                permission_mode_str,
                format!("failed to create session: {err}"),
                Vec::new(),
                empty_error_harness_tax(
                    started.elapsed().as_millis() as u64,
                    error_provenance_label,
                ),
            );
        }
    }

    if let Err(err) = bridge.set_permission_mode(&session_id, permission_mode) {
        return build_error_report(
            EXIT_CONFIG_ERROR,
            session_id,
            model_id,
            permission_mode_str,
            format!("failed to set permission mode: {err}"),
            Vec::new(),
            empty_error_harness_tax(started.elapsed().as_millis() as u64, error_provenance_label),
        );
    }

    let baseline_usage_calls = bridge
        .usage_calls(&session_id)
        .map(|u| u.calls.len())
        .unwrap_or(0);
    let prompt_bytes = prompt.len();
    let mut events = vec![make_event(
        &session_id,
        "turn_start",
        serde_json::json!({
            "dry_run": dry_run,
            "model_id": model_id,
            "permission_mode": permission_mode_str,
            "prompt_bytes": prompt_bytes,
        }),
    )];

    let mut rx = bridge.subscribe();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let target_session = session_id.clone();
    let collector = tokio::spawn(async move {
        let mut telemetry = CollectedTelemetry::default();
        loop {
            tokio::select! {
                recv = rx.recv() => {
                    match recv {
                        Ok(ev) => {
                            if ev.session_id() == target_session {
                                map_bridge_event(ev, &mut telemetry);
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = &mut stop_rx => {
                    while let Ok(ev) = rx.try_recv() {
                        if ev.session_id() == target_session {
                            map_bridge_event(ev, &mut telemetry);
                        }
                    }
                    break;
                }
            }
        }
        telemetry
    });

    let turn_req = SubmitTurnRequest {
        content: prompt,
        requested_tool_names: allowed_set.clone(),
        memory_query: None,
        dry_run,
        stream: false,
        max_tool_rounds: effective_max_rounds,
        attachment_ids: Vec::new(),
        timestamp_ms: now_ms(),
    };

    let turn_deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let turn_result = tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        bridge.submit_turn_with_deadline(&session_id, turn_req, Some(turn_deadline)),
    )
    .await;

    if turn_result.is_err() {
        let _ = bridge.cancel_turn(&session_id);
    }

    let _ = stop_tx.send(());
    let telemetry = collector.await.unwrap_or_default();
    events.extend(telemetry.events);

    let all_usage_calls = bridge
        .usage_calls(&session_id)
        .map(|u| u.calls)
        .unwrap_or_default();
    let run_calls = if baseline_usage_calls <= all_usage_calls.len() {
        &all_usage_calls[baseline_usage_calls..]
    } else {
        &[]
    };
    let wall_clock_ms = started.elapsed().as_millis() as u64;
    let worktree_summary = created_worktree.as_ref().and_then(|(name, wt)| {
        crate::inspect_worktree_diff(&wt.worktree_path, Some(wt.branch.clone()), &[])
            .ok()
            .map(|rev| HeadlessWorktreeSummary {
                name: name.clone(),
                branch: wt.branch.clone(),
                path: rev.worktree_path,
                clean: rev.clean,
                changed_files: rev.changed_files,
                diff_stat: rev.diff_stat,
                diff_preview: rev.diff_preview,
            })
    });
    let total_estimated_cost_usd: f64 = run_calls.iter().filter_map(|c| c.estimated_cost_usd).sum();
    let estimated_cost_opt = (!run_calls.is_empty() && total_estimated_cost_usd > 0.0)
        .then_some(total_estimated_cost_usd);
    // For --max-budget-usd enforcement on simulated/mock CI runs where honest provenance omits
    // real billed USD, compute a separate guard-only estimate without spoofing provenance or
    // `estimated_cost_usd`.
    let pricing_catalog = axon_budget::ModelPricingCatalog::builtin();
    let budget_guard_cost_usd: f64 = run_calls
        .iter()
        .map(|c| {
            c.estimated_cost_usd
                .or_else(|| {
                    pricing_catalog.lookup(&c.model_id).map(|entry| {
                        let t = axon_budget::EffectiveBilledTokens::from_call_record(c);
                        (t.uncached_input_tokens as f64 / 1_000_000.0) * entry.input_per_1m
                            + (t.cached_input_tokens as f64 / 1_000_000.0)
                                * entry.cached_input_per_1m
                            + (t.cache_write_tokens as f64 / 1_000_000.0) * entry.cache_write_per_1m
                            + (t.output_tokens as f64 / 1_000_000.0) * entry.output_per_1m
                    })
                })
                .unwrap_or(0.0)
        })
        .sum();

    match turn_result {
        Err(_) => {
            let harness_tax = build_harness_tax_summary(
                dry_run,
                prompt_bytes,
                run_calls,
                fallback_provenance,
                telemetry.first_prompt_plan,
                None,
                None,
                telemetry.tool_call_count,
                telemetry.tool_failure_count,
                wall_clock_ms,
            );
            build_error_report(
                EXIT_LIMIT_EXCEEDED,
                session_id,
                model_id,
                permission_mode_str,
                format!("turn timed out after {timeout_secs}s"),
                events,
                harness_tax,
            )
        }
        Ok(Err(err)) => {
            let exit_code = classify_turn_error(&err);
            let harness_tax = build_harness_tax_summary(
                dry_run,
                prompt_bytes,
                run_calls,
                fallback_provenance,
                telemetry.first_prompt_plan,
                None,
                None,
                telemetry.tool_call_count,
                telemetry.tool_failure_count,
                wall_clock_ms,
            );
            build_error_report(
                exit_code,
                session_id,
                model_id,
                permission_mode_str,
                err.to_string(),
                events,
                harness_tax,
            )
        }
        Ok(Ok(outcome)) => {
            let plan_fp = Some(outcome.plan.plan_fingerprint.clone());
            let active_tools = Some(outcome.plan.active_tools.len());
            let first_plan = telemetry.first_prompt_plan.or_else(|| {
                Some((
                    outcome.plan.prefix_bytes,
                    outcome.plan.prefix_sha256.clone(),
                ))
            });
            let harness_tax = build_harness_tax_summary(
                dry_run,
                prompt_bytes,
                run_calls,
                fallback_provenance,
                first_plan,
                plan_fp,
                active_tools,
                telemetry.tool_call_count,
                telemetry.tool_failure_count,
                wall_clock_ms,
            );

            let pending_approvals = bridge.list_approvals(&session_id).unwrap_or_default();
            if telemetry.approval_blocked || !pending_approvals.is_empty() {
                let err_msg = format!(
                    "turn blocked awaiting approval ({} pending approval(s))",
                    pending_approvals.len().max(1)
                );
                events.push(make_event(
                    &session_id,
                    "final",
                    serde_json::json!({
                        "ok": false,
                        "exit_code": EXIT_APPROVAL_BLOCKED,
                        "dry_run": dry_run,
                        "pending_approvals": pending_approvals.len(),
                        "error": err_msg,
                        "harness_tax": harness_tax,
                    }),
                ));
                return HeadlessRunReport {
                    ok: false,
                    exit_code: EXIT_APPROVAL_BLOCKED,
                    dry_run,
                    session_id,
                    model_id,
                    permission_mode: permission_mode_str,
                    output_text: outcome.output_text,
                    error: Some(err_msg),
                    harness_tax: Some(harness_tax),
                    worktree: worktree_summary,
                    schema_valid: None,
                    estimated_cost_usd: estimated_cost_opt,
                    events,
                };
            }

            if let Some(reason) = telemetry.turn_failed_reason {
                let exit_code = classify_error_message(&reason);
                return build_error_report(
                    exit_code,
                    session_id,
                    model_id,
                    permission_mode_str,
                    reason,
                    events,
                    harness_tax,
                );
            }

            if !dry_run && last_assistant_has_unexecuted_tool_calls(&bridge, &session_id) {
                let limit = effective_max_rounds.unwrap_or(crate::DEFAULT_MAX_AUTO_TOOL_ROUNDS);
                return build_error_report(
                    EXIT_LIMIT_EXCEEDED,
                    session_id,
                    model_id,
                    permission_mode_str,
                    format!("turn exceeded max tool rounds limit ({limit})"),
                    events,
                    harness_tax,
                );
            }

            if dry_run {
                let plan = &outcome.plan;
                let summary_text = outcome.output_text.unwrap_or_else(|| {
                    format!(
                        "dry-run prompt plan ready (plan_id={}, prefix_bytes={}, stable_segments={}, active_tools={})",
                        plan.plan_id,
                        plan.prefix_bytes,
                        plan.stable_prefix_segments.len(),
                        plan.active_tools.len()
                    )
                });
                events.push(make_event(
                    &session_id,
                    "final",
                    serde_json::json!({
                        "ok": true,
                        "exit_code": EXIT_OK,
                        "dry_run": true,
                        "turn_index": outcome.turn_index,
                        "plan": {
                            "plan_id": plan.plan_id.to_string(),
                            "prefix_sha256": plan.prefix_sha256,
                            "prefix_bytes": plan.prefix_bytes,
                            "plan_fingerprint": plan.plan_fingerprint,
                            "stable_prefix_segments": plan.stable_prefix_segments.len(),
                            "dynamic_suffix_segments": plan.dynamic_suffix_segments.len(),
                            "active_tools": plan.active_tools.len(),
                        },
                        "compacted": outcome.compacted,
                        "output_text": summary_text,
                        "harness_tax": harness_tax,
                        "worktree": worktree_summary,
                    }),
                ));
                return HeadlessRunReport {
                    ok: true,
                    exit_code: EXIT_OK,
                    dry_run: true,
                    session_id,
                    model_id,
                    permission_mode: permission_mode_str,
                    output_text: Some(summary_text),
                    error: None,
                    harness_tax: Some(harness_tax),
                    worktree: worktree_summary,
                    schema_valid: None,
                    estimated_cost_usd: estimated_cost_opt,
                    events,
                };
            }

            // Deterministic --max-budget-usd enforcement (exit code 3).
            if let Some(max_usd) = args.max_budget_usd
                && budget_guard_cost_usd > max_usd
            {
                let err_msg = format!(
                    "budget exceeded: estimated cost ${budget_guard_cost_usd:.6} > --max-budget-usd ${max_usd:.6}"
                );
                let mut rep = build_error_report(
                    EXIT_LIMIT_EXCEEDED,
                    session_id,
                    model_id,
                    permission_mode_str,
                    err_msg,
                    events,
                    harness_tax,
                );
                rep.output_text = outcome.output_text;
                rep.worktree = worktree_summary;
                rep.estimated_cost_usd = estimated_cost_opt;
                return rep;
            }

            // Deterministic --json-schema validation on final output.
            let schema_valid = if let Some(ref schema) = json_schema {
                let text = outcome.output_text.as_deref().unwrap_or("");
                match crate::json_schema::extract_json_value(text) {
                    Ok(val) => {
                        let errs = crate::json_schema::validate_json_schema(schema, &val);
                        if errs.is_empty() {
                            Some(true)
                        } else {
                            let err_msg = format!(
                                "output failed --json-schema validation: {}",
                                errs.join("; ")
                            );
                            let mut rep = build_error_report(
                                EXIT_GATEWAY_ERROR,
                                session_id,
                                model_id,
                                permission_mode_str,
                                err_msg,
                                events,
                                harness_tax,
                            );
                            rep.output_text = outcome.output_text;
                            rep.worktree = worktree_summary;
                            rep.schema_valid = Some(false);
                            rep.estimated_cost_usd = estimated_cost_opt;
                            return rep;
                        }
                    }
                    Err(err) => {
                        let mut rep = build_error_report(
                            EXIT_GATEWAY_ERROR,
                            session_id,
                            model_id,
                            permission_mode_str,
                            format!("output failed --json-schema extraction: {err}"),
                            events,
                            harness_tax,
                        );
                        rep.output_text = outcome.output_text;
                        rep.worktree = worktree_summary;
                        rep.schema_valid = Some(false);
                        rep.estimated_cost_usd = estimated_cost_opt;
                        return rep;
                    }
                }
            } else {
                None
            };

            events.push(make_event(
                &session_id,
                "final",
                serde_json::json!({
                    "ok": true,
                    "exit_code": EXIT_OK,
                    "dry_run": false,
                    "turn_index": outcome.turn_index,
                    "plan_id": outcome.plan.plan_id.to_string(),
                    "compacted": outcome.compacted,
                    "output_text": outcome.output_text,
                    "usage": outcome.usage,
                    "harness_tax": harness_tax,
                    "worktree": worktree_summary,
                    "schema_valid": schema_valid,
                    "estimated_cost_usd": estimated_cost_opt,
                }),
            ));
            HeadlessRunReport {
                ok: true,
                exit_code: EXIT_OK,
                dry_run: false,
                session_id,
                model_id,
                permission_mode: permission_mode_str,
                output_text: outcome.output_text,
                error: None,
                harness_tax: Some(harness_tax),
                worktree: worktree_summary,
                schema_valid,
                estimated_cost_usd: estimated_cost_opt,
                events,
            }
        }
    }
}

fn classify_error_message(message: &str) -> i32 {
    let lower = message.to_ascii_lowercase();
    if lower.contains("max tool rounds")
        || lower.contains("round limit")
        || lower.contains("max_tool_rounds")
        || lower.contains("tool rounds")
        || lower.contains("doom loop")
        || lower.contains("doom-loop")
        || lower.contains("repeated identical")
        || lower.contains("budget")
    {
        EXIT_LIMIT_EXCEEDED
    } else {
        EXIT_GATEWAY_ERROR
    }
}

fn classify_turn_error(err: &SomaError) -> i32 {
    if matches!(err, SomaError::Budget(_)) {
        return EXIT_LIMIT_EXCEEDED;
    }
    classify_error_message(&err.to_string())
}

fn map_bridge_event(event: BridgeEvent, telemetry: &mut CollectedTelemetry) {
    match event {
        BridgeEvent::PromptPlanned {
            session_id,
            turn_index,
            plan_id,
            prefix_sha256,
            prefix_bytes,
            compacted,
            folded_segments,
        } => {
            if telemetry.first_prompt_plan.is_none() {
                telemetry.first_prompt_plan = Some((prefix_bytes, prefix_sha256.clone()));
            }
            telemetry.events.push(make_event(
                &session_id,
                "prompt_plan",
                serde_json::json!({
                    "turn_index": turn_index,
                    "plan_id": plan_id.to_string(),
                    "prefix_sha256": prefix_sha256,
                    "prefix_bytes": prefix_bytes,
                    "compacted": compacted,
                    "folded_segments": folded_segments,
                }),
            ));
        }
        BridgeEvent::ToolCallProposed {
            session_id,
            call_id,
            tool_name,
            access_mode,
            arguments_preview,
        } => {
            telemetry.events.push(make_event(
                &session_id,
                "tool_call",
                serde_json::json!({
                    "call_id": call_id,
                    "tool_name": tool_name,
                    "access_mode": access_mode,
                    "arguments_preview": arguments_preview,
                }),
            ));
        }
        BridgeEvent::ToolCallFinished {
            session_id,
            call_id,
            tool_name,
            ok,
            output_preview,
            offloaded_handle,
            unified_diff,
            sandbox_probe,
        } => {
            telemetry.tool_call_count += 1;
            if !ok {
                telemetry.tool_failure_count += 1;
            }
            telemetry.events.push(make_event(
                &session_id,
                "tool_result",
                serde_json::json!({
                    "call_id": call_id,
                    "tool_name": tool_name,
                    "ok": ok,
                    "output_preview": output_preview,
                    "offloaded_handle": offloaded_handle,
                    "has_diff": unified_diff.is_some(),
                    "sandbox_probe": sandbox_probe,
                }),
            ));
        }
        BridgeEvent::CallUsageRecorded { session_id, record } => {
            telemetry.events.push(make_event(
                &session_id,
                "usage_call",
                serde_json::to_value(record).unwrap_or(serde_json::Value::Null),
            ));
        }
        BridgeEvent::CompactionStarted {
            session_id,
            compaction_id,
            turn_index,
            trigger_reason,
        } => {
            telemetry.events.push(make_event(
                &session_id,
                "compaction",
                serde_json::json!({
                    "phase": "started",
                    "compaction_id": compaction_id,
                    "turn_index": turn_index,
                    "trigger_reason": trigger_reason,
                }),
            ));
        }
        BridgeEvent::CompactionFinished {
            session_id,
            compaction_id,
            turn_index,
            status,
            fold_id,
            detail,
        } => {
            telemetry.events.push(make_event(
                &session_id,
                "compaction",
                serde_json::json!({
                    "phase": "finished",
                    "compaction_id": compaction_id,
                    "turn_index": turn_index,
                    "status": status,
                    "fold_id": fold_id,
                    "detail": detail,
                }),
            ));
        }
        BridgeEvent::ApprovalRequested { .. } => {
            telemetry.approval_blocked = true;
        }
        BridgeEvent::TurnCompleted {
            session_id,
            turn_index,
            usage,
            ..
        } => {
            telemetry.events.push(make_event(
                &session_id,
                "turn_round_completed",
                serde_json::json!({
                    "turn_index": turn_index,
                    "usage": usage,
                }),
            ));
        }
        BridgeEvent::TurnFailed {
            session_id,
            turn_index,
            error,
        } => {
            telemetry.turn_failed_reason = Some(error.clone());
            telemetry.events.push(make_event(
                &session_id,
                "turn_failed",
                serde_json::json!({
                    "turn_index": turn_index,
                    "error": error,
                }),
            ));
        }
        _ => {}
    }
}

/// Formats a [`HeadlessRunReport`] according to the requested [`HeadlessOutputFormat`].
#[must_use]
pub fn format_report(report: &HeadlessRunReport, format: HeadlessOutputFormat) -> String {
    match format {
        HeadlessOutputFormat::Text => {
            if report.ok {
                report.output_text.clone().unwrap_or_else(|| {
                    format!(
                        "ok (session={}, exit_code={})",
                        report.session_id, report.exit_code
                    )
                })
            } else {
                format!(
                    "error (exit_code={}): {}",
                    report.exit_code,
                    report.error.as_deref().unwrap_or("unknown error")
                )
            }
        }
        HeadlessOutputFormat::Json => serde_json::to_string_pretty(report).unwrap_or_else(|err| {
            format!(r#"{{"ok":false,"exit_code":{EXIT_CONFIG_ERROR},"error":"{err}"}}"#)
        }),
        HeadlessOutputFormat::Jsonl => report
            .events
            .iter()
            .filter_map(|ev| serde_json::to_string(ev).ok())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    fn empty_env(_key: &str) -> Option<String> {
        None
    }

    fn base_args(tmp: &tempfile::TempDir) -> HeadlessRunArgs {
        HeadlessRunArgs {
            prompt: None,
            prompt_file: None,
            workspace: Some(tmp.path().join("workspace")),
            data_dir: tmp.path().join("data"),
            session: Some("test-session".to_string()),
            permission_mode: None,
            model: None,
            max_rounds: None,
            timeout_secs: Some(30),
            output_format: HeadlessOutputFormat::Json,
            no_engine: true,
            continue_latest: false,
            resume: None,
            worktree: None,
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            max_budget_usd: None,
            json_schema: None,
        }
    }

    #[tokio::test]
    async fn missing_and_empty_prompt_exit_config_error() {
        let tmp = tempdir().unwrap();
        let args_missing = base_args(&tmp);
        let report_missing = execute_headless_run_with_env(args_missing, None, empty_env).await;
        assert!(!report_missing.ok);
        assert_eq!(report_missing.exit_code, EXIT_CONFIG_ERROR);
        assert!(report_missing.error.is_some());

        let mut args_empty = base_args(&tmp);
        args_empty.prompt = Some("   \n\t ".to_string());
        let report_empty = execute_headless_run_with_env(args_empty, None, empty_env).await;
        assert!(!report_empty.ok);
        assert_eq!(report_empty.exit_code, EXIT_CONFIG_ERROR);
    }

    #[tokio::test]
    async fn invalid_permission_mode_exits_config_error() {
        let tmp = tempdir().unwrap();
        let mut args = base_args(&tmp);
        args.prompt = Some("inspect workspace".to_string());
        args.permission_mode = Some("yolo_admin".to_string());

        let report = execute_headless_run_with_env(args, None, empty_env).await;
        assert!(!report.ok);
        assert_eq!(report.exit_code, EXIT_CONFIG_ERROR);
        assert!(
            report
                .error
                .as_deref()
                .unwrap_or("")
                .contains("invalid --permission-mode")
        );
    }

    #[tokio::test]
    async fn plan_only_without_gateway_runs_dry_run_and_emits_valid_json_and_jsonl() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        fs::create_dir_all(&ws).unwrap();

        let mut args = base_args(&tmp);
        args.prompt = Some("plan the refactor without executing mutations".to_string());
        args.permission_mode = Some("plan_only".to_string());

        let report = execute_headless_run_with_env(args, None, empty_env).await;
        assert!(report.ok, "unexpected error: {:?}", report.error);
        assert_eq!(report.exit_code, EXIT_OK);
        assert!(report.dry_run);
        assert_eq!(report.permission_mode, "plan_only");
        assert!(report.output_text.is_some());

        // Validate JSON formatting
        let json_str = format_report(&report, HeadlessOutputFormat::Json);
        let parsed_json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed_json["ok"], serde_json::json!(true));
        assert_eq!(parsed_json["exit_code"], serde_json::json!(0));
        assert_eq!(parsed_json["dry_run"], serde_json::json!(true));

        // Validate JSONL formatting with turn_start and final
        let jsonl_str = format_report(&report, HeadlessOutputFormat::Jsonl);
        let lines: Vec<serde_json::Value> = jsonl_str
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(lines.len() >= 2);
        assert_eq!(
            lines.first().unwrap()["event"],
            serde_json::json!("turn_start")
        );
        let final_ev = lines.last().unwrap();
        assert_eq!(final_ev["event"], serde_json::json!("final"));
        assert_eq!(final_ev["payload"]["dry_run"], serde_json::json!(true));
        assert!(final_ev["payload"]["plan"]["plan_id"].is_string());
    }

    #[tokio::test]
    async fn non_plan_only_without_gateway_exits_gateway_error() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path().join("workspace");
        fs::create_dir_all(&ws).unwrap();

        let mut args = base_args(&tmp);
        args.prompt = Some("edit files".to_string());
        args.permission_mode = Some("safe_auto".to_string());

        let report = execute_headless_run_with_env(args, None, empty_env).await;
        assert!(!report.ok);
        assert_eq!(report.exit_code, EXIT_GATEWAY_ERROR);
        assert!(!report.dry_run);
        assert!(
            report
                .error
                .as_deref()
                .unwrap_or("")
                .contains("no LLM gateway configured")
        );
    }

    #[test]
    fn prompt_file_and_stdin_resolution() {
        let tmp = tempdir().unwrap();
        let prompt_path = tmp.path().join("prompt.txt");
        fs::write(&prompt_path, "Analyze src/main.rs\n").unwrap();

        let mut args_file = base_args(&tmp);
        args_file.prompt_file = Some(prompt_path);
        let resolved = resolve_prompt(&args_file, None).unwrap();
        assert_eq!(resolved, "Analyze src/main.rs\n");

        let mut args_stdin = base_args(&tmp);
        args_stdin.prompt_file = Some(PathBuf::from("-"));
        let resolved_stdin = resolve_prompt(&args_stdin, Some("from stdin")).unwrap();
        assert_eq!(resolved_stdin, "from stdin");

        assert!(resolve_prompt(&args_stdin, Some("   ")).is_err());
    }
}
