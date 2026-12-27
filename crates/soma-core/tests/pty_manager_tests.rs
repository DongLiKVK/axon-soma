#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use soma_core::PermissionMode;
use soma_core::pty_manager::{SessionTerminalManager, TERMINAL_RING_BUFFER_BYTES, TerminalSize};

fn is_cmd_exe() -> bool {
    #[cfg(windows)]
    {
        matches!(
            soma_core::sandbox::detect_windows_shell(),
            soma_core::sandbox::WindowsShellBackend::CmdExe
        )
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn line_ending() -> &'static str {
    if is_cmd_exe() { "\r\n" } else { "\n" }
}

fn wait_for_output_containing(
    mgr: &SessionTerminalManager,
    session_id: &str,
    offset: &mut u64,
    needle: &str,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    let mut collected = String::new();
    while Instant::now() < deadline {
        let chunk = mgr
            .read_since(session_id, *offset)
            .expect("read_since should succeed");
        *offset = chunk.next_offset;
        collected.push_str(&chunk.data);
        if collected.contains(needle) {
            return collected;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "timed out waiting for {:?} in terminal output; got: {:?}",
        needle, collected
    );
}

#[test]
fn persistent_cd_state_survives_across_commands() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let subdir = tmp.path().join("alpha_subdir");
    std::fs::create_dir(&subdir).expect("create subdir");

    let mgr = SessionTerminalManager::new();
    let sid = "sess-cd-persist";
    mgr.open_or_get(sid, tmp.path(), Some(TerminalSize::default()))
        .expect("open terminal");

    let nl = line_ending();
    let mut offset = 0u64;

    // First command: change directory into alpha_subdir and emit a sync marker.
    let cmd1 = format!("cd alpha_subdir{nl}echo STEP1_OK{nl}");
    mgr.write_stdin(sid, PermissionMode::SafeAuto, cmd1.as_bytes())
        .expect("write cd command");
    wait_for_output_containing(&mgr, sid, &mut offset, "STEP1_OK", Duration::from_secs(10));

    // Second separate command: inspect current working directory.
    let pwd_cmd = if is_cmd_exe() {
        format!("cd{nl}echo STEP2_OK{nl}")
    } else {
        format!("pwd{nl}echo STEP2_OK{nl}")
    };
    mgr.write_stdin(sid, PermissionMode::SafeAuto, pwd_cmd.as_bytes())
        .expect("write pwd command");
    let out =
        wait_for_output_containing(&mgr, sid, &mut offset, "STEP2_OK", Duration::from_secs(10));
    assert!(
        out.to_ascii_lowercase().contains("alpha_subdir"),
        "expected persistent cwd to contain alpha_subdir, got: {out:?}"
    );

    mgr.close(sid).expect("close terminal");
}

#[test]
fn interactive_stdin_stdout_round_trip() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mgr = SessionTerminalManager::new();
    let sid = "sess-echo-roundtrip";
    mgr.open_or_get(sid, tmp.path(), None)
        .expect("open terminal");

    let nl = line_ending();
    let marker = "SOMA_INTERACTIVE_ROUNDTRIP_948271";
    let cmd = format!("echo {marker}{nl}");
    mgr.write_stdin(sid, PermissionMode::SafeAuto, cmd.as_bytes())
        .expect("write echo");

    let mut offset = 0u64;
    let out = wait_for_output_containing(&mgr, sid, &mut offset, marker, Duration::from_secs(10));
    assert!(out.contains(marker));

    mgr.close(sid).expect("close terminal");
}

#[test]
fn output_exceeding_64kib_truncates_and_bounds_ring_buffer() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let big_file = tmp.path().join("big_output.txt");
    let line = "X".repeat(120) + "\n";
    let payload = line.repeat(700); // ~84,700 bytes > 65,536 bytes
    assert!(payload.len() > TERMINAL_RING_BUFFER_BYTES);
    std::fs::write(&big_file, &payload).expect("write big_output.txt");

    let mgr = SessionTerminalManager::new();
    let sid = "sess-ring-overflow";
    mgr.open_or_get(sid, tmp.path(), None)
        .expect("open terminal");

    let nl = line_ending();
    let dump_cmd = if is_cmd_exe() {
        format!("type big_output.txt{nl}echo OVERFLOW_DONE{nl}")
    } else {
        format!("cat big_output.txt{nl}echo OVERFLOW_DONE{nl}")
    };
    mgr.write_stdin(sid, PermissionMode::SafeAuto, dump_cmd.as_bytes())
        .expect("write dump command");

    // Wait until the end marker has been produced without advancing offset 0.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut final_chunk = None;
    while Instant::now() < deadline {
        let chunk = mgr.read_since(sid, 0).expect("read_since 0");
        if chunk.data.contains("OVERFLOW_DONE") {
            final_chunk = Some(chunk);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let chunk = final_chunk.expect("timed out waiting for OVERFLOW_DONE");
    assert!(
        chunk.truncated,
        "expected truncated == true when output exceeds 64 KiB (next_offset={})",
        chunk.next_offset
    );
    assert!(
        chunk.next_offset > TERMINAL_RING_BUFFER_BYTES as u64,
        "expected monotonic next_offset > 64 KiB, got {}",
        chunk.next_offset
    );
    let retained_bytes = (chunk.next_offset - chunk.offset) as usize;
    assert!(
        retained_bytes <= TERMINAL_RING_BUFFER_BYTES,
        "expected retained bytes <= 64 KiB, got {retained_bytes}"
    );

    mgr.close(sid).expect("close terminal");
}

#[test]
fn plan_only_mode_rejects_write_stdin() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mgr = SessionTerminalManager::new();
    let sid = "sess-plan-only";
    mgr.open_or_get(sid, tmp.path(), None)
        .expect("open terminal");

    let err = mgr
        .write_stdin(sid, PermissionMode::PlanOnly, b"echo SHOULD_NOT_RUN\n")
        .expect_err("PlanOnly must reject write_stdin");
    let msg = err.to_string().to_ascii_lowercase();
    assert!(
        msg.contains("plan_only"),
        "expected error mentioning plan_only, got: {msg}"
    );

    mgr.close(sid).expect("close terminal");
}

#[test]
fn close_terminates_shell_process_cleanly() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mgr = SessionTerminalManager::new();
    let sid = "sess-close-clean";
    let handle = mgr
        .open_or_get(
            sid,
            tmp.path(),
            Some(TerminalSize {
                cols: 100,
                rows: 30,
            }),
        )
        .expect("open terminal");

    assert!(handle.is_alive(), "terminal should be alive after spawn");
    assert_eq!(
        handle.size(),
        TerminalSize {
            cols: 100,
            rows: 30
        }
    );

    mgr.resize(
        sid,
        TerminalSize {
            cols: 140,
            rows: 42,
        },
    )
    .expect("resize terminal");
    assert_eq!(
        handle.size(),
        TerminalSize {
            cols: 140,
            rows: 42
        }
    );

    mgr.close(sid).expect("close terminal");
    assert!(
        !handle.is_alive(),
        "terminal handle must report is_alive() == false after close"
    );

    let chunk = handle.read_since(0);
    assert!(chunk.exited, "closed terminal should report exited == true");
}
