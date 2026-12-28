#![forbid(unsafe_code)]

//! End-to-end lifecycle tests for [`soma_desktop::DesktopSupervisor`].
//!
//! Covers:
//! - Real child + grandchild process tree force-kill while keeping an unrelated sibling alive.
//! - Render hang detection (default 5s) + native modal exemption (U08).
//! - Supervisor lease timeout shutdown (short configurable lease).
//! - Reopen SHA-256 verification across pre-write, post-write-before-flip, pre-receipt,
//!   already-committed, and external-conflict cases without auto-resuming until `confirm_recovery`.

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use soma_desktop::{
    DEFAULT_LEASE_TIMEOUT, DEFAULT_RENDER_HANG_THRESHOLD, DesktopSupervisor, LeaseStatus,
    RenderHealthStatus, ReopenWriteClassification, SUPERVISOR_STATE_FILE, SupervisorConfig,
    SupervisorMode, WriteIntentStatus, compute_bytes_sha256,
};
use tempfile::TempDir;

struct ChildCleanupGuard {
    child: Child,
}

impl ChildCleanupGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for ChildCleanupGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    let filter = format!("PID eq {pid}");
    let Ok(out) = Command::new("tasklist")
        .args(["/FI", &filter, "/FO", "CSV", "/NH"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let needle = format!(",\"{pid}\",");
    text.lines().any(|line| line.contains(&needle))
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !is_pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !is_pid_alive(pid)
}

fn wait_for_grandchild_pid(pid_file: &Path, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(pid_file)
            && let Ok(pid) = raw.trim().parse::<u32>()
            && pid > 0
        {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!(
        "timed out waiting for grandchild pid file '{}'",
        pid_file.display()
    );
}

#[cfg(windows)]
fn spawn_child_with_grandchild(pid_file: &Path) -> ChildCleanupGuard {
    let escaped = pid_file.to_string_lossy().replace('\'', "''");
    let script = format!(
        "$gc = Start-Process -FilePath 'powershell.exe' -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 60' -WindowStyle Hidden -PassThru; \
         Set-Content -LiteralPath '{escaped}' -Value $gc.Id -NoNewline; \
         Start-Sleep -Seconds 60"
    );
    let child = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn windows child process");
    ChildCleanupGuard::new(child)
}

#[cfg(windows)]
fn spawn_unrelated_sibling() -> ChildCleanupGuard {
    let child = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", "Start-Sleep -Seconds 60"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn unrelated windows sibling process");
    ChildCleanupGuard::new(child)
}

#[cfg(unix)]
fn spawn_child_with_grandchild(pid_file: &Path) -> ChildCleanupGuard {
    let child = Command::new("sh")
        .args([
            "-c",
            "sleep 60 & echo $! > \"$1\"; wait",
            "_",
            &pid_file.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn unix child process");
    ChildCleanupGuard::new(child)
}

#[cfg(unix)]
fn spawn_unrelated_sibling() -> ChildCleanupGuard {
    let child = Command::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn unrelated unix sibling process");
    ChildCleanupGuard::new(child)
}

#[test]
fn force_kill_reaps_child_and_grandchild_while_preserving_sibling() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("grandchild.pid");
    let supervisor = DesktopSupervisor::open(dir.path()).expect("open supervisor");

    let mut managed_child = spawn_child_with_grandchild(&pid_file);
    let mut sibling = spawn_unrelated_sibling();

    let child_pid = managed_child.id();
    let grandchild_pid = wait_for_grandchild_pid(&pid_file, Duration::from_secs(10));
    let sibling_pid = sibling.id();

    assert_ne!(child_pid, grandchild_pid);
    assert_ne!(child_pid, sibling_pid);
    assert_ne!(grandchild_pid, sibling_pid);
    assert!(is_pid_alive(child_pid), "child should be alive before kill");
    assert!(
        is_pid_alive(grandchild_pid),
        "grandchild should be alive before kill"
    );
    assert!(
        is_pid_alive(sibling_pid),
        "sibling should be alive before kill"
    );

    supervisor
        .register_managed_pid(child_pid, "managed-worker-root")
        .expect("register managed pid");
    assert!(supervisor.register_managed_pid(0, "bad").is_err());
    assert!(
        supervisor
            .register_managed_pid(std::process::id(), "self")
            .is_err()
    );

    let report = supervisor.force_kill_execution_tree("test host force-kill");
    assert!(report.stop_gate_closed_first);
    assert!(supervisor.is_stop_gate_closed());
    assert!(supervisor.admit_execution().is_err());
    assert_eq!(supervisor.mode(), SupervisorMode::Stopped);
    assert_eq!(report.results.len(), 1);
    assert!(
        report.results[0].ok,
        "tree kill failed: {}",
        report.results[0].detail
    );

    assert!(
        wait_for_pid_exit(child_pid, Duration::from_secs(5)),
        "managed child pid {child_pid} survived force_kill_execution_tree"
    );
    assert!(
        wait_for_pid_exit(grandchild_pid, Duration::from_secs(5)),
        "managed grandchild pid {grandchild_pid} survived force_kill_execution_tree"
    );
    let _ = managed_child.try_wait();

    // Unrelated sibling process MUST remain alive.
    assert!(
        is_pid_alive(sibling_pid),
        "unrelated sibling pid {sibling_pid} was wrongly terminated"
    );
    assert!(
        matches!(sibling.try_wait(), Ok(None)),
        "unrelated sibling exited unexpectedly"
    );
}

#[test]
fn render_hang_suspends_without_killing_and_exempts_native_modal_u08() {
    let dir = TempDir::new().expect("tempdir");
    let supervisor = DesktopSupervisor::open(dir.path()).expect("open supervisor");
    assert_eq!(
        supervisor.config().render_hang_threshold,
        DEFAULT_RENDER_HANG_THRESHOLD
    );
    assert_eq!(supervisor.config().lease_timeout, DEFAULT_LEASE_TIMEOUT);

    let mut sibling = spawn_unrelated_sibling();
    supervisor
        .register_managed_pid(sibling.id(), "worker-should-not-die-on-render-hang")
        .expect("register pid");

    let t0 = Instant::now();
    supervisor.record_render_heartbeat_at(t0);
    supervisor.record_lease_heartbeat_at(t0);

    // Within threshold -> healthy.
    assert!(matches!(
        supervisor.check_render_health_at(t0 + Duration::from_secs(4)),
        RenderHealthStatus::Healthy { .. }
    ));
    assert!(!supervisor.is_stop_gate_closed());

    // U08: native modal active -> exempt even far beyond 5s threshold.
    supervisor.set_native_modal_active_at(true, t0);
    assert!(matches!(
        supervisor.check_render_health_at(t0 + Duration::from_secs(30)),
        RenderHealthStatus::ExemptNativeModal { .. }
    ));
    assert!(!supervisor.is_stop_gate_closed());
    assert_eq!(supervisor.mode(), SupervisorMode::Active);
    assert!(is_pid_alive(sibling.id()));

    // Closing modal refreshes heartbeat so next immediate tick stays healthy.
    let t_close = t0 + Duration::from_secs(30);
    supervisor.set_native_modal_active_at(false, t_close);
    assert!(matches!(
        supervisor.check_render_health_at(t_close + Duration::from_secs(1)),
        RenderHealthStatus::Healthy { .. }
    ));

    // Real render hang without modal -> stop gate closes, mode suspends, tree NOT killed.
    assert!(matches!(
        supervisor.check_render_health_at(t_close + Duration::from_secs(5)),
        RenderHealthStatus::SuspendedHang { .. }
    ));
    assert!(supervisor.is_stop_gate_closed());
    assert!(supervisor.admit_execution().is_err());
    assert_eq!(supervisor.mode(), SupervisorMode::SuspendedRenderHang);
    assert!(
        is_pid_alive(sibling.id()),
        "render hang must NOT force-kill execution tree"
    );

    // Resume must NOT override active user pause.
    assert!(supervisor.resume_from_render_hang(true).is_err());
    assert!(supervisor.is_stop_gate_closed());

    // Resume succeeds when user is not paused and lease is still valid.
    supervisor.resume_from_render_hang(false).expect("resume");
    assert!(!supervisor.is_stop_gate_closed());
    assert_eq!(supervisor.mode(), SupervisorMode::Active);
    assert!(matches!(sibling.try_wait(), Ok(None)));
}

#[test]
fn lease_timeout_watchdog_shuts_down_managed_tree() {
    let dir = TempDir::new().expect("tempdir");
    let cfg = SupervisorConfig {
        state_path: dir.path().join(SUPERVISOR_STATE_FILE),
        render_hang_threshold: Duration::from_secs(5),
        lease_timeout: Duration::from_millis(120),
    };
    let supervisor = Arc::new(DesktopSupervisor::open_with_config(cfg).expect("open supervisor"));
    let pid_file = dir.path().join("lease_grandchild.pid");

    let mut managed_child = spawn_child_with_grandchild(&pid_file);
    let mut sibling = spawn_unrelated_sibling();
    let child_pid = managed_child.id();
    let grandchild_pid = wait_for_grandchild_pid(&pid_file, Duration::from_secs(10));
    let sibling_pid = sibling.id();

    supervisor
        .register_managed_pid(child_pid, "lease-bound-worker")
        .expect("register pid");

    // Verify active lease while heartbeats arrive.
    let now = Instant::now();
    supervisor.record_lease_heartbeat_at(now);
    assert!(matches!(
        supervisor.check_lease_at(now + Duration::from_millis(40)),
        LeaseStatus::Active { .. }
    ));

    // Spawn watchdog with short poll interval and stop sending heartbeats.
    let watchdog = supervisor.spawn_watchdog(Duration::from_millis(20));
    assert!(
        wait_for_pid_exit(child_pid, Duration::from_secs(5)),
        "lease expiration did not terminate child pid {child_pid}"
    );
    assert!(
        wait_for_pid_exit(grandchild_pid, Duration::from_secs(5)),
        "lease expiration did not terminate grandchild pid {grandchild_pid}"
    );
    let _ = managed_child.try_wait();
    watchdog.stop();

    assert!(supervisor.is_stop_gate_closed());
    assert_eq!(supervisor.mode(), SupervisorMode::LeaseExpired);
    assert!(supervisor.admit_execution().is_err());
    assert!(
        is_pid_alive(sibling_pid),
        "unrelated sibling must survive lease-loss shutdown"
    );
    assert!(matches!(sibling.try_wait(), Ok(None)));
}

#[test]
fn reopen_verifies_sha256_across_all_interruption_points_and_requires_confirmation() {
    let dir = TempDir::new().expect("tempdir");
    let state_path = dir.path().join(SUPERVISOR_STATE_FILE);
    let files_dir = dir.path().join("workspace");
    fs::create_dir_all(&files_dir).expect("create workspace");

    let pre_bytes = b"version = 1\n";
    let post_bytes = b"version = 2\n";
    let conflict_bytes = b"user edited externally\n";
    let pre_sha = Some(compute_bytes_sha256(pre_bytes));
    let post_sha = Some(compute_bytes_sha256(post_bytes));

    // 1. Pre-write interruption: intent persisted as PreWrite, disk still holds pre_bytes.
    let f_pre = files_dir.join("pre_write.txt");
    fs::write(&f_pre, pre_bytes).expect("write f_pre");

    // 2. Post-write interruption before status flip: intent still PreWrite, disk already holds post_bytes.
    let f_post_before_flip = files_dir.join("post_write_before_flip.txt");
    fs::write(&f_post_before_flip, post_bytes).expect("write f_post_before_flip");

    // 3. Pre-receipt interruption: intent is PostWritePendingReceipt, disk holds post_bytes.
    let f_pre_receipt = files_dir.join("pre_receipt.txt");
    fs::write(&f_pre_receipt, post_bytes).expect("write f_pre_receipt");

    // 4. Already committed: intent is Committed, disk holds post_bytes.
    let f_committed = files_dir.join("committed.txt");
    fs::write(&f_committed, post_bytes).expect("write f_committed");

    // 5. External conflict: intent is PostWritePendingReceipt, disk holds user's external edit.
    let f_conflict = files_dir.join("conflict.txt");
    fs::write(&f_conflict, conflict_bytes).expect("write f_conflict");

    // First host session records durable intents, then crashes (no clean shutdown).
    {
        let cfg = SupervisorConfig {
            state_path: state_path.clone(),
            render_hang_threshold: DEFAULT_RENDER_HANG_THRESHOLD,
            lease_timeout: DEFAULT_LEASE_TIMEOUT,
        };
        let sup1 = DesktopSupervisor::open_with_config(cfg).expect("open sup1");
        sup1.record_pre_write_intent(
            "intent-1-pre",
            "task-1",
            &f_pre,
            pre_sha.clone(),
            post_sha.clone(),
        )
        .expect("record intent-1-pre");
        sup1.record_pre_write_intent(
            "intent-2-post-unflipped",
            "task-2",
            &f_post_before_flip,
            pre_sha.clone(),
            post_sha.clone(),
        )
        .expect("record intent-2-post-unflipped");
        sup1.record_pre_write_intent(
            "intent-3-pre-receipt",
            "task-3",
            &f_pre_receipt,
            pre_sha.clone(),
            post_sha.clone(),
        )
        .expect("record intent-3-pre-receipt");
        sup1.mark_write_post_pending_receipt("intent-3-pre-receipt")
            .expect("mark intent-3");
        sup1.record_pre_write_intent(
            "intent-4-committed",
            "task-4",
            &f_committed,
            pre_sha.clone(),
            post_sha.clone(),
        )
        .expect("record intent-4-committed");
        sup1.mark_write_post_pending_receipt("intent-4-committed")
            .expect("mark intent-4 post");
        sup1.mark_write_committed("intent-4-committed")
            .expect("mark intent-4 committed");
        sup1.record_pre_write_intent(
            "intent-5-conflict",
            "task-5",
            &f_conflict,
            pre_sha.clone(),
            post_sha.clone(),
        )
        .expect("record intent-5-conflict");
        sup1.mark_write_post_pending_receipt("intent-5-conflict")
            .expect("mark intent-5 post");
    }

    // Snapshot supervisor_state.json before reopen to confirm inspect_reopen_state is read-only.
    let raw_state_before = fs::read_to_string(&state_path).expect("read state before reopen");

    // Second host session reopens: MUST NOT auto-resume or auto-consume.
    let sup2 = DesktopSupervisor::open(dir.path()).expect("reopen sup2");
    assert_eq!(sup2.mode(), SupervisorMode::AwaitingRecoveryConfirmation);
    assert!(sup2.is_stop_gate_closed());
    assert!(sup2.admit_execution().is_err());

    let report = sup2.inspect_reopen_state().expect("inspect reopen state");
    assert!(report.requires_confirmation);
    assert!(report.stop_gate_closed);
    assert!(!report.clean_shutdown_recorded);
    assert!(report.has_conflicts);
    assert!(!report.auto_resumed);
    assert_eq!(report.findings.len(), 5);

    // State file and external edit must remain untouched after inspect_reopen_state.
    let raw_state_after_inspect = fs::read_to_string(&state_path).expect("read state after");
    assert_eq!(raw_state_before, raw_state_after_inspect);
    assert_eq!(fs::read(&f_conflict).unwrap(), conflict_bytes);

    let by_id = |id: &str| {
        report
            .findings
            .iter()
            .find(|f| f.intent_id == id)
            .unwrap_or_else(|| panic!("missing finding {id}"))
    };

    let f1 = by_id("intent-1-pre");
    assert_eq!(f1.recorded_status, WriteIntentStatus::PreWrite);
    assert_eq!(
        f1.classification,
        ReopenWriteClassification::PreWriteNotApplied
    );
    assert!(f1.safe_to_reapply);

    let f2 = by_id("intent-2-post-unflipped");
    assert_eq!(f2.recorded_status, WriteIntentStatus::PreWrite);
    assert_eq!(
        f2.classification,
        ReopenWriteClassification::PostWriteNeedsReceipt
    );
    assert!(!f2.safe_to_reapply);

    let f3 = by_id("intent-3-pre-receipt");
    assert_eq!(
        f3.recorded_status,
        WriteIntentStatus::PostWritePendingReceipt
    );
    assert_eq!(
        f3.classification,
        ReopenWriteClassification::PostWriteNeedsReceipt
    );
    assert!(!f3.safe_to_reapply);

    let f4 = by_id("intent-4-committed");
    assert_eq!(f4.recorded_status, WriteIntentStatus::Committed);
    assert_eq!(
        f4.classification,
        ReopenWriteClassification::AlreadyCommitted
    );
    assert!(!f4.safe_to_reapply);

    let f5 = by_id("intent-5-conflict");
    assert_eq!(
        f5.classification,
        ReopenWriteClassification::ExternalConflict
    );
    assert!(!f5.safe_to_reapply);

    // Still blocked until explicit confirm_recovery with non-empty user identity.
    assert!(sup2.admit_execution().is_err());
    assert!(sup2.confirm_recovery("   ").is_err());
    assert!(sup2.admit_execution().is_err());

    let outcome = sup2.confirm_recovery("local-user").expect("confirm");
    assert!(outcome.admission_open);
    assert_eq!(
        outcome.quarantined_conflicts,
        vec!["intent-5-conflict".to_string()]
    );
    assert_eq!(
        outcome.needs_receipt_intents,
        vec![
            "intent-2-post-unflipped".to_string(),
            "intent-3-pre-receipt".to_string()
        ]
    );
    assert_eq!(
        outcome.pre_write_not_applied_intents,
        vec!["intent-1-pre".to_string()]
    );
    assert!(!sup2.is_stop_gate_closed());
    assert!(sup2.admit_execution().is_ok());

    // User's external edit must STILL be intact after confirmation.
    assert_eq!(fs::read(&f_conflict).unwrap(), conflict_bytes);

    // Graceful shutdown closes gate and records clean_shutdown = true.
    let shutdown_report = sup2.shutdown_and_reap("test clean shutdown");
    assert!(shutdown_report.stop_gate_closed_first);
    assert!(sup2.is_stop_gate_closed());
    assert_eq!(sup2.mode(), SupervisorMode::Stopped);
}
