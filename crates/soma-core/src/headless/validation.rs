use std::fs;
use std::io::{IsTerminal, Read};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use axon_ops_adapter::PermissionMode;
use uuid::Uuid;

use crate::{MAX_ALLOWED_AUTO_TOOL_ROUNDS, validate_session_id};

use super::telemetry::{build_error_report, empty_error_harness_tax};
use super::types::{
    DEFAULT_TIMEOUT_SECS, EXIT_CONFIG_ERROR, HeadlessRunArgs, HeadlessRunReport,
    MAX_PIPED_STDIN_BYTES, ValidatedHeadlessInputs,
};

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

pub(super) fn read_piped_stdin_if_available(args: &HeadlessRunArgs) -> Option<String> {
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

pub(super) fn validate_worktree_name(raw: &str) -> Result<String, String> {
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

pub(super) fn validate_headless_inputs(
    args: &HeadlessRunArgs,
    piped_stdin: Option<&str>,
    started: Instant,
) -> Result<ValidatedHeadlessInputs, Box<HeadlessRunReport>> {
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
    let config_err = |session_id: String, mode: String, error: String| {
        Box::new(build_error_report(
            EXIT_CONFIG_ERROR,
            session_id,
            fallback_model.clone(),
            mode,
            error,
            Vec::new(),
            empty_error_harness_tax(started.elapsed().as_millis() as u64, "none"),
        ))
    };

    // Validate mutually exclusive session selection flags.
    let explicit_selectors = usize::from(args.continue_latest)
        + usize::from(args.resume.is_some())
        + usize::from(args.session.is_some());
    if explicit_selectors > 1 {
        return Err(config_err(
            "invalid".to_string(),
            mode_label,
            "cannot combine --continue, --resume, and --session".to_string(),
        ));
    }

    let (session_id, must_exist) = if args.continue_latest {
        match find_latest_session_id(&args.data_dir) {
            Ok(id) => (id, true),
            Err(err) => return Err(config_err("continue".to_string(), mode_label, err)),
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
        return Err(config_err(session_id, mode_label, err.to_string()));
    }

    let cli_permission_mode = match args.permission_mode.as_deref() {
        Some(raw) => match PermissionMode::parse_str(raw) {
            Some(mode) => Some(mode),
            None => {
                return Err(config_err(
                    session_id,
                    raw.to_string(),
                    format!(
                        "invalid --permission-mode '{raw}': expected one of plan_only, safe_auto, auto_edit, full_auto, ask_all"
                    ),
                ));
            }
        },
        None => None,
    };

    let resolved_mode_str = || {
        cli_permission_mode
            .unwrap_or(PermissionMode::SafeAuto)
            .as_str()
            .to_string()
    };

    if let Some(rounds) = args.max_rounds
        && (rounds == 0 || rounds > MAX_ALLOWED_AUTO_TOOL_ROUNDS)
    {
        return Err(config_err(
            session_id,
            resolved_mode_str(),
            format!(
                "--max-rounds must be between 1 and {MAX_ALLOWED_AUTO_TOOL_ROUNDS}, got {rounds}"
            ),
        ));
    }

    let timeout_secs = args.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
    if timeout_secs == 0 {
        return Err(config_err(
            session_id,
            resolved_mode_str(),
            "--timeout-secs must be greater than 0".to_string(),
        ));
    }

    if let Some(budget_usd) = args.max_budget_usd
        && (!budget_usd.is_finite() || budget_usd <= 0.0)
    {
        return Err(config_err(
            session_id,
            resolved_mode_str(),
            format!("--max-budget-usd must be a positive finite number, got {budget_usd}"),
        ));
    }

    let json_schema = match args.json_schema.as_deref() {
        Some(schema_path) => {
            let raw = match fs::read_to_string(schema_path) {
                Ok(text) => text,
                Err(err) => {
                    return Err(config_err(
                        session_id,
                        resolved_mode_str(),
                        format!(
                            "failed to read --json-schema '{}': {err}",
                            schema_path.display()
                        ),
                    ));
                }
            };
            match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(val) if val.is_object() => Some(val),
                Ok(_) => {
                    return Err(config_err(
                        session_id,
                        resolved_mode_str(),
                        "--json-schema file must contain a top-level JSON object".to_string(),
                    ));
                }
                Err(err) => {
                    return Err(config_err(
                        session_id,
                        resolved_mode_str(),
                        format!("invalid JSON in --json-schema file: {err}"),
                    ));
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
            let err_msg = format!(
                "session '{session_id}' not found in '{}'",
                args.data_dir.display()
            );
            return Err(config_err(session_id, resolved_mode_str(), err_msg));
        }
    }

    let prompt = match resolve_prompt_with_piped_stdin(args, piped_stdin) {
        Ok(text) => text,
        Err(err) => return Err(config_err(session_id, resolved_mode_str(), err)),
    };

    Ok(ValidatedHeadlessInputs {
        session_id,
        fallback_model,
        cli_permission_mode,
        timeout_secs,
        json_schema,
        prompt,
    })
}
