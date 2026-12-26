use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ActiveExtensionHook, ExtensionHookV1, HookEventV1, SHELL_METACHARS};

/// Default timeout for a single declarative lifecycle hook invocation (5 seconds).
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 5_000;

/// Default maximum bytes captured from a single hook's stdout or stderr stream (64 KiB).
pub const MAX_HOOK_OUTPUT_BYTES: usize = 64 * 1024;

/// Hard maximum bytes for a single hook's `additional_context` injection (4 KiB).
pub const MAX_HOOK_ADDITIONAL_CONTEXT_BYTES: usize = 4 * 1024;

const MIN_HOOK_TIMEOUT_MS: u64 = 100;
const MAX_HOOK_TIMEOUT_MS: u64 = 30_000;
const MAX_HOOK_PREVIEW_BYTES: usize = 512;
const HOOK_POLL_INTERVAL_MS: u64 = 15;
const PIPE_JOIN_TIMEOUT_NORMAL_MS: u64 = 500;
const PIPE_JOIN_TIMEOUT_ABORT_MS: u64 = 50;

/// Explicit classification separating normal allow, intentional policy block, and runtime error.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookOutcomeKind {
    Allow,
    PolicyBlock,
    RuntimeError,
}

/// Specific runtime failure category when [`HookOutcomeKind::RuntimeError`] occurs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookErrorKind {
    InvalidCommand,
    SpawnFailed,
    TimedOut,
    NonZeroExit(i32),
    SignalTerminated,
    MalformedOutput,
    WaitError,
}

/// Deterministic timeout and output-size limits for executing hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookExecutionLimits {
    pub default_timeout_ms: u64,
    pub max_output_bytes: usize,
}

impl Default for HookExecutionLimits {
    fn default() -> Self {
        Self {
            default_timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
            max_output_bytes: MAX_HOOK_OUTPUT_BYTES,
        }
    }
}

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
    pub kind: HookOutcomeKind,
    pub error_kind: Option<HookErrorKind>,
    pub allowed: bool,
    pub ok: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub degraded_diagnostic: Option<String>,
    pub detail: Option<String>,
    pub additional_context: Option<String>,
    pub updated_arguments: Option<Value>,
    pub duration_ms: u64,
}

/// Aggregate report returned after executing matching hooks for a lifecycle event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookBatchReport {
    pub decision: HookDecision,
    pub decision_kind: HookOutcomeKind,
    pub outcomes: Vec<HookInvocationOutcome>,
    pub degraded_extensions: Vec<(String, String)>,
    pub additional_contexts: Vec<(String, String)>,
    pub updated_arguments: Option<Value>,
}

impl HookBatchReport {
    /// Returns an empty `Allow` report with no hook outcomes or degraded extensions.
    #[must_use]
    pub fn allow_empty() -> Self {
        Self {
            decision: HookDecision::Allow,
            decision_kind: HookOutcomeKind::Allow,
            outcomes: Vec::new(),
            degraded_extensions: Vec::new(),
            additional_contexts: Vec::new(),
            updated_arguments: None,
        }
    }

    /// Returns `true` if any executed hook intentionally blocked via policy.
    #[must_use]
    pub fn has_policy_block(&self) -> bool {
        self.outcomes
            .iter()
            .any(|o| o.kind == HookOutcomeKind::PolicyBlock)
    }

    /// Returns `true` if any executed hook suffered a runtime error or timeout.
    #[must_use]
    pub fn has_runtime_error(&self) -> bool {
        self.outcomes
            .iter()
            .any(|o| o.kind == HookOutcomeKind::RuntimeError)
    }

    /// Returns all outcomes classified as intentional policy blocks.
    #[must_use]
    pub fn policy_blocks(&self) -> Vec<&HookInvocationOutcome> {
        self.outcomes
            .iter()
            .filter(|o| o.kind == HookOutcomeKind::PolicyBlock)
            .collect()
    }

    /// Returns all outcomes classified as runtime errors.
    #[must_use]
    pub fn runtime_errors(&self) -> Vec<&HookInvocationOutcome> {
        self.outcomes
            .iter()
            .filter(|o| o.kind == HookOutcomeKind::RuntimeError)
            .collect()
    }
}

/// Executes matching extension hooks using caller-supplied timeout and output-volume limits.
#[must_use]
pub fn execute_extension_hooks(
    hooks: &[(String, ExtensionHookV1)],
    event: HookEventV1,
    workspace_root: &Path,
    tool_name: Option<&str>,
    payload: &Value,
    limits: &HookExecutionLimits,
) -> HookBatchReport {
    run_hooks_internal(hooks, event, workspace_root, tool_name, payload, limits)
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
/// Faults (spawn errors, timeouts, malformed JSON control output, unexpected non-zero exits)
/// isolate the owning extension into `degraded_extensions` without crashing or stalling the host;
/// for `PreToolUse` hooks with `fail_closed = true`, faults also short-circuit with
/// `HookDecision::Deny` and `decision_kind = HookOutcomeKind::RuntimeError`.
#[must_use]
pub(crate) fn run_hooks(
    hooks: &[ActiveExtensionHook],
    event: HookEventV1,
    workspace_root: &Path,
    tool_name: Option<&str>,
    payload: &Value,
) -> HookBatchReport {
    let pairs: Vec<(String, ExtensionHookV1)> = hooks
        .iter()
        .map(|h| (h.extension_id.clone(), h.hook.clone()))
        .collect();
    run_hooks_internal(
        &pairs,
        event,
        workspace_root,
        tool_name,
        payload,
        &HookExecutionLimits::default(),
    )
}

fn hook_event_supports_blocking(event: HookEventV1) -> bool {
    matches!(
        event,
        HookEventV1::PreToolUse | HookEventV1::UserPromptSubmit | HookEventV1::PreCompact
    )
}

fn run_hooks_internal(
    hooks: &[(String, ExtensionHookV1)],
    event: HookEventV1,
    workspace_root: &Path,
    tool_name: Option<&str>,
    payload: &Value,
    limits: &HookExecutionLimits,
) -> HookBatchReport {
    let mut report = HookBatchReport::allow_empty();
    let max_output_bytes = limits.max_output_bytes.max(1);
    let mut effective_payload = payload.clone();

    for (extension_id, hook) in hooks {
        if hook.event != event || !hook_matches_tool(hook.tool_pattern.as_deref(), tool_name) {
            continue;
        }

        let started = Instant::now();
        let cmd_str = hook.command.trim();
        let can_block = hook_event_supports_blocking(event);
        let fail_closed = can_block && hook.fail_closed;

        if cmd_str.is_empty()
            || cmd_str.contains('\0')
            || cmd_str.chars().any(|c| SHELL_METACHARS.contains(&c))
            || hook.args.iter().any(|a| a.contains('\0'))
        {
            let duration_ms = elapsed_ms(started);
            let diag = format!("hook command '{cmd_str}' rejected: empty, NUL, or shell metachar");
            record_runtime_error(
                &mut report,
                extension_id,
                event,
                HookErrorKind::InvalidCommand,
                diag.clone(),
                None,
                false,
                false,
                duration_ms,
                fail_closed,
            );
            if fail_closed {
                return report;
            }
            continue;
        }

        let timeout_ms = hook
            .timeout_ms
            .unwrap_or(limits.default_timeout_ms)
            .clamp(MIN_HOOK_TIMEOUT_MS, MAX_HOOK_TIMEOUT_MS);

        let mut cmd = Command::new(cmd_str);
        cmd.args(&hook.args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::mcp_runtime::apply_sanitized_env(&mut cmd, &hook.env_keys);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(err) => {
                let duration_ms = elapsed_ms(started);
                let diag = format!("hook spawn '{cmd_str}' failed: {err}");
                record_runtime_error(
                    &mut report,
                    extension_id,
                    event,
                    HookErrorKind::SpawnFailed,
                    diag,
                    None,
                    false,
                    false,
                    duration_ms,
                    fail_closed,
                );
                if fail_closed {
                    return report;
                }
                continue;
            }
        };

        // Write payload on a detached thread so a hung child that never reads stdin cannot
        // stall the main loop before timeout enforcement begins.
        if let Some(mut stdin) = child.stdin.take() {
            let payload_bytes = serde_json::to_vec(&effective_payload).ok();
            std::thread::spawn(move || {
                if let Some(mut bytes) = payload_bytes {
                    bytes.push(b'\n');
                    let _ = stdin.write_all(&bytes);
                    let _ = stdin.flush();
                }
                drop(stdin);
            });
        }

        let stop_reading = Arc::new(AtomicBool::new(false));
        let (stdout_tx, stdout_rx) = mpsc::channel();
        if let Some(pipe) = child.stdout.take() {
            let stop = Arc::clone(&stop_reading);
            std::thread::spawn(move || {
                let res = read_bounded_bytes(pipe, max_output_bytes, &stop);
                let _ = stdout_tx.send(res);
            });
        } else {
            let _ = stdout_tx.send((Vec::new(), false));
        }

        let (stderr_tx, stderr_rx) = mpsc::channel();
        if let Some(pipe) = child.stderr.take() {
            let stop = Arc::clone(&stop_reading);
            std::thread::spawn(move || {
                let res = read_bounded_bytes(pipe, max_output_bytes, &stop);
                let _ = stderr_tx.send(res);
            });
        } else {
            let _ = stderr_tx.send((Vec::new(), false));
        }

        enum WaitOutcome {
            Exited(ExitStatus),
            TimedOut,
            WaitError(String),
        }

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let wait_outcome = loop {
            match child.try_wait() {
                Ok(Some(status)) => break WaitOutcome::Exited(status),
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        stop_reading.store(true, Ordering::Relaxed);
                        crate::mcp_runtime::kill_process_tree(child.id());
                        let _ = child.kill();
                        let _ = child.wait();
                        break WaitOutcome::TimedOut;
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    std::thread::sleep(remaining.min(Duration::from_millis(HOOK_POLL_INTERVAL_MS)));
                }
                Err(err) => {
                    stop_reading.store(true, Ordering::Relaxed);
                    crate::mcp_runtime::kill_process_tree(child.id());
                    let _ = child.kill();
                    let _ = child.wait();
                    break WaitOutcome::WaitError(err.to_string());
                }
            }
        };

        let join_timeout = if matches!(wait_outcome, WaitOutcome::Exited(_)) {
            Duration::from_millis(PIPE_JOIN_TIMEOUT_NORMAL_MS)
        } else {
            Duration::from_millis(PIPE_JOIN_TIMEOUT_ABORT_MS)
        };
        let (stdout_bytes, stdout_truncated) =
            stdout_rx.recv_timeout(join_timeout).unwrap_or_default();
        let (stderr_bytes, stderr_truncated) =
            stderr_rx.recv_timeout(join_timeout).unwrap_or_default();
        stop_reading.store(true, Ordering::Relaxed);

        let duration_ms = elapsed_ms(started);
        let stdout_text =
            crate::mcp_runtime::redact_mcp_output(&String::from_utf8_lossy(&stdout_bytes));
        let stderr_text =
            crate::mcp_runtime::redact_mcp_output(&String::from_utf8_lossy(&stderr_bytes));

        match wait_outcome {
            WaitOutcome::TimedOut => {
                let diag =
                    format!("hook '{cmd_str}' timed out after {timeout_ms}ms; process tree killed");
                record_runtime_error(
                    &mut report,
                    extension_id,
                    event,
                    HookErrorKind::TimedOut,
                    diag,
                    preview_opt(&stderr_text),
                    stdout_truncated,
                    stderr_truncated,
                    duration_ms,
                    fail_closed,
                );
                if fail_closed {
                    return report;
                }
            }
            WaitOutcome::WaitError(err_msg) => {
                let diag = format!("hook '{cmd_str}' wait failed: {err_msg}");
                record_runtime_error(
                    &mut report,
                    extension_id,
                    event,
                    HookErrorKind::WaitError,
                    diag,
                    preview_opt(&stderr_text),
                    stdout_truncated,
                    stderr_truncated,
                    duration_ms,
                    fail_closed,
                );
                if fail_closed {
                    return report;
                }
            }
            WaitOutcome::Exited(status) => match status.code() {
                Some(2) => {
                    let reason = extract_exit2_reason(&stdout_text, &stderr_text);
                    report.outcomes.push(HookInvocationOutcome {
                        extension_id: extension_id.clone(),
                        event,
                        kind: HookOutcomeKind::PolicyBlock,
                        error_kind: None,
                        allowed: false,
                        ok: true,
                        stdout_truncated,
                        stderr_truncated,
                        degraded_diagnostic: None,
                        detail: Some(reason.clone()),
                        additional_context: None,
                        updated_arguments: None,
                        duration_ms,
                    });
                    if can_block {
                        report.decision = HookDecision::Deny { reason };
                        report.decision_kind = HookOutcomeKind::PolicyBlock;
                        return report;
                    }
                }
                Some(0) => match parse_json_control_output(&stdout_text, stdout_truncated, event) {
                    JsonControlDecision::Allow {
                        additional_context,
                        updated_arguments,
                    } => {
                        if let Some(ref ctx) = additional_context {
                            report
                                .additional_contexts
                                .push((extension_id.clone(), ctx.clone()));
                        }
                        if let Some(ref updated) = updated_arguments
                            && event == HookEventV1::PreToolUse
                        {
                            if let Some(obj) = effective_payload.as_object_mut() {
                                obj.insert("arguments".to_string(), updated.clone());
                            }
                            report.updated_arguments = Some(updated.clone());
                        }
                        report.outcomes.push(HookInvocationOutcome {
                            extension_id: extension_id.clone(),
                            event,
                            kind: HookOutcomeKind::Allow,
                            error_kind: None,
                            allowed: true,
                            ok: true,
                            stdout_truncated,
                            stderr_truncated,
                            degraded_diagnostic: None,
                            detail: preview_opt(&stdout_text),
                            additional_context,
                            updated_arguments,
                            duration_ms,
                        });
                    }
                    JsonControlDecision::Block {
                        reason,
                        additional_context,
                    } => {
                        if let Some(ref ctx) = additional_context {
                            report
                                .additional_contexts
                                .push((extension_id.clone(), ctx.clone()));
                        }
                        report.outcomes.push(HookInvocationOutcome {
                            extension_id: extension_id.clone(),
                            event,
                            kind: HookOutcomeKind::PolicyBlock,
                            error_kind: None,
                            allowed: false,
                            ok: true,
                            stdout_truncated,
                            stderr_truncated,
                            degraded_diagnostic: None,
                            detail: Some(reason.clone()),
                            additional_context,
                            updated_arguments: None,
                            duration_ms,
                        });
                        if can_block {
                            report.decision = HookDecision::Deny { reason };
                            report.decision_kind = HookOutcomeKind::PolicyBlock;
                            return report;
                        }
                    }
                    JsonControlDecision::Malformed(err_detail) => {
                        let diag = format!(
                            "hook '{cmd_str}' returned malformed JSON output: {err_detail}"
                        );
                        record_runtime_error(
                            &mut report,
                            extension_id,
                            event,
                            HookErrorKind::MalformedOutput,
                            diag,
                            preview_opt(&stdout_text),
                            stdout_truncated,
                            stderr_truncated,
                            duration_ms,
                            fail_closed,
                        );
                        if fail_closed {
                            return report;
                        }
                    }
                },
                other_code => {
                    let (error_kind, status_desc) = match other_code {
                        Some(code) => (
                            HookErrorKind::NonZeroExit(code),
                            format!("exit code {code}"),
                        ),
                        None => (
                            HookErrorKind::SignalTerminated,
                            "signal termination".to_string(),
                        ),
                    };
                    let stderr_preview = preview_opt(&stderr_text);
                    let diag = if let Some(ref detail) = stderr_preview {
                        format!("hook '{cmd_str}' failed with {status_desc}: {detail}")
                    } else {
                        format!("hook '{cmd_str}' failed with {status_desc}")
                    };
                    record_runtime_error(
                        &mut report,
                        extension_id,
                        event,
                        error_kind,
                        diag,
                        stderr_preview.or_else(|| preview_opt(&stdout_text)),
                        stdout_truncated,
                        stderr_truncated,
                        duration_ms,
                        fail_closed,
                    );
                    if fail_closed {
                        return report;
                    }
                }
            },
        }
    }

    report
}

#[allow(clippy::too_many_arguments)]
fn record_runtime_error(
    report: &mut HookBatchReport,
    extension_id: &str,
    event: HookEventV1,
    error_kind: HookErrorKind,
    diagnostic: String,
    detail: Option<String>,
    stdout_truncated: bool,
    stderr_truncated: bool,
    duration_ms: u64,
    fail_closed: bool,
) {
    report
        .degraded_extensions
        .push((extension_id.to_string(), diagnostic.clone()));
    report.outcomes.push(HookInvocationOutcome {
        extension_id: extension_id.to_string(),
        event,
        kind: HookOutcomeKind::RuntimeError,
        error_kind: Some(error_kind),
        allowed: !fail_closed,
        ok: false,
        stdout_truncated,
        stderr_truncated,
        degraded_diagnostic: Some(diagnostic.clone()),
        detail,
        additional_context: None,
        updated_arguments: None,
        duration_ms,
    });
    if fail_closed {
        report.decision = HookDecision::Deny { reason: diagnostic };
        report.decision_kind = HookOutcomeKind::RuntimeError;
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn read_bounded_bytes<R: Read>(
    mut reader: R,
    max_bytes: usize,
    stop: &AtomicBool,
) -> (Vec<u8>, bool) {
    let mut chunk = [0u8; 2048];
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut drained = 0usize;
    let max_drain = max_bytes
        .saturating_mul(4)
        .max(max_bytes.saturating_add(4096));

    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                drained = drained.saturating_add(n);
                if captured.len() < max_bytes {
                    let room = max_bytes - captured.len();
                    let take = n.min(room);
                    captured.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
                if drained >= max_drain {
                    truncated = true;
                    break;
                }
            }
            Err(_) => break,
        }
    }
    (captured, truncated)
}

enum JsonControlDecision {
    Allow {
        additional_context: Option<String>,
        updated_arguments: Option<Value>,
    },
    Block {
        reason: String,
        additional_context: Option<String>,
    },
    Malformed(String),
}

fn parse_json_control_output(
    stdout_text: &str,
    stdout_truncated: bool,
    event: HookEventV1,
) -> JsonControlDecision {
    let trimmed = stdout_text.trim();
    if trimmed.is_empty() || !trimmed.starts_with('{') {
        return JsonControlDecision::Allow {
            additional_context: None,
            updated_arguments: None,
        };
    }
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(val) => val,
        Err(err) => {
            let suffix = if stdout_truncated {
                " (stdout truncated at byte limit)"
            } else {
                ""
            };
            return JsonControlDecision::Malformed(format!("{err}{suffix}"));
        }
    };

    let additional_context = match parsed.get("additional_context") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let redacted = crate::mcp_runtime::redact_mcp_output(raw);
            let t = redacted.trim();
            if t.is_empty() {
                None
            } else {
                Some(truncate_preview(t, MAX_HOOK_ADDITIONAL_CONTEXT_BYTES))
            }
        }
        Some(_) => {
            return JsonControlDecision::Malformed(
                "'additional_context' field must be a string".to_string(),
            );
        }
    };

    let updated_arguments = if event == HookEventV1::PreToolUse {
        match parsed.get("updated_arguments") {
            None | Some(Value::Null) => None,
            Some(val @ Value::Object(_)) => Some(val.clone()),
            Some(_) => {
                return JsonControlDecision::Malformed(
                    "'updated_arguments' field must be a JSON object".to_string(),
                );
            }
        }
    } else {
        None
    };

    let Some(decision_val) = parsed.get("decision") else {
        return JsonControlDecision::Allow {
            additional_context,
            updated_arguments,
        };
    };
    let Some(decision) = decision_val.as_str() else {
        return JsonControlDecision::Malformed(
            "'decision' field must be a string ('allow', 'deny', or 'block')".to_string(),
        );
    };
    if decision.eq_ignore_ascii_case("allow") {
        JsonControlDecision::Allow {
            additional_context,
            updated_arguments,
        }
    } else if decision.eq_ignore_ascii_case("deny") || decision.eq_ignore_ascii_case("block") {
        let reason = parsed
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || "blocked by extension hook".to_string(),
                |s| truncate_preview(s, MAX_HOOK_PREVIEW_BYTES),
            );
        JsonControlDecision::Block {
            reason,
            additional_context,
        }
    } else {
        JsonControlDecision::Malformed(format!(
            "unsupported 'decision' value '{decision}' (expected 'allow', 'deny', or 'block')"
        ))
    }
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
