#![forbid(unsafe_code)]

//! TUI slash commands bridging `soma-tui` to `soma_core`'s v0.2.2 `:4771` APIs:
//! `/usage`, `/profile [light|balanced|full]`, and fail-closed `/estop [--confirm]`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use soma_core::{
    AxonEngineClient, AxonEngineConfig, CommandOutput, DEFAULT_AXON_ENGINE_URL,
    EmergencyStopReceipt, EmergencyStopRequest, EmergencyStopTarget, ResourceProfileMode,
    ResourceProfileSnapshot, SomaError, UsageSummaryQuery, UsageSummaryResponse,
    fetch_usage_summary, get_resource_profile, invoke_emergency_stop, invoke_emergency_stop_with,
    redact_sensitive_text, set_resource_profile,
};

use crate::{AppState, FeedKind};

const DEFAULT_TIMEOUT_MS: u64 = 5_000;

/// Runtime configuration for v0.2.2 `:4771` TUI commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolV022Config {
    pub engine_url: String,
    pub mcp_token: Option<String>,
    pub timeout_ms: u64,
    pub axon_bin: PathBuf,
    pub db_path: Option<PathBuf>,
}

impl Default for PoolV022Config {
    fn default() -> Self {
        Self {
            engine_url: DEFAULT_AXON_ENGINE_URL.to_string(),
            mcp_token: None,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            axon_bin: PathBuf::from("axon"),
            db_path: None,
        }
    }
}

impl PoolV022Config {
    /// Builds config from environment overrides, falling back to the observed engine port.
    #[must_use]
    pub fn from_env_or_port(port: Option<u16>) -> Self {
        let env_opt = |k: &str| {
            std::env::var(k)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let engine_url = env_opt("AXON_ENGINE_URL").unwrap_or_else(|| match port {
            Some(p) if p > 0 => format!("http://127.0.0.1:{p}"),
            _ => DEFAULT_AXON_ENGINE_URL.to_string(),
        });
        Self {
            engine_url,
            mcp_token: env_opt("AXON_MCP_TOKEN"),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            axon_bin: env_opt("AXON_BIN").map_or_else(|| PathBuf::from("axon"), PathBuf::from),
            db_path: None,
        }
    }
}

/// Parsed v0.2.2 slash command variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolV022Command {
    Usage { slot_id: Option<String> },
    ProfileGet,
    ProfileSet(ResourceProfileMode),
    ProfileInvalid(String),
    EstopNeedsConfirm { run_id: Option<String> },
    EstopConfirmed { run_id: Option<String> },
}

/// Parses `/usage`, `/profile`, and `/estop` slash commands. Returns `None` otherwise.
#[must_use]
pub fn parse_pool_v022_command(input: &str) -> Option<PoolV022Command> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let (cmd, rest) = trimmed
        .split_once(char::is_whitespace)
        .map_or((trimmed, ""), |(c, r)| (c, r.trim()));
    match cmd {
        "/usage" => Some(PoolV022Command::Usage {
            slot_id: (!rest.is_empty()).then(|| rest.to_string()),
        }),
        "/profile" if rest.is_empty() => Some(PoolV022Command::ProfileGet),
        "/profile" => Some(ResourceProfileMode::parse(rest).map_or_else(
            |_| PoolV022Command::ProfileInvalid(rest.to_string()),
            PoolV022Command::ProfileSet,
        )),
        "/estop" => Some(parse_estop_args(rest)),
        _ => None,
    }
}

fn parse_estop_args(rest: &str) -> PoolV022Command {
    let (mut confirmed, mut run_id) = (false, None);
    let mut iter = rest.split_whitespace();
    while let Some(tok) = iter.next() {
        if tok == "--confirm" {
            confirmed = true;
        } else if tok == "--run-id" {
            if let Some(id) = iter.next().map(str::trim).filter(|s| !s.is_empty()) {
                run_id = Some(id.to_string());
            }
        } else if let Some(id) = tok
            .strip_prefix("--run-id=")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            run_id = Some(id.to_string());
        }
    }
    if confirmed {
        PoolV022Command::EstopConfirmed { run_id }
    } else {
        PoolV022Command::EstopNeedsConfirm { run_id }
    }
}

fn build_client(cfg: &PoolV022Config) -> Result<AxonEngineClient, SomaError> {
    AxonEngineClient::new(AxonEngineConfig {
        base_url: cfg.engine_url.clone(),
        mcp_token: cfg.mcp_token.clone(),
        timeout_ms: if cfg.timeout_ms == 0 {
            DEFAULT_TIMEOUT_MS
        } else {
            cfg.timeout_ms
        },
    })
}

/// Formats a compact, readable summary of `GET /api/usage/summary`.
#[must_use]
pub fn format_usage_summary_text(resp: &UsageSummaryResponse) -> String {
    let g = &resp.global;
    let hit = g
        .cache_hit_rate_pct
        .or_else(|| {
            g.cache_hit_rate
                .map(|r| if r <= 1.0 { r * 100.0 } else { r })
        })
        .map_or_else(|| "n/a".to_string(), |v| format!("{v:.1}%"));
    let avg = g
        .avg_latency_ms
        .map_or_else(|| "-".to_string(), |v| format!("{v}ms"));
    let p95 = g
        .p95_latency_ms
        .map_or_else(|| "-".to_string(), |v| format!("{v}ms"));
    let mut lines = vec![
        format!(
            "calls={} (ok={} fail={} run={} cancel={}) | tokens={} (in={} cached={} out={})",
            g.calls,
            g.completed,
            g.failed,
            g.running,
            g.cancelled,
            g.total_tokens,
            g.prompt_tokens,
            g.cached_prompt_tokens,
            g.completion_tokens
        ),
        format!("cache_hit={hit} | latency avg={avg} p95={p95}"),
    ];
    for (model, b) in resp.by_model.iter().take(5) {
        lines.push(format!(
            "  model={model} calls={} tok={} ok={}",
            b.calls, b.total_tokens, b.completed
        ));
    }
    lines.join("\n")
}

/// Formats a compact summary of [`ResourceProfileSnapshot`].
#[must_use]
pub fn format_resource_profile_text(snap: &ResourceProfileSnapshot) -> String {
    let prev = snap
        .previous_profile
        .map_or("-", ResourceProfileMode::as_str);
    format!(
        "profile={} (prev={prev}) | runnable={}/{}/{} configured={}/{}/{} (global/writer/cli)",
        snap.profile.as_str(),
        snap.runnable_concurrency.global,
        snap.runnable_concurrency.writer,
        snap.runnable_concurrency.cli,
        snap.configured_slots.global,
        snap.configured_slots.writer,
        snap.configured_slots.cli
    )
}

/// Formats a structured receipt from `axon emergency-stop --json`.
#[must_use]
pub fn format_estop_receipt_text(receipt: &EmergencyStopReceipt) -> String {
    let mut lines = vec![format!(
        "ok={} stopped={} daemon_independent={}",
        receipt.ok, receipt.stopped, receipt.daemon_independent
    )];
    if let Some(s) = receipt.summary {
        lines.push(format!(
            "summary: total={} stopped={} exited={} alive={} unknown={}",
            s.total, s.stopped, s.already_exited, s.still_alive, s.unknown
        ));
    }
    for item in receipt.results.iter().take(8) {
        lines.push(format!(
            "  run={} pid={} state={:?} stopped={}",
            item.run_id, item.pid, item.state, item.stopped
        ));
    }
    lines.join("\n")
}

fn build_estop_req(cfg: &PoolV022Config, run_id: Option<String>) -> EmergencyStopRequest {
    let target = match run_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => EmergencyStopTarget::RunId(id.to_string()),
        None => EmergencyStopTarget::All,
    };
    EmergencyStopRequest {
        bin_path: cfg.axon_bin.clone(),
        target,
        db_path: cfg.db_path.clone(),
        timeout_ms: if cfg.timeout_ms == 0 {
            DEFAULT_TIMEOUT_MS
        } else {
            cfg.timeout_ms
        },
    }
}

fn push_err(state: &mut AppState, title: &str, msg: &str) {
    state.push_feed(FeedKind::Error, title, redact_sensitive_text(msg));
}

/// Executes a [`PoolV022Command`] with an injected emergency-stop runner for offline tests.
pub async fn execute_pool_v022_command_with<F>(
    state: &mut AppState,
    cfg: &PoolV022Config,
    cmd: PoolV022Command,
    estop_runner: F,
) where
    F: FnOnce(&Path, &[String], Duration) -> Result<CommandOutput, SomaError>,
{
    match cmd {
        PoolV022Command::Usage { slot_id } => {
            let client = match build_client(cfg) {
                Ok(c) => c,
                Err(e) => return push_err(state, "USAGE ERROR", &e.to_string()),
            };
            let query = UsageSummaryQuery {
                slot_id,
                since_ms: None,
                until_ms: None,
            };
            match fetch_usage_summary(&client, &query).await {
                Ok(resp) => {
                    state.status_line = format!("Usage: {} calls", resp.global.calls);
                    state.push_feed(
                        FeedKind::Engine,
                        "POOL USAGE SUMMARY",
                        format_usage_summary_text(&resp),
                    );
                }
                Err(e) => push_err(
                    state,
                    "USAGE ERROR",
                    &format!("Failed fetching {} /api/usage/summary: {e}", cfg.engine_url),
                ),
            }
        }
        PoolV022Command::ProfileGet => {
            let client = match build_client(cfg) {
                Ok(c) => c,
                Err(e) => return push_err(state, "PROFILE ERROR", &e.to_string()),
            };
            match get_resource_profile(&client).await {
                Ok(snap) => {
                    state.status_line = format!("Profile: {}", snap.profile.as_str());
                    state.push_feed(
                        FeedKind::Engine,
                        "RESOURCE PROFILE",
                        format_resource_profile_text(&snap),
                    );
                }
                Err(e) => push_err(state, "PROFILE ERROR", &e.to_string()),
            }
        }
        PoolV022Command::ProfileSet(mode) => {
            let client = match build_client(cfg) {
                Ok(c) => c,
                Err(e) => return push_err(state, "PROFILE ERROR", &e.to_string()),
            };
            match set_resource_profile(&client, mode).await {
                Ok(snap) => {
                    state.status_line = format!("Profile -> {}", snap.profile.as_str());
                    state.push_feed(
                        FeedKind::Engine,
                        "RESOURCE PROFILE UPDATED",
                        format_resource_profile_text(&snap),
                    );
                }
                Err(e) => push_err(state, "PROFILE ERROR", &e.to_string()),
            }
        }
        PoolV022Command::ProfileInvalid(raw) => {
            push_err(
                state,
                "PROFILE ERROR",
                &format!("Unknown profile '{raw}'. Usage: /profile <light|balanced|full>"),
            );
        }
        PoolV022Command::EstopNeedsConfirm { run_id } => {
            let hint = run_id.map_or_else(
                || "/estop --confirm".to_string(),
                |id| format!("/estop --run-id {id} --confirm"),
            );
            push_err(
                state,
                "ESTOP REFUSED",
                &format!(
                    "confirmation_required: refused emergency-stop without explicit confirmation. Re-run with `{hint}`."
                ),
            );
        }
        PoolV022Command::EstopConfirmed { run_id } => {
            let req = build_estop_req(cfg, run_id);
            match invoke_emergency_stop_with(&req, estop_runner) {
                Ok(receipt) => {
                    state.status_line = "Emergency stop completed".to_string();
                    state.push_feed(
                        FeedKind::Engine,
                        "EMERGENCY STOP RECEIPT",
                        format_estop_receipt_text(&receipt),
                    );
                }
                Err(e) => push_err(state, "ESTOP ERROR", &e.to_string()),
            }
        }
    }
}

/// Executes a [`PoolV022Command`] using the real daemon-independent `axon emergency-stop` runner.
pub async fn execute_pool_v022_command(
    state: &mut AppState,
    cfg: &PoolV022Config,
    cmd: PoolV022Command,
) {
    if let PoolV022Command::EstopConfirmed { run_id } = cmd {
        let req = build_estop_req(cfg, run_id);
        match tokio::task::spawn_blocking(move || invoke_emergency_stop(&req)).await {
            Ok(Ok(receipt)) => {
                state.status_line = "Emergency stop completed".to_string();
                state.push_feed(
                    FeedKind::Engine,
                    "EMERGENCY STOP RECEIPT",
                    format_estop_receipt_text(&receipt),
                );
            }
            Ok(Err(e)) => push_err(state, "ESTOP ERROR", &e.to_string()),
            Err(e) => push_err(
                state,
                "ESTOP ERROR",
                &format!("emergency-stop task failed: {e}"),
            ),
        }
        return;
    }
    execute_pool_v022_command_with(state, cfg, cmd, |_, _, _| {
        Err(SomaError::InvalidRequest("unreachable runner".into()))
    })
    .await;
}
