use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::SomaError;

use super::command_env::{
    RunOutcome, format_local_exec_output, format_managed_exec_result, kill_process_tree,
    read_bounded_stream,
};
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
                let (ok, output, err_msg) = format_managed_exec_result(&res, timeout_ms, on_chunk);
                return Ok((ok, output, err_msg, exec_report));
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

    let (ok, output, err_msg) =
        format_local_exec_output(outcome, timeout_ms, &stdout_bytes, &stderr_bytes)?;
    Ok((ok, output, err_msg, report))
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
    fn full_auto_uses_strict_managed_execution_and_refuses_acl_fallback() {
        let ws = tempfile::tempdir().unwrap();
        let ops = crate::LocalWorkspaceOps::new(ws.path().into()).unwrap();
        let root = ops.workspace_root();
        let call = axon_protocol::ToolCallRequest {
            tool_name: "run_command".into(),
            call_id: "local".into(),
            arguments: serde_json::json!({"command":"echo one && echo two > marker.txt"}),
            access_mode: axon_protocol::ToolAccessMode::Mutating,
            timeout_ms: None,
        };
        for (status, body) in [
            (
                200,
                r#"{"ok":true,"exit_code":0,"stdout":"isolated","stderr":"","truncated":false,"timed_out":false,"cancelled":false,"killed_by_job":false,"acl_grant_ms":0,"cleanup_state":"clean","backend":"axon_lpac_job","limits_applied":{"active_processes":32,"memory_mib":1024,"cpu_percent":50},"duration_ms":2}"#,
            ),
            (
                400,
                r#"{"ok":false,"error_kind":"validation_error","error_code":"workspace_too_large_for_acl","error":"validation error: workspace exceeds 20000 entries; refuse broad ACL grant"}"#,
            ),
        ] {
            let (ep, stop, handle) = spawn_mock_sandbox_daemon(status, body);
            ops.configure_sandbox(
                crate::SandboxProfile::WorkspaceStandard,
                false,
                mock_managed_cfg(ep),
            );
            let out = ops
                .execute_bound_call(&call, Some(&root), 1024, None, None, None)
                .unwrap();
            stop.store(true, Ordering::Release);
            handle.join().unwrap();
            assert!(!root.join("marker.txt").exists());
            if status == 200 {
                assert!(out.ok, "{out:?}");
                assert!(out.output_preview.contains("isolated"));
                let probe = out.sandbox_probe.unwrap();
                assert!(probe.is_kernel_enforced());
                assert_eq!(probe.active, crate::SandboxProfile::WorkspaceStrict);
            } else {
                assert!(!out.ok);
                assert!(out.error.unwrap().contains("workspace_too_large_for_acl"));
            }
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
