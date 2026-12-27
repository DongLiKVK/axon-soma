//! Per-session persistent interactive terminal engine with bounded ring buffer output.

#[path = "pty_shell.rs"]
mod shell;

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::{PermissionMode, SomaError};

/// Bounded ring buffer capacity per persistent terminal (64 KiB).
pub const TERMINAL_RING_BUFFER_BYTES: usize = 65_536;

/// Dimensions of a terminal viewport in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSize {
    pub cols: u16,
    pub rows: u16,
}

impl Default for TerminalSize {
    fn default() -> Self {
        Self {
            cols: 120,
            rows: 36,
        }
    }
}

/// Incremental output chunk read from a terminal's monotonic ring buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalOutputChunk {
    pub offset: u64,
    pub next_offset: u64,
    pub truncated: bool,
    pub data: String,
    pub exited: bool,
    pub exit_code: Option<i32>,
}

/// Abstraction over a persistent interactive terminal backend (piped shell or future PTY).
pub trait TerminalBackend: Send + Sync + std::fmt::Debug {
    fn write_stdin(&self, data: &[u8]) -> Result<(), SomaError>;
    fn resize(&self, size: TerminalSize) -> Result<(), SomaError>;
    fn read_since(&self, offset: u64) -> TerminalOutputChunk;
    fn close(&self) -> Result<(), SomaError>;
    fn is_alive(&self) -> bool;
    fn size(&self) -> TerminalSize;
}

#[derive(Debug)]
struct OutputRingBuffer {
    bytes: VecDeque<u8>,
    capacity: usize,
    base_offset: u64,
    next_offset: u64,
}

impl OutputRingBuffer {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            bytes: VecDeque::with_capacity(cap.min(8192)),
            capacity: cap,
            base_offset: 0,
            next_offset: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.next_offset = self.next_offset.saturating_add(data.len() as u64);
        if data.len() >= self.capacity {
            self.bytes.clear();
            let start = data.len() - self.capacity;
            self.bytes.extend(&data[start..]);
            self.base_offset = self.next_offset.saturating_sub(self.bytes.len() as u64);
            return;
        }
        let overflow = (self.bytes.len() + data.len()).saturating_sub(self.capacity);
        if overflow > 0 {
            self.bytes.drain(..overflow);
            self.base_offset = self.base_offset.saturating_add(overflow as u64);
        }
        self.bytes.extend(data);
    }

    fn read_since(
        &self,
        requested_offset: u64,
        exited: bool,
        exit_code: Option<i32>,
    ) -> TerminalOutputChunk {
        let truncated = requested_offset < self.base_offset;
        let effective_offset = requested_offset.max(self.base_offset).min(self.next_offset);
        let start_idx = (effective_offset - self.base_offset) as usize;
        let slice: Vec<u8> = self.bytes.iter().skip(start_idx).copied().collect();
        let data = String::from_utf8_lossy(&slice).into_owned();
        TerminalOutputChunk {
            offset: effective_offset,
            next_offset: self.next_offset,
            truncated,
            data,
            exited,
            exit_code,
        }
    }
}

/// Piped persistent shell backend confined to a validated workspace directory.
#[derive(Debug)]
pub struct PersistentShellBackend {
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    ring: Arc<Mutex<OutputRingBuffer>>,
    size: Mutex<TerminalSize>,
    exit_state: Mutex<(bool, Option<i32>)>,
    closed: AtomicBool,
    readers: Mutex<Vec<JoinHandle<()>>>,
}

impl PersistentShellBackend {
    /// Spawns a persistent interactive shell rooted at `workspace_root`.
    pub fn spawn(workspace_root: &Path, size: TerminalSize) -> Result<Self, SomaError> {
        if !workspace_root.is_dir() {
            return Err(SomaError::InvalidRequest(format!(
                "workspace_root is not an existing directory: {}",
                workspace_root.display()
            )));
        }
        if size.cols == 0 || size.rows == 0 {
            return Err(SomaError::InvalidRequest(
                "terminal size cols and rows must be positive".into(),
            ));
        }
        let mut cmd = shell::build_shell_command(workspace_root);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|err| SomaError::Io(format!("failed to spawn persistent shell: {err}")))?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let ring = Arc::new(Mutex::new(OutputRingBuffer::new(
            TERMINAL_RING_BUFFER_BYTES,
        )));
        let mut readers = Vec::with_capacity(2);
        if let Some(out) = stdout {
            readers.push(spawn_pipe_reader(out, Arc::clone(&ring)));
        }
        if let Some(err) = stderr {
            readers.push(spawn_pipe_reader(err, Arc::clone(&ring)));
        }
        Ok(Self {
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(stdin),
            ring,
            size: Mutex::new(size),
            exit_state: Mutex::new((false, None)),
            closed: AtomicBool::new(false),
            readers: Mutex::new(readers),
        })
    }

    fn refresh_exit_state(&self) -> (bool, Option<i32>) {
        let mut child_guard = self.child.lock();
        if let Some(child) = child_guard.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let code = status.code();
                    *self.exit_state.lock() = (true, code);
                    *child_guard = None;
                    let _ = self.stdin.lock().take();
                }
                Ok(None) => {}
                Err(_) => {
                    *self.exit_state.lock() = (true, None);
                    *child_guard = None;
                    let _ = self.stdin.lock().take();
                }
            }
        }
        *self.exit_state.lock()
    }
}

impl TerminalBackend for PersistentShellBackend {
    fn write_stdin(&self, data: &[u8]) -> Result<(), SomaError> {
        if self.closed.load(Ordering::Acquire) || !self.is_alive() {
            return Err(SomaError::InvalidRequest(
                "terminal process is not running".into(),
            ));
        }
        let mut guard = self.stdin.lock();
        let stdin = guard
            .as_mut()
            .ok_or_else(|| SomaError::InvalidRequest("terminal stdin is closed".into()))?;
        stdin
            .write_all(data)
            .and_then(|()| stdin.flush())
            .map_err(|err| SomaError::Io(format!("failed to write to terminal stdin: {err}")))
    }

    fn resize(&self, size: TerminalSize) -> Result<(), SomaError> {
        if size.cols == 0 || size.rows == 0 {
            return Err(SomaError::InvalidRequest(
                "terminal size cols and rows must be positive".into(),
            ));
        }
        *self.size.lock() = size;
        Ok(())
    }

    fn read_since(&self, offset: u64) -> TerminalOutputChunk {
        let (exited, exit_code) = self.refresh_exit_state();
        self.ring.lock().read_since(offset, exited, exit_code)
    }

    fn close(&self) -> Result<(), SomaError> {
        self.closed.store(true, Ordering::Release);
        let _ = self.stdin.lock().take();

        let mut child_opt = self.child.lock().take();
        if let Some(child) = child_opt.as_mut() {
            shell::terminate_shell_child(child);
            let exit_code = child.wait().ok().and_then(|s| s.code());
            *self.exit_state.lock() = (true, exit_code);
        } else {
            let mut state = self.exit_state.lock();
            if !state.0 {
                state.0 = true;
            }
        }

        let handles: Vec<JoinHandle<()>> = self.readers.lock().drain(..).collect();
        for handle in handles {
            let _ = handle.join();
        }
        Ok(())
    }

    fn is_alive(&self) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        let (exited, _) = self.refresh_exit_state();
        !exited
    }

    fn size(&self) -> TerminalSize {
        *self.size.lock()
    }
}

impl Drop for PersistentShellBackend {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[derive(Debug, Default)]
pub struct SessionTerminalManager {
    terminals: Mutex<BTreeMap<String, Arc<dyn TerminalBackend>>>,
}

impl SessionTerminalManager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open_or_get(
        &self,
        session_id: &str,
        workspace_root: &Path,
        size: Option<TerminalSize>,
    ) -> Result<Arc<dyn TerminalBackend>, SomaError> {
        if session_id.trim().is_empty() {
            return Err(SomaError::InvalidRequest(
                "session_id must not be empty".into(),
            ));
        }
        if let Some(existing) = self.terminals.lock().get(session_id).cloned()
            && existing.is_alive()
        {
            return Ok(existing);
        }
        let backend: Arc<dyn TerminalBackend> = Arc::new(PersistentShellBackend::spawn(
            workspace_root,
            size.unwrap_or_default(),
        )?);
        if let Some(old) = self
            .terminals
            .lock()
            .insert(session_id.to_string(), Arc::clone(&backend))
        {
            let _ = old.close();
        }
        Ok(backend)
    }

    pub fn write_stdin(
        &self,
        session_id: &str,
        permission_mode: PermissionMode,
        data: &[u8],
    ) -> Result<(), SomaError> {
        if permission_mode == PermissionMode::PlanOnly {
            return Err(SomaError::InvalidRequest(
                "terminal write rejected: session is in plan_only permission mode".into(),
            ));
        }
        self.get_terminal(session_id)?.write_stdin(data)
    }

    pub fn read_since(
        &self,
        session_id: &str,
        offset: u64,
    ) -> Result<TerminalOutputChunk, SomaError> {
        Ok(self.get_terminal(session_id)?.read_since(offset))
    }

    pub fn resize(&self, session_id: &str, size: TerminalSize) -> Result<(), SomaError> {
        self.get_terminal(session_id)?.resize(size)
    }

    pub fn close(&self, session_id: &str) -> Result<(), SomaError> {
        if let Some(term) = self.terminals.lock().remove(session_id) {
            term.close()?;
        }
        Ok(())
    }

    pub fn close_all(&self) {
        let drained: Vec<Arc<dyn TerminalBackend>> = std::mem::take(&mut *self.terminals.lock())
            .into_values()
            .collect();
        for term in drained {
            let _ = term.close();
        }
    }

    fn get_terminal(&self, session_id: &str) -> Result<Arc<dyn TerminalBackend>, SomaError> {
        self.terminals
            .lock()
            .get(session_id)
            .cloned()
            .ok_or_else(|| SomaError::SessionNotFound(session_id.to_string()))
    }
}

impl Drop for SessionTerminalManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    mut reader: R,
    ring: Arc<Mutex<OutputRingBuffer>>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => ring.lock().push(&buf[..n]),
            }
        }
    })
}
