//! Background and persistent command manager for Harness v3.

use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::SomaError;
use crate::sandbox::{SandboxProbeReport, SandboxProfile};

/// Maximum number of bytes retained per output stream (`stdout` and `stderr`).
pub const MAX_BG_LOG_BUFFER_BYTES: usize = 128 * 1024;

/// Resource limits applied to a managed background process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessExecutionLimits {
    /// Optional wall-clock execution timeout in milliseconds before hard tree termination.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Maximum bytes retained per stream ring buffer (clamped to `1..=MAX_BG_LOG_BUFFER_BYTES`).
    pub max_log_buffer_bytes: usize,
    /// Optional combined `stdout + stderr` byte ceiling that triggers immediate tree kill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_output_bytes: Option<u64>,
}

impl Default for ProcessExecutionLimits {
    fn default() -> Self {
        Self {
            timeout_ms: None,
            max_log_buffer_bytes: MAX_BG_LOG_BUFFER_BYTES,
            max_total_output_bytes: None,
        }
    }
}

/// Metadata snapshot describing a managed background process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundProcessInfo {
    pub proc_id: String,
    pub session_id: String,
    pub command: String,
    pub pid: u32,
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    pub sandbox_report: SandboxProbeReport,
}

/// Live or completed status of a background process along with bounded output tails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundProcessStatus {
    pub info: BackgroundProcessInfo,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Resource and termination diagnostics for a managed background process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundProcessMetrics {
    pub proc_id: String,
    pub pid: u32,
    pub running: bool,
    pub timed_out: bool,
    pub output_limit_exceeded: bool,
    pub stdout_retained_bytes: usize,
    pub stderr_retained_bytes: usize,
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

#[derive(Debug)]
struct BoundedLogBuffer {
    bytes: VecDeque<u8>,
    max_bytes: usize,
    total_bytes: u64,
    truncated: bool,
}

impl Default for BoundedLogBuffer {
    fn default() -> Self {
        Self::new(MAX_BG_LOG_BUFFER_BYTES)
    }
}

impl BoundedLogBuffer {
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            max_bytes: max_bytes.clamp(1, MAX_BG_LOG_BUFFER_BYTES),
            total_bytes: 0,
            truncated: false,
        }
    }

    fn push_slice(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        if data.len() >= self.max_bytes {
            self.bytes.clear();
            let start = data.len() - self.max_bytes;
            self.bytes.extend(&data[start..]);
            self.truncated = true;
            return;
        }
        let overflow = (self.bytes.len() + data.len()).saturating_sub(self.max_bytes);
        if overflow > 0 {
            self.bytes.drain(..overflow);
            self.truncated = true;
        }
        self.bytes.extend(data);
    }

    fn tail_lines(&self, max_lines: usize) -> (String, bool) {
        if self.bytes.is_empty() || max_lines == 0 {
            return (String::new(), self.truncated);
        }
        let mut contiguous: Vec<u8> = self.bytes.iter().copied().collect();
        if self.truncated {
            // Skip any orphaned UTF-8 continuation bytes left at the front of the ring buffer.
            let mut skip = 0usize;
            while skip < contiguous.len() && (contiguous[skip] & 0b1100_0000) == 0b1000_0000 {
                skip += 1;
            }
            if skip > 0 {
                contiguous.drain(..skip);
            }
        }
        let text = String::from_utf8_lossy(&contiguous);
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(max_lines);
        let mut joined = lines[start..].join("\n");
        if joined.len() > self.max_bytes {
            // Keep the newest tail within max_bytes on a valid UTF-8 char boundary.
            let mut cut = joined.len() - self.max_bytes;
            while cut < joined.len() && !joined.is_char_boundary(cut) {
                cut += 1;
            }
            joined = joined[cut..].to_string();
        }
        (joined, self.truncated)
    }

    fn retained_len(&self) -> usize {
        self.bytes.len()
    }
}

#[derive(Debug)]
struct ManagedProcess {
    info: BackgroundProcessInfo,
    child: Child,
    stdout_buf: Arc<Mutex<BoundedLogBuffer>>,
    stderr_buf: Arc<Mutex<BoundedLogBuffer>>,
    stdout_drainer: Option<JoinHandle<()>>,
    stderr_drainer: Option<JoinHandle<()>>,
    stop_signal: Arc<(StdMutex<bool>, Condvar)>,
    cleanup_guard: Option<crate::sandbox::TempCommandScriptGuard>,
}

impl ManagedProcess {
    fn signal_stop(&self) {
        let (lock, cvar) = &*self.stop_signal;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
    }

    fn refresh(&mut self) {
        if !self.info.running {
            self.try_join_finished_drainers();
            self.cleanup_guard = None;
            return;
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.info.running = false;
                self.info.exit_code = status.code();
                self.info.finished_at_ms = Some(now_epoch_ms());
                self.signal_stop();
                self.try_join_drainers(Duration::from_millis(100));
                self.cleanup_guard = None;
            }
            Ok(None) => {}
            Err(_) => {
                self.info.running = false;
                self.info.finished_at_ms = Some(now_epoch_ms());
                self.signal_stop();
                self.try_join_drainers(Duration::from_millis(100));
                self.cleanup_guard = None;
            }
        }
    }

    fn terminate(&mut self) -> BackgroundProcessInfo {
        self.signal_stop();
        self.refresh();
        if !self.info.running {
            self.cleanup_guard = None;
            return self.info.clone();
        }

        let exited: Option<ExitStatus> = terminate_process_tree(self.info.pid, &mut self.child);

        let final_status = exited.or_else(|| self.child.wait().ok());
        self.info.running = false;
        self.info.exit_code = final_status.and_then(|s| s.code());
        self.info.finished_at_ms = Some(now_epoch_ms());
        self.try_join_drainers(Duration::from_millis(200));

        // On Windows, a surviving grandchild holding inherited pipes can keep drainers open.
        #[cfg(windows)]
        if self.stdout_drainer.is_some() || self.stderr_drainer.is_some() {
            run_taskkill_tree(self.info.pid);
            self.try_join_drainers(Duration::from_millis(200));
        }

        self.cleanup_guard = None;
        self.info.clone()
    }

    fn try_join_finished_drainers(&mut self) {
        if self
            .stdout_drainer
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
            && let Some(handle) = self.stdout_drainer.take()
        {
            let _ = handle.join();
        }
        if self
            .stderr_drainer
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
            && let Some(handle) = self.stderr_drainer.take()
        {
            let _ = handle.join();
        }
    }

    fn try_join_drainers(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            self.try_join_finished_drainers();
            if self.stdout_drainer.is_none() && self.stderr_drainer.is_none() {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[derive(Debug)]
struct TrackedProcess {
    inner: Arc<Mutex<ManagedProcess>>,
    stop_signal: Arc<(StdMutex<bool>, Condvar)>,
    watchdog: Mutex<Option<JoinHandle<()>>>,
    timed_out: Arc<AtomicBool>,
    output_limit_exceeded: Arc<AtomicBool>,
}

impl TrackedProcess {
    fn signal_stop(&self) {
        let (lock, cvar) = &*self.stop_signal;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
    }

    fn join_watchdog(&self) {
        // Must NEVER be called while holding `self.inner` to avoid lock-order deadlock.
        if let Some(handle) = self.watchdog.lock().take() {
            let _ = handle.join();
        }
    }

    fn terminate_and_join(&self) -> BackgroundProcessInfo {
        self.signal_stop();
        let info = {
            let mut proc = self.inner.lock();
            proc.terminate()
        };
        self.join_watchdog();
        info
    }
}

/// Thread-safe manager for persistent background workspace commands.
#[derive(Debug, Default)]
pub struct BackgroundProcessManager {
    processes: Mutex<BTreeMap<String, Arc<TrackedProcess>>>,
}

impl BackgroundProcessManager {
    /// Creates an empty [`BackgroundProcessManager`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawns a background command in `workspace_root` using `sandbox_profile` and default limits.
    pub fn start(
        &self,
        session_id: &str,
        workspace_root: &Path,
        command: &str,
        sandbox_profile: SandboxProfile,
    ) -> Result<BackgroundProcessInfo, SomaError> {
        self.start_with_limits(
            session_id,
            workspace_root,
            command,
            sandbox_profile,
            ProcessExecutionLimits::default(),
        )
    }

    /// Spawns a background command with explicit timeout and output-size limits.
    pub fn start_with_limits(
        &self,
        session_id: &str,
        workspace_root: &Path,
        command: &str,
        sandbox_profile: SandboxProfile,
        limits: ProcessExecutionLimits,
    ) -> Result<BackgroundProcessInfo, SomaError> {
        let managed = crate::sandbox::ManagedSandboxConfig::from_env();
        self.start_with_policy(
            session_id,
            workspace_root,
            command,
            sandbox_profile,
            limits,
            false,
            &managed,
        )
    }

    /// Spawns a background command with explicit timeout, output-size limits, fail-closed policy,
    /// and managed sandbox configuration.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_policy(
        &self,
        session_id: &str,
        workspace_root: &Path,
        command: &str,
        sandbox_profile: SandboxProfile,
        limits: ProcessExecutionLimits,
        fail_closed: bool,
        managed: &crate::sandbox::ManagedSandboxConfig,
    ) -> Result<BackgroundProcessInfo, SomaError> {
        if session_id.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "session_id must not be empty".to_string(),
            ));
        }
        if command.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "command must not be empty".to_string(),
            ));
        }
        if !workspace_root.is_dir() {
            return Err(SomaError::InvalidRequest(format!(
                "workspace_root is not an existing directory: {}",
                workspace_root.display()
            )));
        }

        let (probe_report, _channel) =
            crate::sandbox::probe_sandbox_with_config(sandbox_profile, managed);
        crate::sandbox::enforce_fail_closed(sandbox_profile, &probe_report, fail_closed)?;

        let (mut prepared, sandbox_report, _exec_channel) =
            crate::sandbox::prepare_sandboxed_command_with_config(
                workspace_root,
                command,
                sandbox_profile,
                managed,
            )?;
        crate::sandbox::enforce_fail_closed(sandbox_profile, &sandbox_report, fail_closed)?;
        prepared
            .command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = prepared
            .command
            .spawn()
            .map_err(|err| SomaError::Io(format!("failed to spawn background command: {err}")))?;
        let cleanup_guard = prepared.cleanup_guard;
        let pid = child.id();
        let proc_id = format!("bg-{}", Uuid::new_v4().simple());
        let started_at_ms = now_epoch_ms();

        let cap = limits
            .max_log_buffer_bytes
            .clamp(1, MAX_BG_LOG_BUFFER_BYTES);
        let stdout_buf = Arc::new(Mutex::new(BoundedLogBuffer::new(cap)));
        let stderr_buf = Arc::new(Mutex::new(BoundedLogBuffer::new(cap)));
        let total_output_bytes = Arc::new(AtomicU64::new(0));
        let output_limit_exceeded = Arc::new(AtomicBool::new(false));
        let timed_out = Arc::new(AtomicBool::new(false));
        let stop_signal = Arc::new((StdMutex::new(false), Condvar::new()));

        let stdout_drainer = spawn_log_drainer(
            child.stdout.take(),
            Arc::clone(&stdout_buf),
            Arc::clone(&total_output_bytes),
            limits.max_total_output_bytes,
            Arc::clone(&output_limit_exceeded),
            Arc::clone(&stop_signal),
        );
        let stderr_drainer = spawn_log_drainer(
            child.stderr.take(),
            Arc::clone(&stderr_buf),
            Arc::clone(&total_output_bytes),
            limits.max_total_output_bytes,
            Arc::clone(&output_limit_exceeded),
            Arc::clone(&stop_signal),
        );

        let info = BackgroundProcessInfo {
            proc_id: proc_id.clone(),
            session_id: session_id.to_string(),
            command: command.to_string(),
            pid,
            running: true,
            exit_code: None,
            started_at_ms,
            finished_at_ms: None,
            sandbox_report,
        };

        let inner = Arc::new(Mutex::new(ManagedProcess {
            info: info.clone(),
            child,
            stdout_buf,
            stderr_buf,
            stdout_drainer,
            stderr_drainer,
            stop_signal: Arc::clone(&stop_signal),
            cleanup_guard,
        }));

        let watchdog = if limits.timeout_ms.is_some() || limits.max_total_output_bytes.is_some() {
            Some(spawn_watchdog(
                Arc::clone(&inner),
                Arc::clone(&stop_signal),
                limits.timeout_ms.map(Duration::from_millis),
                Arc::clone(&timed_out),
                Arc::clone(&output_limit_exceeded),
            ))
        } else {
            None
        };

        let tracked = Arc::new(TrackedProcess {
            inner,
            stop_signal,
            watchdog: Mutex::new(watchdog),
            timed_out,
            output_limit_exceeded,
        });

        self.processes.lock().insert(proc_id, tracked);
        Ok(info)
    }

    /// Polls process state and returns up to `tail_lines` from the end of `stdout` and `stderr`.
    pub fn status(
        &self,
        proc_id: &str,
        tail_lines: usize,
    ) -> Result<BackgroundProcessStatus, SomaError> {
        let tracked = self.get_tracked(proc_id)?;
        let (status, finished) = {
            let mut proc = tracked.inner.lock();
            proc.refresh();
            let (stdout_tail, stdout_truncated) = proc.stdout_buf.lock().tail_lines(tail_lines);
            let (stderr_tail, stderr_truncated) = proc.stderr_buf.lock().tail_lines(tail_lines);
            let finished = !proc.info.running;
            (
                BackgroundProcessStatus {
                    info: proc.info.clone(),
                    stdout_tail,
                    stderr_tail,
                    stdout_truncated,
                    stderr_truncated,
                },
                finished,
            )
        };
        if finished {
            tracked.signal_stop();
            tracked.join_watchdog();
        }
        Ok(status)
    }

    /// Returns resource and termination metrics for `proc_id`.
    pub fn metrics(&self, proc_id: &str) -> Result<BackgroundProcessMetrics, SomaError> {
        let tracked = self.get_tracked(proc_id)?;
        let (metrics, finished) = {
            let mut proc = tracked.inner.lock();
            proc.refresh();
            let stdout = proc.stdout_buf.lock();
            let stderr = proc.stderr_buf.lock();
            let finished = !proc.info.running;
            (
                BackgroundProcessMetrics {
                    proc_id: proc.info.proc_id.clone(),
                    pid: proc.info.pid,
                    running: proc.info.running,
                    timed_out: tracked.timed_out.load(Ordering::Acquire),
                    output_limit_exceeded: tracked.output_limit_exceeded.load(Ordering::Acquire),
                    stdout_retained_bytes: stdout.retained_len(),
                    stderr_retained_bytes: stderr.retained_len(),
                    stdout_total_bytes: stdout.total_bytes,
                    stderr_total_bytes: stderr.total_bytes,
                    stdout_truncated: stdout.truncated,
                    stderr_truncated: stderr.truncated,
                },
                finished,
            )
        };
        if finished {
            tracked.signal_stop();
            tracked.join_watchdog();
        }
        Ok(metrics)
    }

    /// Waits up to `timeout` for `proc_id` to exit, returning its latest status snapshot.
    pub fn wait_for_exit(
        &self,
        proc_id: &str,
        timeout: Duration,
    ) -> Result<BackgroundProcessStatus, SomaError> {
        let deadline = Instant::now() + timeout;
        loop {
            let st = self.status(proc_id, 500)?;
            if !st.info.running || Instant::now() >= deadline {
                return Ok(st);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// Lists all tracked background processes, optionally filtered by `session_id`.
    #[must_use]
    pub fn list(&self, session_id: Option<&str>) -> Vec<BackgroundProcessInfo> {
        let handles: Vec<Arc<TrackedProcess>> = self.processes.lock().values().cloned().collect();
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            let (maybe_info, finished) = {
                let mut proc = handle.inner.lock();
                proc.refresh();
                let matched = session_id.is_none_or(|sid| proc.info.session_id == sid);
                (matched.then(|| proc.info.clone()), !proc.info.running)
            };
            if finished {
                handle.signal_stop();
                handle.join_watchdog();
            }
            if let Some(info) = maybe_info {
                out.push(info);
            }
        }
        out.sort_by(|a, b| {
            a.started_at_ms
                .cmp(&b.started_at_ms)
                .then_with(|| a.proc_id.cmp(&b.proc_id))
        });
        out
    }

    /// Terminates a background process and its process tree, then waits for exit.
    pub fn stop(&self, proc_id: &str) -> Result<BackgroundProcessInfo, SomaError> {
        let tracked = self.get_tracked(proc_id)?;
        Ok(tracked.terminate_and_join())
    }

    /// Terminates all tracked background processes.
    pub fn stop_all(&self) {
        let handles: Vec<Arc<TrackedProcess>> = self.processes.lock().values().cloned().collect();
        for handle in handles {
            let _ = handle.terminate_and_join();
        }
    }

    fn get_tracked(&self, proc_id: &str) -> Result<Arc<TrackedProcess>, SomaError> {
        self.processes.lock().get(proc_id).cloned().ok_or_else(|| {
            SomaError::InvalidRequest(format!("background process not found: {proc_id}"))
        })
    }
}

impl Drop for BackgroundProcessManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn spawn_watchdog(
    inner: Arc<Mutex<ManagedProcess>>,
    stop_signal: Arc<(StdMutex<bool>, Condvar)>,
    timeout: Option<Duration>,
    timed_out: Arc<AtomicBool>,
    output_limit_exceeded: Arc<AtomicBool>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let deadline = timeout.map(|d| Instant::now() + d);
        let (lock, cvar) = &*stop_signal;
        let mut stopped = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        loop {
            if *stopped {
                return;
            }
            if output_limit_exceeded.load(Ordering::Acquire) {
                *stopped = true;
                drop(stopped);
                let mut proc = inner.lock();
                if proc.info.running {
                    let _ = proc.terminate();
                }
                return;
            }

            let wait_dur = match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        *stopped = true;
                        drop(stopped);
                        let mut proc = inner.lock();
                        proc.refresh();
                        if proc.info.running {
                            timed_out.store(true, Ordering::Release);
                            let _ = proc.terminate();
                        }
                        return;
                    }
                    dl.saturating_duration_since(now)
                        .min(Duration::from_millis(250))
                }
                None => Duration::from_millis(250),
            };

            let (next_guard, _) = match cvar.wait_timeout(stopped, wait_dur) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            stopped = next_guard;

            if *stopped || output_limit_exceeded.load(Ordering::Acquire) {
                continue;
            }

            // Drop `stopped` before acquiring `inner` to prevent self-deadlock inside
            // `proc.refresh() -> self.signal_stop()` and ABBA lock-order inversion.
            drop(stopped);
            let exited = {
                let mut proc = inner.lock();
                proc.refresh();
                !proc.info.running
            };
            if exited {
                return;
            }
            stopped = match lock.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    })
}

fn spawn_log_drainer<R: Read + Send + 'static>(
    reader: Option<R>,
    buffer: Arc<Mutex<BoundedLogBuffer>>,
    total_output_bytes: Arc<AtomicU64>,
    max_total_output_bytes: Option<u64>,
    output_limit_exceeded: Arc<AtomicBool>,
    stop_signal: Arc<(StdMutex<bool>, Condvar)>,
) -> Option<JoinHandle<()>> {
    let mut reader = reader?;
    Some(std::thread::spawn(move || {
        let mut chunk = [0u8; 8 * 1024];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let new_total = total_output_bytes
                        .fetch_add(n as u64, Ordering::Relaxed)
                        .saturating_add(n as u64);
                    buffer.lock().push_slice(&chunk[..n]);
                    if let Some(limit) = max_total_output_bytes
                        && new_total > limit
                    {
                        output_limit_exceeded.store(true, Ordering::Release);
                        let (lock, cvar) = &*stop_signal;
                        let _guard = lock.lock();
                        cvar.notify_all();
                        break;
                    }
                }
            }
        }
    }))
}

#[cfg(windows)]
fn run_taskkill_tree(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(windows)]
fn terminate_process_tree(pid: u32, child: &mut Child) -> Option<ExitStatus> {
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
fn terminate_process_tree(pid: u32, child: &mut Child) -> Option<ExitStatus> {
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
fn terminate_process_tree(_pid: u32, child: &mut Child) -> Option<ExitStatus> {
    let _ = child.kill();
    None
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sleep_command() -> &'static str {
        if cfg!(windows) {
            "ping -n 30 127.0.0.1 >nul"
        } else {
            "sleep 30"
        }
    }

    #[test]
    fn fast_echo_command_completes_with_stdout_tail() {
        let manager = BackgroundProcessManager::new();
        let ws = std::env::temp_dir();
        let info = manager
            .start("sess-echo", &ws, "echo hello_soma_bg", SandboxProfile::Off)
            .expect("start fast echo");

        let status = manager
            .wait_for_exit(&info.proc_id, Duration::from_secs(5))
            .expect("wait for echo");

        assert!(!status.info.running);
        assert_eq!(status.info.exit_code, Some(0));
        assert!(status.info.finished_at_ms.is_some());
        assert!(
            status.stdout_tail.contains("hello_soma_bg"),
            "unexpected stdout_tail: {:?}",
            status.stdout_tail
        );
    }

    #[test]
    fn long_running_command_can_be_listed_and_stopped() {
        let manager = BackgroundProcessManager::new();
        let ws = std::env::temp_dir();
        let info = manager
            .start("sess-sleep", &ws, sleep_command(), SandboxProfile::Off)
            .expect("start sleep");

        let listed = manager.list(Some("sess-sleep"));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].proc_id, info.proc_id);
        assert!(manager.list(Some("other-session")).is_empty());

        let stopped = manager.stop(&info.proc_id).expect("stop process");
        assert!(!stopped.running);
        assert!(stopped.finished_at_ms.is_some());
    }

    #[test]
    fn drop_cleans_up_running_child_without_hanging() {
        let ws = std::env::temp_dir();
        let started = Instant::now();
        {
            let manager = BackgroundProcessManager::new();
            let _info = manager
                .start("sess-drop", &ws, sleep_command(), SandboxProfile::Off)
                .expect("start sleep for drop test");
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "dropping BackgroundProcessManager took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn bounded_log_buffer_enforces_ring_cap_and_utf8_boundary() {
        let mut buf = BoundedLogBuffer::new(16);
        // Push a multibyte UTF-8 sequence followed by ASCII so truncation lands mid-char.
        buf.push_slice("你好世界abcdefghijkl".as_bytes());
        assert!(buf.truncated);
        assert!(buf.retained_len() <= 16);
        let (tail, truncated) = buf.tail_lines(10);
        assert!(truncated);
        assert!(tail.len() <= 16);
        assert!(tail.ends_with("abcdefghijkl"));
    }

    #[test]
    fn start_with_timeout_kills_slow_process() {
        let manager = BackgroundProcessManager::new();
        let ws = std::env::temp_dir();
        let info = manager
            .start_with_limits(
                "sess-timeout",
                &ws,
                sleep_command(),
                SandboxProfile::WorkspaceStandard,
                ProcessExecutionLimits {
                    timeout_ms: Some(300),
                    ..ProcessExecutionLimits::default()
                },
            )
            .expect("start timed sleep");

        let status = manager
            .wait_for_exit(&info.proc_id, Duration::from_secs(5))
            .expect("wait timeout");
        assert!(!status.info.running);
        let metrics = manager.metrics(&info.proc_id).expect("metrics");
        assert!(metrics.timed_out);
    }

    #[test]
    fn watchdog_reaping_exited_process_never_self_deadlocks() {
        let manager = BackgroundProcessManager::new();
        let ws = std::env::temp_dir();
        let info = manager
            .start_with_limits(
                "sess-watchdog-reap",
                &ws,
                "echo watchdog_ok",
                SandboxProfile::Off,
                ProcessExecutionLimits {
                    timeout_ms: Some(10_000),
                    ..ProcessExecutionLimits::default()
                },
            )
            .expect("start quick echo with watchdog");

        // Do NOT poll `status()` so the 250ms watchdog tick reaps the naturally exited child.
        std::thread::sleep(Duration::from_millis(500));

        let status = manager
            .status(&info.proc_id, 50)
            .expect("status after watchdog reap");
        assert!(!status.info.running);
        assert!(status.stdout_tail.contains("watchdog_ok"));
        drop(manager);
    }
}
