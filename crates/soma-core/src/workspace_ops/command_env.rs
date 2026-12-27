//! Command environment and shell helpers extracted from `workspace_ops/command_exec.rs` (W4-B2).

use std::process::{Command, Stdio};

use crate::SomaError;

use super::types::{CommandChunkFn, MAX_CMD_STREAM_BYTES};

pub(super) enum RunOutcome {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
    WaitFailed(SomaError),
}

pub(super) fn format_managed_exec_result(
    res: &crate::sandbox::ManagedExecResult,
    timeout_ms: u64,
    on_chunk: Option<&CommandChunkFn>,
) -> (bool, String, Option<String>) {
    if let Some(cb) = on_chunk {
        if !res.stdout.is_empty() {
            cb("stdout", &res.stdout);
        }
        if !res.stderr.is_empty() {
            cb("stderr", &res.stderr);
        }
    }
    let mut text = String::new();
    let err_msg = if res.cancelled {
        text.push_str("exit_code=cancelled\n");
        Some("command cancelled".to_string())
    } else if res.timed_out {
        text.push_str(&format!("exit_code=timeout ({timeout_ms}ms)\n"));
        Some(format!(
            "command timed out after {timeout_ms}ms and was terminated by Job Object"
        ))
    } else {
        let code = res.exit_code.unwrap_or(-1);
        text.push_str(&format!("exit_code={code}\n"));
        None
    };
    if !res.stdout.is_empty() {
        text.push_str(&res.stdout);
    }
    if !res.stderr.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(&res.stderr);
    }
    if res.truncated {
        text.push_str("\n...[truncated]");
    }
    (res.ok, text.trim_end().to_string(), err_msg)
}

pub(super) fn format_local_exec_output(
    outcome: RunOutcome,
    timeout_ms: u64,
    stdout_bytes: &[u8],
    stderr_bytes: &[u8],
) -> Result<(bool, String, Option<String>), SomaError> {
    let stdout = String::from_utf8_lossy(stdout_bytes);
    let stderr = String::from_utf8_lossy(stderr_bytes);

    let mut text = String::new();
    let (ok, err_msg) = match outcome {
        RunOutcome::WaitFailed(err) => return Err(err),
        RunOutcome::Cancelled => {
            text.push_str("exit_code=cancelled\n");
            (false, Some("command cancelled".to_string()))
        }
        RunOutcome::TimedOut => {
            let msg = format!("command timed out after {timeout_ms}ms and was terminated");
            text.push_str(&format!("exit_code=timeout ({timeout_ms}ms)\n"));
            (false, Some(msg))
        }
        RunOutcome::Exited(status) => {
            let code = status.code().unwrap_or(-1);
            text.push_str(&format!("exit_code={code}\n"));
            (status.success(), None)
        }
    };

    if !stdout.is_empty() {
        text.push_str(&stdout);
    }
    if !stderr.is_empty() {
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[stderr]\n");
        text.push_str(&stderr);
    }
    Ok((ok, text.trim_end().to_string(), err_msg))
}

pub(super) fn read_bounded_stream<R: std::io::Read>(
    reader: Option<R>,
    stream_name: &str,
    on_chunk: Option<&CommandChunkFn>,
) -> Vec<u8> {
    let Some(mut r) = reader else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    let mut truncated = false;
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(cb) = on_chunk {
                    let chunk = String::from_utf8_lossy(&buf[..n]);
                    cb(stream_name, &chunk);
                }
                if out.len() < MAX_CMD_STREAM_BYTES {
                    let room = MAX_CMD_STREAM_BYTES - out.len();
                    let take = n.min(room);
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    if truncated {
        out.extend_from_slice(b"\n...[truncated]");
    }
    out
}

pub(super) fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let mut queue = std::collections::VecDeque::new();
        let mut visited = Vec::new();
        queue.push_back(pid);
        while let Some(parent) = queue.pop_front() {
            let Ok(output) = Command::new("pgrep")
                .args(["-P", &parent.to_string()])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                if let Ok(child_pid) = line.trim().parse::<u32>()
                    && child_pid != pid
                    && !visited.contains(&child_pid)
                {
                    visited.push(child_pid);
                    queue.push_back(child_pid);
                }
            }
        }
        visited.push(pid);
        for sig in ["-TERM", "-KILL"] {
            let mut cmd = Command::new("kill");
            cmd.arg(sig);
            for p in &visited {
                cmd.arg(p.to_string());
            }
            let _ = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}
