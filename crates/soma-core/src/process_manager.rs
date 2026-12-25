//! Background and persistent command manager for Harness v3.

use std::collections::{BTreeMap, VecDeque};
use std::io::Read;
use std::path::Path;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::SomaError;
use crate::sandbox::{SandboxProbeReport, SandboxProfile, build_sandboxed_command};

/// Maximum number of bytes retained per output stream (`stdout` and `stderr`).
pub const MAX_BG_LOG_BUFFER_BYTES: usize = 128 * 1024;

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

#[derive(Debug, Default)]
struct BoundedLogBuffer {
    bytes: VecDeque<u8>,
    truncated: bool,
}

impl BoundedLogBuffer {
    fn push_slice(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= MAX_BG_LOG_BUFFER_BYTES {
            self.bytes.clear();
            let start = data.len() - MAX_BG_LOG_BUFFER_BYTES;
            self.bytes.extend(&data[start..]);
            self.truncated = true;
            return;
        }
        let overflow = (self.bytes.len() + data.len()).saturating_sub(MAX_BG_LOG_BUFFER_BYTES);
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
        let contiguous: Vec<u8> = self.bytes.iter().copied().collect();
        let text = String::from_utf8_lossy(&contiguous);
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(max_lines);
        (lines[start..].join("\n"), self.truncated)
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
}

impl ManagedProcess {
    fn refresh(&mut self) {
        if !self.info.running {
            self.try_join_finished_drainers();
            return;
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.info.running = false;
                self.info.exit_code = status.code();
                self.info.finished_at_ms = Some(now_epoch_ms());
                self.try_join_drainers(Duration::from_millis(100));
            }
            Ok(None) => {}
            Err(_) => {
                self.info.running = false;
                self.info.finished_at_ms = Some(now_epoch_ms());
                self.try_join_drainers(Duration::from_millis(100));
            }
        }
    }

    fn terminate(&mut self) -> BackgroundProcessInfo {
        self.refresh();
        if !self.info.running {
            return self.info.clone();
        }

        #[cfg(windows)]
        let exited: Option<ExitStatus> = {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &self.info.pid.to_string(), "/T", "/F"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = self.child.kill();
            None
        };

        #[cfg(unix)]
        let exited: Option<ExitStatus> = {
            let pid_str = self.info.pid.to_string();
            let _ = std::process::Command::new("pkill")
                .args(["-TERM", "-P", &pid_str])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = std::process::Command::new("kill")
                .args(["-TERM", &pid_str])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();

            let mut waited = None;
            let deadline = Instant::now() + Duration::from_millis(50);
            while Instant::now() < deadline {
                match self.child.try_wait() {
                    Ok(Some(status)) => {
                        waited = Some(status);
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }

            if waited.is_none() {
                let _ = std::process::Command::new("pkill")
                    .args(["-KILL", "-P", &pid_str])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = self.child.kill();
            }
            waited
        };

        #[cfg(not(any(windows, unix)))]
        let exited: Option<ExitStatus> = {
            let _ = self.child.kill();
            None
        };

        let final_status = exited.or_else(|| self.child.wait().ok());
        self.info.running = false;
        self.info.exit_code = final_status.and_then(|s| s.code());
        self.info.finished_at_ms = Some(now_epoch_ms());
        self.try_join_drainers(Duration::from_millis(200));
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

/// Thread-safe manager for persistent background workspace commands.
#[derive(Debug, Default)]
pub struct BackgroundProcessManager {
    processes: Mutex<BTreeMap<String, Arc<Mutex<ManagedProcess>>>>,
}

impl BackgroundProcessManager {
    /// Creates an empty [`BackgroundProcessManager`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawns a background command in `workspace_root` using `sandbox_profile`.
    pub fn start(
        &self,
        session_id: &str,
        workspace_root: &Path,
        command: &str,
        sandbox_profile: SandboxProfile,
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

        let (mut cmd, sandbox_report) =
            build_sandboxed_command(workspace_root, command, sandbox_profile);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|err| SomaError::Io(format!("failed to spawn background command: {err}")))?;
        let pid = child.id();
        let proc_id = format!("bg-{}", Uuid::new_v4().simple());
        let started_at_ms = now_epoch_ms();

        let stdout_buf = Arc::new(Mutex::new(BoundedLogBuffer::default()));
        let stderr_buf = Arc::new(Mutex::new(BoundedLogBuffer::default()));
        let stdout_drainer = spawn_log_drainer(child.stdout.take(), Arc::clone(&stdout_buf));
        let stderr_drainer = spawn_log_drainer(child.stderr.take(), Arc::clone(&stderr_buf));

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

        let managed = Arc::new(Mutex::new(ManagedProcess {
            info: info.clone(),
            child,
            stdout_buf,
            stderr_buf,
            stdout_drainer,
            stderr_drainer,
        }));

        self.processes.lock().insert(proc_id, managed);
        Ok(info)
    }

    /// Polls process state and returns up to `tail_lines` from the end of `stdout` and `stderr`.
    pub fn status(
        &self,
        proc_id: &str,
        tail_lines: usize,
    ) -> Result<BackgroundProcessStatus, SomaError> {
        let managed = self
            .processes
            .lock()
            .get(proc_id)
            .cloned()
            .ok_or_else(|| {
                SomaError::InvalidRequest(format!("background process not found: {proc_id}"))
            })?;

        let mut proc = managed.lock();
        proc.refresh();
        let (stdout_tail, stdout_truncated) = proc.stdout_buf.lock().tail_lines(tail_lines);
        let (stderr_tail, stderr_truncated) = proc.stderr_buf.lock().tail_lines(tail_lines);

        Ok(BackgroundProcessStatus {
            info: proc.info.clone(),
            stdout_tail,
            stderr_tail,
            stdout_truncated,
            stderr_truncated,
        })
    }

    /// Lists all tracked background processes, optionally filtered by `session_id`.
    #[must_use]
    pub fn list(&self, session_id: Option<&str>) -> Vec<BackgroundProcessInfo> {
        let handles: Vec<Arc<Mutex<ManagedProcess>>> =
            self.processes.lock().values().cloned().collect();
        let mut out = Vec::with_capacity(handles.len());
        for handle in handles {
            let mut proc = handle.lock();
            proc.refresh();
            if session_id.is_none_or(|sid| proc.info.session_id == sid) {
                out.push(proc.info.clone());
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
        let managed = self
            .processes
            .lock()
            .get(proc_id)
            .cloned()
            .ok_or_else(|| {
                SomaError::InvalidRequest(format!("background process not found: {proc_id}"))
            })?;

        let mut proc = managed.lock();
        Ok(proc.terminate())
    }

    /// Terminates all tracked background processes.
    pub fn stop_all(&self) {
        let handles: Vec<Arc<Mutex<ManagedProcess>>> =
            self.processes.lock().values().cloned().collect();
        for handle in handles {
            let mut proc = handle.lock();
            let _ = proc.terminate();
        }
    }
}

impl Drop for BackgroundProcessManager {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn spawn_log_drainer<R: Read + Send + 'static>(
    reader: Option<R>,
    buffer: Arc<Mutex<BoundedLogBuffer>>,
) -> Option<JoinHandle<()>> {
    let mut reader = reader?;
    Some(std::thread::spawn(move || {
        let mut chunk = [0u8; 8 * 1024];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buffer.lock().push_slice(&chunk[..n]);
                }
            }
        }
    }))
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

        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            let st = manager.status(&info.proc_id, 20).expect("poll status");
            if !st.info.running {
                break st;
            }
            assert!(
                Instant::now() < deadline,
                "echo command did not exit in time"
            );
            std::thread::sleep(Duration::from_millis(20));
        };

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
}
