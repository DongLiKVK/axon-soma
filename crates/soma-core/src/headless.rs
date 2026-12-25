//! Headless CLI runner for automated benchmarks and CI evaluation in Harness v3.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axon_budget::BudgetLimits;
use axon_gateway::ProviderAuth;
use axon_ops_adapter::PermissionMode;
use clap::{Args, ValueEnum};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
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
}

/// Structured event emitted during a headless run (`json` / `jsonl`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HeadlessEvent {
    pub event: String,
    pub timestamp_ms: u64,
    pub session_id: String,
    pub payload: serde_json::Value,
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
    pub events: Vec<HeadlessEvent>,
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
) -> HeadlessRunReport {
    events.push(make_event(
        &session_id,
        "final",
        serde_json::json!({
            "ok": false,
            "exit_code": exit_code,
            "dry_run": false,
            "error": error,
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
        events,
    }
}

/// Resolves the prompt from `--prompt` or `--prompt-file` (`-` reads stdin).
///
/// Rejects missing, conflicting, unreadable, or empty/whitespace-only prompts.
pub fn resolve_prompt(args: &HeadlessRunArgs, stdin_text: Option<&str>) -> Result<String, String> {
    if args.prompt.is_some() && args.prompt_file.is_some() {
        return Err("cannot specify both --prompt and --prompt-file".to_string());
    }

    if let Some(ref prompt) = args.prompt {
        if prompt.trim().is_empty() {
            return Err("prompt must not be empty".to_string());
        }
        return Ok(prompt.clone());
    }

    if let Some(ref path) = args.prompt_file {
        let content = if path == Path::new("-") {
            match stdin_text {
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
            fs::read_to_string(path).map_err(|err| {
                format!("failed to read prompt file '{}': {err}", path.display())
            })?
        };

        if content.trim().is_empty() {
            return Err(format!(
                "prompt from '{}' must not be empty",
                path.display()
            ));
        }
        return Ok(content);
    }

    Err("missing prompt: specify --prompt <TEXT> or --prompt-file <PATH|->".to_string())
}

/// Executes a headless run using process environment variables and the default user config path.
pub async fn execute_headless_run(args: HeadlessRunArgs) -> HeadlessRunReport {
    let user_cfg = crate::config::default_user_config_path();
    execute_headless_run_with_env(args, user_cfg.as_deref(), |k| std::env::var(k).ok()).await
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
    let session_id = args
        .session
        .clone()
        .unwrap_or_else(|| format!("headless-{}", Uuid::new_v4()));
    let fallback_model = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unconfigured")
        .to_string();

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
        );
    }

    let prompt = match resolve_prompt(&args, None) {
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
            );
        }
    };

    let permission_mode = cli_permission_mode
        .or(resolved.config.default_permission_mode)
        .unwrap_or(PermissionMode::SafeAuto);
    let permission_mode_str = permission_mode.as_str().to_string();

    let mut gateway_config = resolved.gateway_config.clone();
    if let Some(ref mut gw) = gateway_config
        && let Some(model_override) = args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        gw.default_model = model_override.to_string();
    }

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
            );
        }
    } else {
        false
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
        workspace_root: args.workspace.clone(),
        gateway: gateway_config.clone(),
        engine,
        budget_limits: BudgetLimits::default(),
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
            );
        }
    };

    if let (Some(gw), Some(api_format)) = (&gateway_config, resolved.gateway_api_format)
        && api_format != GatewayApiFormat::OpenaiCompat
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
            timeout_ms: Some(gw.timeout_ms),
            expected_provenance: Some(gw.expected_provenance),
            reasoning_effort: resolved
                .config
                .gateway
                .as_ref()
                .and_then(|g| g.reasoning_effort.clone()),
            thinking_budget_tokens: resolved
                .config
                .gateway
                .as_ref()
                .and_then(|g| g.thinking_budget_tokens),
        }) {
            return build_error_report(
                EXIT_CONFIG_ERROR,
                session_id,
                model_id,
                permission_mode_str,
                format!("failed to configure gateway format: {err}"),
                Vec::new(),
            );
        }
    }

    let effective_max_rounds = args.max_rounds.or(resolved.config.max_auto_tool_rounds);
    if let Some(rounds) = effective_max_rounds {
        bridge.set_max_auto_tool_rounds(rounds);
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
        );
    }

    let mut events = vec![make_event(
        &session_id,
        "turn_start",
        serde_json::json!({
            "dry_run": dry_run,
            "model_id": model_id,
            "permission_mode": permission_mode_str,
            "prompt_bytes": prompt.len(),
        }),
    )];

    let mut rx = bridge.subscribe();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let target_session = session_id.clone();
    let collector = tokio::spawn(async move {
        let mut collected = Vec::new();
        let mut approval_blocked = false;
        loop {
            tokio::select! {
                recv = rx.recv() => {
                    match recv {
                        Ok(ev) => {
                            if ev.session_id() == target_session {
                                map_bridge_event(ev, &mut collected, &mut approval_blocked);
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = &mut stop_rx => {
                    while let Ok(ev) = rx.try_recv() {
                        if ev.session_id() == target_session {
                            map_bridge_event(ev, &mut collected, &mut approval_blocked);
                        }
                    }
                    break;
                }
            }
        }
        (collected, approval_blocked)
    });

    let turn_req = SubmitTurnRequest {
        content: prompt,
        requested_tool_names: Vec::new(),
        memory_query: None,
        dry_run,
        stream: false,
        max_tool_rounds: effective_max_rounds,
        attachment_ids: Vec::new(),
        timestamp_ms: now_ms(),
    };

    let turn_result = tokio::time::timeout(
        Duration::from_secs(timeout_secs),
        bridge.submit_turn(&session_id, turn_req),
    )
    .await;

    if turn_result.is_err() {
        let _ = bridge.cancel_turn(&session_id);
    }

    let _ = stop_tx.send(());
    let (collected_events, saw_approval_request) = collector.await.unwrap_or_default();
    events.extend(collected_events);

    match turn_result {
        Err(_) => build_error_report(
            EXIT_LIMIT_EXCEEDED,
            session_id,
            model_id,
            permission_mode_str,
            format!("turn timed out after {timeout_secs}s"),
            events,
        ),
        Ok(Err(err)) => {
            let exit_code = classify_turn_error(&err);
            build_error_report(
                exit_code,
                session_id,
                model_id,
                permission_mode_str,
                err.to_string(),
                events,
            )
        }
        Ok(Ok(outcome)) => {
            let pending_approvals = bridge.list_approvals(&session_id).unwrap_or_default();
            if saw_approval_request || !pending_approvals.is_empty() {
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
                    events,
                };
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
                    events,
                };
            }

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
                events,
            }
        }
    }
}

fn classify_turn_error(err: &SomaError) -> i32 {
    if matches!(err, SomaError::Budget(_)) {
        return EXIT_LIMIT_EXCEEDED;
    }
    let lower = err.to_string().to_ascii_lowercase();
    if lower.contains("max tool rounds")
        || lower.contains("round limit")
        || lower.contains("max_tool_rounds")
        || lower.contains("tool rounds")
    {
        EXIT_LIMIT_EXCEEDED
    } else {
        EXIT_GATEWAY_ERROR
    }
}

fn map_bridge_event(
    event: BridgeEvent,
    out: &mut Vec<HeadlessEvent>,
    approval_blocked: &mut bool,
) {
    match event {
        BridgeEvent::ToolCallProposed {
            session_id,
            call_id,
            tool_name,
            access_mode,
            arguments_preview,
        } => {
            out.push(make_event(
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
        } => {
            out.push(make_event(
                &session_id,
                "tool_result",
                serde_json::json!({
                    "call_id": call_id,
                    "tool_name": tool_name,
                    "ok": ok,
                    "output_preview": output_preview,
                    "offloaded_handle": offloaded_handle,
                    "has_diff": unified_diff.is_some(),
                }),
            ));
        }
        BridgeEvent::CallUsageRecorded { session_id, record } => {
            out.push(make_event(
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
            out.push(make_event(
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
            out.push(make_event(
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
            *approval_blocked = true;
        }
        BridgeEvent::TurnCompleted {
            session_id,
            turn_index,
            usage,
            ..
        } => {
            out.push(make_event(
                &session_id,
                "usage_call",
                serde_json::json!({
                    "turn_index": turn_index,
                    "usage": usage,
                }),
            ));
        }
        BridgeEvent::PromptPlanned { .. } => {}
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
        HeadlessOutputFormat::Json => {
            serde_json::to_string_pretty(report).unwrap_or_else(|err| {
                format!(r#"{{"ok":false,"exit_code":{EXIT_CONFIG_ERROR},"error":"{err}"}}"#)
            })
        }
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
        assert_eq!(lines.first().unwrap()["event"], serde_json::json!("turn_start"));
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
