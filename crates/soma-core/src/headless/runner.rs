use std::path::Path;
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::{SomaError, SubmitTurnRequest};

use super::report::finalize_headless_report;
use super::setup::prepare_headless_session;
use super::telemetry::{map_bridge_event, now_ms};
use super::types::{
    CollectedTelemetry, EXIT_CONFIG_ERROR, EXIT_GATEWAY_ERROR, EXIT_LIMIT_EXCEEDED,
    HeadlessOutputFormat, HeadlessRunArgs, HeadlessRunReport,
};
use super::validation::{read_piped_stdin_if_available, validate_headless_inputs};

pub(super) fn classify_error_message(message: &str) -> i32 {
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

pub(super) fn classify_turn_error(err: &SomaError) -> i32 {
    if matches!(err, SomaError::Budget(_)) {
        return EXIT_LIMIT_EXCEEDED;
    }
    classify_error_message(&err.to_string())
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
    let inputs = match validate_headless_inputs(&args, piped_stdin, started) {
        Ok(inputs) => inputs,
        Err(report) => return *report,
    };
    let mut prepared =
        match prepare_headless_session(&args, inputs, user_config_path, &env_lookup, started) {
            Ok(prepared) => prepared,
            Err(report) => return *report,
        };

    let mut rx = prepared.bridge.subscribe();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    let target_session = prepared.session_id.clone();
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
        content: std::mem::take(&mut prepared.prompt),
        requested_tool_names: prepared.allowed_set.clone(),
        memory_query: None,
        dry_run: prepared.dry_run,
        stream: false,
        max_tool_rounds: prepared.effective_max_rounds,
        attachment_ids: Vec::new(),
        timestamp_ms: now_ms(),
    };

    let turn_deadline = Instant::now() + Duration::from_secs(prepared.timeout_secs);
    let turn_result = tokio::time::timeout(
        Duration::from_secs(prepared.timeout_secs),
        prepared.bridge.submit_turn_with_deadline(
            &prepared.session_id,
            turn_req,
            Some(turn_deadline),
        ),
    )
    .await;

    if turn_result.is_err() {
        let _ = prepared.bridge.cancel_turn(&prepared.session_id);
    }

    let _ = stop_tx.send(());
    let telemetry = collector.await.unwrap_or_default();

    finalize_headless_report(prepared, turn_result, telemetry, started)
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
