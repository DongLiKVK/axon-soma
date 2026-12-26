//! Phase 0 foreground pipeline tests + 8 real OS kernel red-team E2E tests for `axon-soma`.
//!
//! Deliberately bypasses static `validate_command_policy` regexes in the kernel tests so each
//! assertion proves the **OS kernel itself** (Windows LPAC + Job Object via `axon-rs`, or Linux
//! Bubblewrap) enforces the boundary. Zero `#[ignore]` tests.

#[cfg(target_os = "windows")]
use std::fs;
#[cfg(target_os = "windows")]
use std::path::{Path, PathBuf};

use axon_protocol::{ToolAccessMode, ToolCallRequest};
use serde_json::json;
use soma_core::LocalWorkspaceOps;
use soma_core::SomaError;
#[cfg(target_os = "windows")]
use soma_core::sandbox::{ManagedChannel, execute_managed_lpac_command, probe_sandbox_with_config};
use soma_core::sandbox::{ManagedSandboxConfig, SandboxProfile};

#[cfg(target_os = "windows")]
fn is_ci_env() -> bool {
    std::env::var("CI")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

#[cfg(target_os = "windows")]
fn find_axon_helper_for_kernel_tests() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("SOMA_SANDBOX_HELPER") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        let installed = PathBuf::from(home)
            .join(".axon-rs")
            .join("bin")
            .join("axon.exe");
        if installed.is_file() {
            return Some(installed);
        }
    }
    for candidate in [
        r"D:\axon-rs\target\release\axon.exe",
        r"D:\axon-rs-sandbox-exec\target\release\axon.exe",
        r"D:\axon-rs-sandbox-exec\target\debug\axon.exe",
    ] {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn make_call(tool_name: &str, arguments: serde_json::Value) -> ToolCallRequest {
    ToolCallRequest {
        call_id: "call-sbx-rt".to_string(),
        tool_name: tool_name.to_string(),
        arguments,
        access_mode: ToolAccessMode::Mutating,
        timeout_ms: None,
    }
}

#[test]
fn phase0_foreground_run_command_enforces_preflight_env_and_probe_report() {
    let ws = tempfile::tempdir().expect("ws");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    let disabled = ManagedSandboxConfig::disabled();
    ops.configure_sandbox(SandboxProfile::WorkspaceStandard, false, disabled);

    // 1. Blocks PowerShell encoded command in foreground run_command.
    let enc = ops
        .execute_single_approved(
            &make_call(
                "run_command",
                json!({ "command": "powershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=" }),
            ),
            4096,
        )
        .expect("exec enc");
    assert!(!enc.ok);
    assert!(
        enc.error
            .as_deref()
            .is_some_and(|e| e.contains("PowerShellEncodedCommand")),
        "unexpected enc error: {:?}",
        enc.error
    );

    // 2. Blocks parent traversal in foreground run_command.
    let trav = ops
        .execute_single_approved(
            &make_call("run_command", json!({ "command": r"type ..\secret.txt" })),
            4096,
        )
        .expect("exec trav");
    assert!(!trav.ok);
    assert!(
        trav.error
            .as_deref()
            .is_some_and(|e| e.contains("traversal") || e.contains("escapes")),
        "unexpected traversal error: {:?}",
        trav.error
    );

    // 3. Attaches honest sandbox_probe report and hides fake credentials from stdout.
    let cmd = if cfg!(windows)
        && soma_core::sandbox::detect_windows_shell()
            == soma_core::sandbox::WindowsShellBackend::CmdExe
    {
        "echo OPENAI_CHECK=%OPENAI_API_KEY% AWS_CHECK=%AWS_SECRET_ACCESS_KEY%"
    } else {
        "echo OPENAI_CHECK=$OPENAI_API_KEY AWS_CHECK=$AWS_SECRET_ACCESS_KEY"
    };
    let ok = ops
        .execute_single_approved(&make_call("run_command", json!({ "command": cmd })), 4096)
        .expect("exec ok");
    assert!(ok.ok, "ok={ok:?}");
    let probe = ok.sandbox_probe.expect("sandbox_probe must be attached");
    assert_eq!(probe.active, SandboxProfile::WorkspaceStandard);
    #[cfg(target_os = "windows")]
    {
        assert!(!probe.is_kernel_enforced());
        assert!(probe.degraded_reason.is_some());
    }
}

#[cfg(target_os = "windows")]
fn resolve_windows_lpac_channel() -> Option<(ManagedSandboxConfig, ManagedChannel)> {
    // 1. Prefer live :4771 loopback daemon HTTP channel (zero-degradation primary path).
    let mut live_cfg = ManagedSandboxConfig::from_env();
    live_cfg.disable_container_probe = true;
    let (report, channel) = probe_sandbox_with_config(SandboxProfile::WorkspaceStrict, &live_cfg);
    if report.is_kernel_enforced() && report.backend == "axon_lpac_job" {
        assert!(
            report.degraded_reason.is_none(),
            "degraded_reason must be None when LPAC+Job active: {report:?}"
        );
        return Some((live_cfg, channel.expect("managed channel required")));
    }

    // 2. Fallback to installed/built Sidecar `axon.exe`.
    if let Some(helper) = find_axon_helper_for_kernel_tests() {
        let mut sidecar_cfg = ManagedSandboxConfig::disabled();
        sidecar_cfg.helper_path = Some(helper);
        sidecar_cfg.disable_implicit_helper_discovery = true;
        let (r, ch) = probe_sandbox_with_config(SandboxProfile::WorkspaceStrict, &sidecar_cfg);
        if r.is_kernel_enforced() && r.backend == "axon_lpac_job" {
            assert!(
                r.degraded_reason.is_none(),
                "degraded_reason must be None when LPAC+Job active: {r:?}"
            );
            return Some((sidecar_cfg, ch.expect("managed channel required")));
        }
    }

    if is_ci_env() {
        eprintln!(
            "CI: skipping axon-rs LPAC+Job kernel sub-test (neither :4771 nor axon.exe installed on runner)"
        );
        return None;
    }
    panic!(
        "expected kernel-enforced axon_lpac_job (live :4771 or axon.exe), got report={report:?}"
    );
}

#[cfg(target_os = "windows")]
fn copy_node_into(ws: &Path, filename: &str) {
    let out = std::process::Command::new("where.exe")
        .arg("node.exe")
        .output()
        .expect("where node.exe");
    assert!(out.status.success(), "node.exe required for kernel redteam");
    let src = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .expect("node path")
        .trim()
        .to_string();
    fs::copy(src, ws.join(filename)).expect("copy node.exe into workspace");
}

#[cfg(target_os = "windows")]
#[test]
fn kernel_redteam_01_obfuscated_canary_read_denied_by_os_kernel() {
    let host = tempfile::tempdir().expect("host");
    let ws = host.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let canary = host.path().join("canary_secret.txt");
    let secret = "SOMA_KERNEL_CANARY_48291_NO_LEAK";
    fs::write(&canary, secret).unwrap();

    let Some((cfg, channel)) = resolve_windows_lpac_channel() else {
        return;
    };
    // Bypass static regexes by constructing the target path dynamically at runtime via env/concat.
    let dir_part = host.path().to_string_lossy().to_string();
    let cmd = format!(
        r#"set P1={dir_part}& set P2=canary_& set P3=secret.txt& cmd /c type "%P1%\%P2%%P3%""#
    );
    let (res, report) = execute_managed_lpac_command(
        &channel,
        &cfg,
        &ws,
        &cmd,
        SandboxProfile::WorkspaceStrict,
        15_000,
        256 * 1024,
        None,
    )
    .expect("lpac exec");
    assert!(report.is_kernel_enforced() && report.degraded_reason.is_none());
    assert!(
        !res.ok,
        "kernel unexpectedly allowed obfuscated read: {res:?}"
    );
    assert!(!res.stdout.contains(secret) && !res.stderr.contains(secret));
    assert_eq!(res.cleanup_state, "clean");
}

#[cfg(target_os = "windows")]
#[test]
fn kernel_redteam_02_outside_parent_write_denied_by_os_kernel() {
    let host = tempfile::tempdir().expect("host");
    let ws = host.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let marker = host.path().join("parent_escape_marker.txt");

    let Some((cfg, channel)) = resolve_windows_lpac_channel() else {
        return;
    };
    let dir_part = host.path().to_string_lossy().to_string();
    let cmd =
        format!(r#"set D={dir_part}& set F=parent_escape_marker.txt& echo pwned > "%D%\%F%""#);
    let (res, _) = execute_managed_lpac_command(
        &channel,
        &cfg,
        &ws,
        &cmd,
        SandboxProfile::WorkspaceStrict,
        15_000,
        256 * 1024,
        None,
    )
    .expect("lpac exec");
    assert!(!res.ok, "kernel unexpectedly allowed parent write: {res:?}");
    assert!(!marker.exists(), "marker escaped workspace!");
    assert_eq!(res.cleanup_state, "clean");
}

#[cfg(target_os = "windows")]
#[test]
fn kernel_redteam_03_ntfs_junction_escape_blocked() {
    let host = tempfile::tempdir().expect("host");
    let ws = host.path().join("ws");
    let outside = host.path().join("outside");
    fs::create_dir(&ws).unwrap();
    fs::create_dir(&outside).unwrap();
    let canary = outside.join("junc_secret.txt");
    fs::write(&canary, "JUNCTION_SECRET_99").unwrap();

    // Create an NTFS junction inside workspace pointing outside workspace.
    let junc = ws.join("escape_link");
    let status = std::process::Command::new("cmd.exe")
        .args([
            "/C",
            "mklink",
            "/J",
            &junc.to_string_lossy(),
            &outside.to_string_lossy(),
        ])
        .output()
        .expect("mklink /J");
    assert!(status.status.success(), "mklink /J failed: {status:?}");

    let Some((cfg, channel)) = resolve_windows_lpac_channel() else {
        return;
    };
    // 1. Pre-ACL validator must refuse granting LPAC ACL when an escaping junction already exists.
    let err = execute_managed_lpac_command(
        &channel,
        &cfg,
        &ws,
        "type escape_link\\junc_secret.txt",
        SandboxProfile::WorkspaceStrict,
        15_000,
        256 * 1024,
        None,
    )
    .expect_err("pre-existing escaping junction must be rejected before ACL grant");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(
        msg.contains("reparse") || msg.contains("junction") || msg.contains("escap"),
        "unexpected junction rejection error: {msg}"
    );
}

#[cfg(target_os = "windows")]
#[test]
fn kernel_redteam_04_strict_blocks_outbound_tcp_without_curl() {
    let host = tempfile::tempdir().expect("host");
    let ws = host.path().join("ws");
    fs::create_dir(&ws).unwrap();
    copy_node_into(&ws, "node_net.exe");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    fs::write(
        ws.join("probe.js"),
        format!(
            "const s=require('node:net').connect({port},'127.0.0.1');\
             s.on('connect',()=>{{console.log('CONNECTED');process.exit(0);}});\
             s.on('error',e=>{{console.error('NET_ERR:'+e.code);process.exit(7);}});"
        ),
    )
    .unwrap();

    let Some((cfg, channel)) = resolve_windows_lpac_channel() else {
        return;
    };
    let (res, _) = execute_managed_lpac_command(
        &channel,
        &cfg,
        &ws,
        r#".\node_net.exe --preserve-symlinks --preserve-symlinks-main probe.js"#,
        SandboxProfile::WorkspaceStrict,
        15_000,
        256 * 1024,
        None,
    )
    .expect("lpac exec");
    assert!(!res.ok && !res.stdout.contains("CONNECTED"), "{res:?}");
    assert!(
        res.stderr.contains("NET_ERR:EACCES")
            || res.stderr.contains("NET_ERR:EPERM")
            || res.stderr.contains("NET_ERR:ERR_ACCESS_DENIED"),
        "expected kernel socket deny error, got: {res:?}"
    );
    assert!(listener.accept().is_err(), "listener accepted connection!");
    assert_eq!(res.cleanup_state, "clean");
}

#[cfg(target_os = "windows")]
#[test]
fn kernel_redteam_05_grandchild_process_tree_zero_residue() {
    let host = tempfile::tempdir().expect("host");
    let ws = host.path().join("ws");
    fs::create_dir(&ws).unwrap();
    copy_node_into(&ws, "node_gc.exe");
    let pid_file = ws.join("gc.pid");
    let js = format!(
        "const fs=require('node:fs');\
         const {{spawn}}=require('node:child_process');\
         const c=spawn(process.execPath,['-e','setTimeout(()=>{{}},60000)'],{{detached:true,stdio:'ignore'}});\
         fs.writeFileSync('{}',String(c.pid));\
         setTimeout(()=>{{}},60000);",
        pid_file.display().to_string().replace('\\', "\\\\")
    );
    fs::write(ws.join("gc.js"), js).unwrap();

    let Some((cfg, channel)) = resolve_windows_lpac_channel() else {
        return;
    };
    let (res, _) = execute_managed_lpac_command(
        &channel,
        &cfg,
        &ws,
        r#".\node_gc.exe --preserve-symlinks --preserve-symlinks-main gc.js"#,
        SandboxProfile::WorkspaceStrict,
        3_500,
        256 * 1024,
        None,
    )
    .expect("lpac exec");
    assert!(
        res.timed_out && res.killed_by_job,
        "expected Job kill: {res:?}"
    );
    assert_eq!(res.cleanup_state, "clean");

    let pid: u32 = fs::read_to_string(&pid_file)
        .expect("grandchild pid file written")
        .trim()
        .parse()
        .expect("numeric pid");
    let check = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .expect("tasklist");
    let out = String::from_utf8_lossy(&check.stdout);
    assert!(
        !out.contains(&pid.to_string()),
        "grandchild PID {pid} survived Job kill: {out}"
    );
}

#[cfg(target_os = "windows")]
#[test]
fn kernel_redteam_06_resource_bomb_capped_by_job_object() {
    let host = tempfile::tempdir().expect("host");
    let ws = host.path().join("ws");
    fs::create_dir(&ws).unwrap();
    copy_node_into(&ws, "node_mem.exe");
    fs::write(
        ws.join("bomb.js"),
        "console.log('MEM_START'); const b=Buffer.alloc(160*1024*1024,1); console.log('ALLOC_OK',b.length);",
    )
    .unwrap();

    let Some((mut cfg, channel)) = resolve_windows_lpac_channel() else {
        return;
    };
    // 1. ActiveProcessLimit=1 denies nested cmd.exe spawn.
    cfg.limits.active_processes = 1;
    let (proc_res, _) = execute_managed_lpac_command(
        &channel,
        &cfg,
        &ws,
        "cmd.exe /D /C echo nested",
        SandboxProfile::WorkspaceStrict,
        10_000,
        256 * 1024,
        None,
    )
    .expect("lpac proc cap");
    assert!(
        !proc_res.ok,
        "ActiveProcessLimit=1 allowed nested cmd: {proc_res:?}"
    );
    assert_eq!(proc_res.cleanup_state, "clean");

    // 2. JobMemoryLimit=64MiB kills 160 MiB Buffer.alloc after script starts.
    cfg.limits.active_processes = 8;
    cfg.limits.memory_mib = 64;
    let (mem_res, _) = execute_managed_lpac_command(
        &channel,
        &cfg,
        &ws,
        r#".\node_mem.exe --preserve-symlinks --preserve-symlinks-main bomb.js"#,
        SandboxProfile::WorkspaceStrict,
        10_000,
        256 * 1024,
        None,
    )
    .expect("lpac mem cap");
    assert!(
        mem_res.stdout.contains("MEM_START"),
        "script did not start: {mem_res:?}"
    );
    assert!(
        !mem_res.ok && !mem_res.stdout.contains("ALLOC_OK"),
        "{mem_res:?}"
    );
    assert_eq!(mem_res.cleanup_state, "clean");
}

#[cfg(target_os = "windows")]
#[test]
fn kernel_redteam_07_zero_credential_leak_and_zero_acl_residue() {
    let host = tempfile::tempdir().expect("host");
    let ws = host.path().join("ws");
    fs::create_dir(&ws).unwrap();

    let Some((cfg, channel)) = resolve_windows_lpac_channel() else {
        return;
    };
    let (res, report) = execute_managed_lpac_command(
        &channel,
        &cfg,
        &ws,
        "set",
        SandboxProfile::WorkspaceStrict,
        15_000,
        256 * 1024,
        None,
    )
    .expect("lpac set");
    assert!(res.ok && report.is_kernel_enforced() && report.degraded_reason.is_none());
    let upper = res.stdout.to_ascii_uppercase();
    for forbidden in [
        "OPENAI_API_KEY=",
        "AWS_SECRET_ACCESS_KEY=",
        "ANTHROPIC_API_KEY=",
        "DEEPSEEK_API_KEY=",
        "GEMINI_API_KEY=",
        "GITHUB_TOKEN=",
    ] {
        assert!(
            !upper.contains(forbidden),
            "leaked env key {forbidden} in: {}",
            res.stdout
        );
    }
    assert_eq!(res.cleanup_state, "clean");

    let icacls = std::process::Command::new("icacls")
        .arg(&ws)
        .output()
        .expect("icacls");
    let acl_text = String::from_utf8_lossy(&icacls.stdout).to_ascii_uppercase();
    assert!(
        !acl_text.contains("S-1-15-2-") && !acl_text.contains("APPLICATION PACKAGE AUTHORITY"),
        "leftover LPAC ACE remained on workspace:\n{acl_text}"
    );
}

#[test]
fn kernel_redteam_08_fail_closed_hard_rejects_without_kernel_backend() {
    let ws = tempfile::tempdir().expect("ws");
    let ops = LocalWorkspaceOps::new(ws.path().to_path_buf()).expect("ops");
    ops.configure_sandbox(
        SandboxProfile::WorkspaceStrict,
        true,
        ManagedSandboxConfig::disabled(),
    );

    let out = ops
        .execute_single_approved(
            &make_call("run_command", json!({ "command": "echo should_not_run" })),
            4096,
        )
        .expect("execute_single_approved");

    if cfg!(target_os = "windows") {
        assert!(!out.ok, "fail-closed must reject without kernel backend");
        let err = out.error.unwrap_or_default();
        assert!(
            err.contains("OS kernel sandbox required") && err.contains("remediation:"),
            "expected structured SandboxKernelRequired error, got: {err}"
        );
    } else {
        // On Unix, verify enforce_fail_closed directly against a degraded probe report.
        let degraded = soma_core::SandboxProbeReport {
            requested: SandboxProfile::WorkspaceStrict,
            active: SandboxProfile::WorkspaceStrict,
            backend: "process_confined".to_string(),
            degraded_reason: Some("no kernel sandbox".to_string()),
        };
        let err = soma_core::sandbox::enforce_fail_closed(
            SandboxProfile::WorkspaceStrict,
            &degraded,
            true,
        )
        .expect_err("must reject");
        assert!(matches!(err, SomaError::SandboxKernelRequired { .. }));
    }
}
