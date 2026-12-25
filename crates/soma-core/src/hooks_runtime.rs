use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::{ActiveExtensionHook, HookEventV1};

/// Default timeout for a single declarative lifecycle hook invocation (5 seconds).
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 5_000;
const MIN_HOOK_TIMEOUT_MS: u64 = 100;
const MAX_HOOK_TIMEOUT_MS: u64 = 30_000;
const MAX_HOOK_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_HOOK_PREVIEW_BYTES: usize = 512;
const HOOK_POLL_INTERVAL_MS: u64 = 15;

/// Aggregate decision produced by running a batch of lifecycle hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Allow,
    Deny { reason: String },
}

/// Outcome of invoking a single extension hook subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookInvocationOutcome {
    pub extension_id: String,
    pub event: HookEventV1,
    pub allowed: bool,
    pub ok: bool,
    pub degraded_diagnostic: Option<String>,
    pub detail: Option<String>,
    pub duration_ms: u64,
}

/// Aggregate report returned after executing matching hooks for a lifecycle event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookBatchReport {
    pub decision: HookDecision,
    pub outcomes: Vec<HookInvocationOutcome>,
    pub degraded_extensions: Vec<(String, String)>,
}

impl HookBatchReport {
    /// Returns an empty `Allow` report with no hook outcomes or degraded extensions.
    #[must_use]
    pub fn allow_empty() -> Self {
        Self {
            decision: HookDecision::Allow,
            outcomes: Vec::new(),
            degraded_extensions: Vec::new(),
        }
    }
}

/// Returns `true` if a hook's optional `tool_pattern` matches the given `tool_name`.
#[must_use]
pub(crate) fn hook_matches_tool(pattern: Option<&str>, tool_name: Option<&str>) -> bool {
    let Some(pat) = pattern
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != "*")
    else {
        return true;
    };
    let Some(name) = tool_name else {
        return false;
    };
    name == pat || crate::text_match::glob_matches(pat, name)
}

/// Executes matching declarative lifecycle hooks in isolated subprocesses.
///
/// Faults (spawn errors, timeouts, unexpected non-zero exits) isolate the owning extension
/// into `degraded_extensions` without crashing the host; for `PreToolUse` hooks with
/// `fail_closed = true`, faults also short-circuit with `HookDecision::Deny`.
#[must_use]
pub(crate) fn run_hooks(
    hooks: &[ActiveExtensionHook],
    event: HookEventV1,
    workspace_root: &Path,
    tool_name: Option<&str>,
    payload: &Value,
) -> HookBatchReport {
    let mut report = HookBatchReport::allow_empty();

    for active in hooks {
        if active.hook.event != event
            || !hook_matches_tool(active.hook.tool_pattern.as_deref(), tool_name)
        {
            continue;
        }

        let started = Instant::now();
        let cmd_str = active.hook.command.trim();
        let timeout_ms = active
            .hook
            .timeout_ms
            .unwrap_or(DEFAULT_HOOK_TIMEOUT_MS)
            .clamp(MIN_HOOK_TIMEOUT_MS, MAX_HOOK_TIMEOUT_MS);

        let mut cmd = Command::new(cmd_str);
        cmd.args(&active.hook.args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::mcp_runtime::apply_sanitized_env(&mut cmd, &active.hook.env_keys);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let duration_ms = elapsed_ms(started);
                let diag = format!("hook spawn '{cmd_str}' failed: {err}");
                let fail_closed = event == HookEventV1::PreToolUse && active.hook.fail_closed;
                report
                    .degraded_extensions
                    .push((active.extension_id.clone(), diag.clone()));
                report.outcomes.push(HookInvocationOutcome {
                    extension_id: active.extension_id.clone(),
                    event,
                    allowed: !fail_closed,
                    ok: false,
                    degraded_diagnostic: Some(diag.clone()),
                    detail: None,
                    duration_ms,
                });
                if fail_closed {
                    report.decision = HookDecision::Deny { reason: diag };
                    return report;
                }
                continue;
            }
        };

        if let Some(mut stdin) = child.stdin.take() {
            if let Ok(mut bytes) = serde_json::to_vec(payload) {
                bytes.push(b'\n');
                let _ = stdin.write_all(&bytes);
                let _ = stdin.flush();
            }
            drop(stdin);
        }

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();

        enum WaitOutcome {
            Exited(ExitStatus),
            TimedOut,
            WaitError(String),
        }

        let (wait_outcome, stdout_bytes, stderr_bytes) = std::thread::scope(|scope| {
            let stdout_handle = scope.spawn(move || match stdout_pipe {
                Some(pipe) => read_bounded_bytes(pipe, MAX_HOOK_OUTPUT_BYTES),
                None => Vec::new(),
            });
            let stderr_handle = scope.spawn(move || match stderr_pipe {
                Some(pipe) => read_bounded_bytes(pipe, MAX_HOOK_OUTPUT_BYTES),
                None => Vec::new(),
            });

            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let outcome = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break WaitOutcome::Exited(status),
                    Ok(None) => {
                        let now = Instant::now();
                        if now >= deadline {
                            crate::mcp_runtime::kill_process_tree(child.id());
                            let _ = child.kill();
                            let _ = child.wait();
                            break WaitOutcome::TimedOut;
                        }
                        let remaining = deadline.saturating_duration_since(now);
                        std::thread::sleep(
                            remaining.min(Duration::from_millis(HOOK_POLL_INTERVAL_MS)),
                        );
                    }
                    Err(err) => {
                        crate::mcp_runtime::kill_process_tree(child.id());
                        let _ = child.kill();
                        let _ = child.wait();
                        break WaitOutcome::WaitError(err.to_string());
                    }
                }
            };

            let out = stdout_handle.join().unwrap_or_default();
            let err = stderr_handle.join().unwrap_or_default();
            (outcome, out, err)
        });

        let duration_ms = elapsed_ms(started);
        let stdout_text =
            crate::mcp_runtime::redact_mcp_output(&String::from_utf8_lossy(&stdout_bytes));
        let stderr_text =
            crate::mcp_runtime::redact_mcp_output(&String::from_utf8_lossy(&stderr_bytes));

        match wait_outcome {
            WaitOutcome::TimedOut => {
                let diag =
                    format!("hook '{cmd_str}' timed out after {timeout_ms}ms; process tree killed");
                let fail_closed = event == HookEventV1::PreToolUse && active.hook.fail_closed;
                report
                    .degraded_extensions
                    .push((active.extension_id.clone(), diag.clone()));
                report.outcomes.push(HookInvocationOutcome {
                    extension_id: active.extension_id.clone(),
                    event,
                    allowed: !fail_closed,
                    ok: false,
                    degraded_diagnostic: Some(diag.clone()),
                    detail: preview_opt(&stderr_text),
                    duration_ms,
                });
                if fail_closed {
                    report.decision = HookDecision::Deny { reason: diag };
                    return report;
                }
            }
            WaitOutcome::WaitError(err_msg) => {
                let diag = format!("hook '{cmd_str}' wait failed: {err_msg}");
                let fail_closed = event == HookEventV1::PreToolUse && active.hook.fail_closed;
                report
                    .degraded_extensions
                    .push((active.extension_id.clone(), diag.clone()));
                report.outcomes.push(HookInvocationOutcome {
                    extension_id: active.extension_id.clone(),
                    event,
                    allowed: !fail_closed,
                    ok: false,
                    degraded_diagnostic: Some(diag.clone()),
                    detail: preview_opt(&stderr_text),
                    duration_ms,
                });
                if fail_closed {
                    report.decision = HookDecision::Deny { reason: diag };
                    return report;
                }
            }
            WaitOutcome::Exited(status) => match status.code() {
                Some(2) => {
                    let reason = extract_exit2_reason(&stdout_text, &stderr_text);
                    report.outcomes.push(HookInvocationOutcome {
                        extension_id: active.extension_id.clone(),
                        event,
                        allowed: false,
                        ok: true,
                        degraded_diagnostic: None,
                        detail: Some(reason.clone()),
                        duration_ms,
                    });
                    if event == HookEventV1::PreToolUse {
                        report.decision = HookDecision::Deny { reason };
                        return report;
                    }
                }
                Some(0) => {
                    if let Some(reason) = parse_json_deny(&stdout_text) {
                        report.outcomes.push(HookInvocationOutcome {
                            extension_id: active.extension_id.clone(),
                            event,
                            allowed: false,
                            ok: true,
                            degraded_diagnostic: None,
                            detail: Some(reason.clone()),
                            duration_ms,
                        });
                        if event == HookEventV1::PreToolUse {
                            report.decision = HookDecision::Deny { reason };
                            return report;
                        }
                    } else {
                        report.outcomes.push(HookInvocationOutcome {
                            extension_id: active.extension_id.clone(),
                            event,
                            allowed: true,
                            ok: true,
                            degraded_diagnostic: None,
                            detail: preview_opt(&stdout_text),
                            duration_ms,
                        });
                    }
                }
                other_code => {
                    let status_desc = match other_code {
                        Some(code) => format!("exit code {code}"),
                        None => "signal termination".to_string(),
                    };
                    let stderr_preview = preview_opt(&stderr_text);
                    let diag = if let Some(ref detail) = stderr_preview {
                        format!("hook '{cmd_str}' failed with {status_desc}: {detail}")
                    } else {
                        format!("hook '{cmd_str}' failed with {status_desc}")
                    };
                    let fail_closed = event == HookEventV1::PreToolUse && active.hook.fail_closed;
                    report
                        .degraded_extensions
                        .push((active.extension_id.clone(), diag.clone()));
                    report.outcomes.push(HookInvocationOutcome {
                        extension_id: active.extension_id.clone(),
                        event,
                        allowed: !fail_closed,
                        ok: false,
                        degraded_diagnostic: Some(diag.clone()),
                        detail: stderr_preview.or_else(|| preview_opt(&stdout_text)),
                        duration_ms,
                    });
                    if fail_closed {
                        report.decision = HookDecision::Deny { reason: diag };
                        return report;
                    }
                }
            },
        }
    }

    report
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn read_bounded_bytes<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut chunk = [0u8; 2048];
    let mut captured = Vec::new();
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if captured.len() < max_bytes {
                    let room = max_bytes - captured.len();
                    captured.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
            Err(_) => break,
        }
    }
    captured
}

fn extract_exit2_reason(stdout_text: &str, stderr_text: &str) -> String {
    let trimmed_stdout = stdout_text.trim();
    if !trimmed_stdout.is_empty()
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed_stdout)
        && let Some(reason) = parsed
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return truncate_preview(reason, MAX_HOOK_PREVIEW_BYTES);
    }

    let trimmed_stderr = stderr_text.trim();
    if !trimmed_stderr.is_empty() {
        return truncate_preview(trimmed_stderr, MAX_HOOK_PREVIEW_BYTES);
    }

    if !trimmed_stdout.is_empty() {
        return truncate_preview(trimmed_stdout, MAX_HOOK_PREVIEW_BYTES);
    }

    "blocked by extension hook (exit 2)".to_string()
}

fn parse_json_deny(stdout_text: &str) -> Option<String> {
    let trimmed = stdout_text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let decision = parsed.get("decision").and_then(Value::as_str)?;
    if !decision.eq_ignore_ascii_case("deny") {
        return None;
    }
    let reason = parsed
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || "blocked by extension hook".to_string(),
            |s| truncate_preview(s, MAX_HOOK_PREVIEW_BYTES),
        );
    Some(reason)
}

fn preview_opt(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_preview(trimmed, MAX_HOOK_PREVIEW_BYTES))
    }
}

fn truncate_preview(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}
