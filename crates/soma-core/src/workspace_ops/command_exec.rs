use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::SomaError;

use super::path_guard::require_string_arg;
use super::truncation::effective_command_timeout_ms;
use super::types::{CMD_POLL_INTERVAL_MS, CommandChunkFn, MAX_CMD_STREAM_BYTES};

pub(super) fn exec_run_command(
    root: &Path,
    args: &Value,
    profile: crate::sandbox::SandboxProfile,
    fail_closed: bool,
    managed: &crate::sandbox::ManagedSandboxConfig,
    cancel: Option<&axon_gateway::CancelToken>,
    on_chunk: Option<&CommandChunkFn>,
    turn_deadline: Option<Instant>,
) -> Result<
    (
        bool,
        String,
        Option<String>,
        crate::sandbox::SandboxProbeReport,
    ),
    SomaError,
> {
    enum RunOutcome {
        Exited(std::process::ExitStatus),
        TimedOut,
        Cancelled,
        WaitFailed(SomaError),
    }

    let command = require_string_arg(args, "command")?;
    let timeout_ms = effective_command_timeout_ms(
        args.get("timeout_ms").and_then(Value::as_u64),
        turn_deadline,
        Instant::now(),
    );

    // 1. Static command preflight guard (shared with process_manager).
    crate::sandbox::validate_command_policy(root, &command, profile)?;

    // 2. Probe active kernel backend and enforce Fail-Closed gate before launching anything.
    let (probe_report, channel) = crate::sandbox::probe_sandbox_with_config(profile, managed);
    crate::sandbox::enforce_fail_closed(profile, &probe_report, fail_closed)?;

    // 3. Managed LPAC+Job channel (axon-rs :4771 HTTP or Sidecar CLI).
    let mut managed_degraded_reason: Option<String> = None;
    let mut effective_managed = managed.clone();
    if let Some(ref ch) = channel
        && matches!(
            ch,
            crate::sandbox::ManagedChannel::DaemonHttp { .. }
                | crate::sandbox::ManagedChannel::SidecarCli { .. }
        )
    {
        match crate::sandbox::execute_managed_lpac_command(
            ch,
            managed,
            root,
            &command,
            profile,
            timeout_ms,
            MAX_CMD_STREAM_BYTES,
            cancel,
        ) {
            Ok((res, exec_report)) => {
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
                return Ok((res.ok, text.trim_end().to_string(), err_msg, exec_report));
            }
            Err(err)
                if matches!(ch, crate::sandbox::ManagedChannel::DaemonHttp { .. })
                    && profile == crate::sandbox::SandboxProfile::WorkspaceStandard
                    && crate::sandbox::is_daemon_auth_error(&err) =>
            {
                // Safely degrade non-strict WorkspaceStandard runs when daemon auth is rejected.
                effective_managed.daemon_endpoint = None;
                effective_managed.auth_token = None;
                managed_degraded_reason = Some(format!(
                    "managed sandbox daemon auth failed ({err}); degraded to local workspace_standard process confinement (OS kernel isolation not enforced)"
                ));
            }
            Err(err)
                if profile == crate::sandbox::SandboxProfile::WorkspaceStandard
                    && crate::sandbox::is_daemon_acl_limit_error(&err) =>
            {
                // Transparently degrade non-strict WorkspaceStandard runs when a large workspace
                // exceeds the recursive LPAC ACL precheck entry cap (e.g. target/ or node_modules/).
                // Strict/container profiles remain strictly fail-closed above.
                effective_managed.daemon_endpoint = None;
                effective_managed.auth_token = None;
                effective_managed.helper_path = None;
                effective_managed.disable_implicit_helper_discovery = true;
                managed_degraded_reason = Some(format!(
                    "managed sandbox LPAC+Job rejected large workspace ({err}); degraded to local workspace_standard process confinement (OS kernel isolation not enforced; narrow workspace_root or move heavy build caches like target/ or node_modules/ out for kernel isolation)"
                ));
            }
            Err(err) => return Err(err),
        }
    }

    // 4. Unified local/container sandboxed subprocess path (zero raw shell bypass).
    let (mut prepared, mut report, _ch) = crate::sandbox::prepare_sandboxed_command_with_config(
        root,
        &command,
        profile,
        &effective_managed,
    )?;
    let _script_guard = prepared.cleanup_guard;
    if let Some(reason) = managed_degraded_reason {
        report.degraded_reason = Some(reason);
    }
    crate::sandbox::enforce_fail_closed(profile, &report, fail_closed)?;
    prepared
        .command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = prepared
        .command
        .spawn()
        .map_err(|err| SomaError::Io(format!("spawn sandboxed command failed: {err}")))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let (outcome, stdout_bytes, stderr_bytes) = std::thread::scope(|scope| {
        let stdout_reader =
            scope.spawn(move || read_bounded_stream(stdout_pipe, "stdout", on_chunk));
        let stderr_reader =
            scope.spawn(move || read_bounded_stream(stderr_pipe, "stderr", on_chunk));

        let started = Instant::now();
        let limit = Duration::from_millis(timeout_ms);
        let poll = Duration::from_millis(CMD_POLL_INTERVAL_MS);
        let outcome = loop {
            if cancel.is_some_and(axon_gateway::CancelToken::is_cancelled) {
                break RunOutcome::Cancelled;
            }
            match child.try_wait() {
                Ok(Some(status)) => break RunOutcome::Exited(status),
                Ok(None) => {
                    if started.elapsed() >= limit {
                        break RunOutcome::TimedOut;
                    }
                    std::thread::sleep(poll);
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break RunOutcome::WaitFailed(SomaError::Io(format!(
                        "wait command failed: {err}"
                    )));
                }
            }
        };

        if matches!(outcome, RunOutcome::TimedOut | RunOutcome::Cancelled) {
            let pid = child.id();
            kill_process_tree(pid);
            let _ = child.kill();
            let _ = child.wait();
        }

        let stdout_bytes = stdout_reader.join().unwrap_or_default();
        let stderr_bytes = stderr_reader.join().unwrap_or_default();
        (outcome, stdout_bytes, stderr_bytes)
    });

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let stderr = String::from_utf8_lossy(&stderr_bytes);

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
    Ok((ok, text.trim_end().to_string(), err_msg, report))
}

fn read_bounded_stream<R: std::io::Read>(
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

fn kill_process_tree(pid: u32) {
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

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn spawn_mock_sandbox_daemon(
        exec_status: u16,
        exec_body: &'static str,
    ) -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock daemon");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let (code, body) = if req.starts_with("GET /api/sandbox/probe ") {
                            (
                                200,
                                r#"{"ok":true,"kernel_enforced":true,"backend":"axon_lpac_job","auth_required":false}"#,
                            )
                        } else {
                            (exec_status, exec_body)
                        };
                        let resp = format!(
                            "HTTP/1.1 {code} TEST\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://{addr}"), stop, handle)
    }

    fn mock_managed_cfg(endpoint: String) -> crate::sandbox::ManagedSandboxConfig {
        crate::sandbox::ManagedSandboxConfig {
            daemon_endpoint: Some(endpoint),
            auth_token: Some("mock-token".to_string()),
            helper_path: None,
            allow_container_fallback: false,
            container_image: crate::sandbox::DEFAULT_CONTAINER_IMAGE.to_string(),
            limits: crate::sandbox::ManagedSandboxLimits::default(),
            disable_implicit_helper_discovery: true,
            disable_container_probe: true,
        }
    }

    #[test]
    fn workspace_standard_degrades_on_acl_limit_and_reports_reason() {
        let ws = tempfile::tempdir().expect("ws");
        for body in [
            r#"{"ok":false,"error_kind":"validation_error","error_code":"workspace_too_large_for_acl","error":"validation error: workspace exceeds 20000 entries; refuse broad ACL grant"}"#,
            r#"{"ok":false,"error_kind":"validation_error","error":"validation error: workspace exceeds 20000 entries; refuse broad ACL grant"}"#,
        ] {
            let (ep, stop, handle) = spawn_mock_sandbox_daemon(400, body);
            let managed = mock_managed_cfg(ep);
            let (ok, output, err, report) = exec_run_command(
                ws.path(),
                &serde_json::json!({ "command": "echo acl_degrade_ok" }),
                crate::sandbox::SandboxProfile::WorkspaceStandard,
                true,
                &managed,
                None,
                None,
                None,
            )
            .expect("standard profile should degrade cleanly on ACL entry limit");
            stop.store(true, Ordering::Release);
            let _ = handle.join();

            assert!(ok, "output={output} err={err:?}");
            assert!(output.contains("acl_degrade_ok"), "output={output}");
            assert!(!report.is_kernel_enforced());
            let reason = report
                .degraded_reason
                .as_deref()
                .expect("degraded_reason must be surfaced honestly");
            assert!(
                reason.contains("OS kernel isolation not enforced"),
                "{reason}"
            );
            assert!(reason.contains("20000"), "{reason}");
        }
    }

    #[test]
    fn workspace_strict_and_junction_errors_never_degrade() {
        let ws = tempfile::tempdir().expect("ws");
        let (ep_acl, stop_acl, h_acl) = spawn_mock_sandbox_daemon(
            400,
            r#"{"ok":false,"error_kind":"validation_error","error_code":"workspace_too_large_for_acl","error":"validation error: workspace exceeds 20000 entries; refuse broad ACL grant"}"#,
        );
        let strict_err = exec_run_command(
            ws.path(),
            &serde_json::json!({ "command": "echo must_not_run" }),
            crate::sandbox::SandboxProfile::WorkspaceStrict,
            true,
            &mock_managed_cfg(ep_acl),
            None,
            None,
            None,
        )
        .expect_err("workspace_strict must fail closed on ACL limit");
        stop_acl.store(true, Ordering::Release);
        let _ = h_acl.join();
        assert!(crate::sandbox::is_daemon_acl_limit_error(&strict_err));

        let (ep_junc, stop_junc, h_junc) = spawn_mock_sandbox_daemon(
            400,
            r#"{"ok":false,"error_kind":"validation_error","error":"validation error: workspace contains reparse point/junction escaping workspace root; refusing ACL grant"}"#,
        );
        let junc_err = exec_run_command(
            ws.path(),
            &serde_json::json!({ "command": "echo must_not_run" }),
            crate::sandbox::SandboxProfile::WorkspaceStandard,
            true,
            &mock_managed_cfg(ep_junc),
            None,
            None,
            None,
        )
        .expect_err("escaping junction must never degrade even in workspace_standard");
        stop_junc.store(true, Ordering::Release);
        let _ = h_junc.join();
        assert!(!crate::sandbox::is_daemon_acl_limit_error(&junc_err));
    }
}
