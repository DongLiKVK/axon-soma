//! Process-tree termination and command helpers extracted from `process_manager.rs` (W4-B2).

#[cfg(unix)]
use std::collections::VecDeque;
#[cfg(any(windows, unix))]
use std::process::Stdio;
use std::process::{Child, ExitStatus};
#[cfg(any(windows, unix))]
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(windows)]
pub(crate) fn run_taskkill_tree(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(windows)]
pub(crate) fn terminate_process_tree(pid: u32, child: &mut Child) -> Option<ExitStatus> {
    // Run taskkill /T /F first while the parent PID is still linked to descendants in the OS tree.
    run_taskkill_tree(pid);
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break,
        }
    }
    None
}

#[cfg(unix)]
fn collect_descendant_pids_unix(root_pid: u32) -> Vec<u32> {
    let mut visited = Vec::new();
    let mut queue = VecDeque::new();
    queue.push_back(root_pid);

    while let Some(parent) = queue.pop_front() {
        let Ok(output) = std::process::Command::new("pgrep")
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
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines() {
            if let Ok(child_pid) = line.trim().parse::<u32>()
                && child_pid != root_pid
                && !visited.contains(&child_pid)
            {
                visited.push(child_pid);
                queue.push_back(child_pid);
            }
        }
    }
    visited
}

#[cfg(unix)]
fn send_signal_unix(signal: &str, pids: &[u32]) {
    if pids.is_empty() {
        return;
    }
    let mut cmd = std::process::Command::new("kill");
    cmd.arg(signal);
    for pid in pids {
        cmd.arg(pid.to_string());
    }
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(unix)]
pub(crate) fn terminate_process_tree(pid: u32, child: &mut Child) -> Option<ExitStatus> {
    let mut term_targets = collect_descendant_pids_unix(pid);
    term_targets.push(pid);
    send_signal_unix("-TERM", &term_targets);

    let mut waited = None;
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                waited = Some(status);
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break,
        }
    }

    if waited.is_none() {
        let mut kill_targets = collect_descendant_pids_unix(pid);
        for old_pid in term_targets {
            if !kill_targets.contains(&old_pid) {
                kill_targets.push(old_pid);
            }
        }
        send_signal_unix("-KILL", &kill_targets);
        let _ = child.kill();
    } else {
        // Reap any descendants that survived the parent's graceful exit.
        let leftovers = collect_descendant_pids_unix(pid);
        if !leftovers.is_empty() {
            send_signal_unix("-KILL", &leftovers);
        }
    }
    waited
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn terminate_process_tree(_pid: u32, child: &mut Child) -> Option<ExitStatus> {
    let _ = child.kill();
    None
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}
