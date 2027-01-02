//! Single-line UTF-8 JSON subprocess adapter client for Ortu, Lydi, Enra, and Cote.
//!
//! Spawns ONLY host-trusted commands from `TrustedServiceRegistry`, enforces sanitized env,
//! reads bounded stdout/stderr, terminates process tree on timeout, and validates exact
//! `op` and `binding` echo.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::mcp_runtime::{apply_sanitized_env, kill_process_tree};
use crate::synoe_master::registry::LineJsonServiceConfig;
use crate::synoe_master::types::{
    MasterError, RunBinding, ServiceAdapterRequest, ServiceAdapterResponse,
};
use crate::synoe_master::validation::{validate_adapter_op, validate_service_response_strict};

const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 8 * 1024;

/// Client for single-line UTF-8 JSON local adapters (Ortu, Lydi, Enra, Cote).
#[derive(Debug, Clone, Default)]
pub struct LocalLineJsonClient;

impl LocalLineJsonClient {
    /// Invokes a host-trusted single-line JSON subprocess adapter and verifies exact binding echo.
    pub fn call(
        &self,
        cfg: &LineJsonServiceConfig,
        op: &str,
        binding: &RunBinding,
        input: Value,
    ) -> Result<ServiceAdapterResponse, MasterError> {
        validate_adapter_op(op)?;
        let req = ServiceAdapterRequest {
            op: op.to_string(),
            binding: binding.clone(),
            input,
        };
        let mut line =
            serde_json::to_vec(&req).map_err(|e| MasterError::Serialization(e.to_string()))?;
        line.push(b'\n');

        let mut cmd = Command::new(cfg.command.trim());
        cmd.args(&cfg.args)
            .current_dir(&cfg.work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_sanitized_env(&mut cmd, &cfg.env_keys);

        let mut child = cmd.spawn().map_err(|e| {
            MasterError::Transport(format!("spawn '{}' failed: {e}", cfg.service_id))
        })?;
        let pid = child.id();
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&line).and_then(|()| stdin.flush());
        }
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = child.stderr.take() {
            let target = Arc::clone(&stderr_buf);
            std::thread::spawn(move || {
                let mut data = Vec::new();
                let mut chunk = [0u8; 1024];
                while let Ok(n) = stderr.read(&mut chunk) {
                    if n == 0 || data.len() >= MAX_STDERR_BYTES {
                        break;
                    }
                    let room = MAX_STDERR_BYTES - data.len();
                    data.extend_from_slice(&chunk[..n.min(room)]);
                }
                *target.lock().unwrap_or_else(|e| e.into_inner()) =
                    String::from_utf8_lossy(&data).trim().to_string();
            });
        }
        let (tx, rx) = mpsc::channel();
        if let Some(stdout) = child.stdout.take() {
            std::thread::spawn(move || {
                let mut buf = String::new();
                let res = BufReader::new(stdout)
                    .take(MAX_LINE_BYTES as u64)
                    .read_line(&mut buf);
                let _ = tx.send(res.map(|_| buf));
            });
        }
        let timeout = Duration::from_millis(cfg.timeout_ms.clamp(100, 120_000));
        let raw_line = match rx.recv_timeout(timeout) {
            Ok(Ok(s)) if !s.trim().is_empty() => s,
            Ok(Ok(_)) => {
                kill_process_tree(pid);
                let _ = child.wait();
                let diag = stderr_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return Err(MasterError::Transport(format!(
                    "adapter '{}' returned empty stdout ({diag})",
                    cfg.service_id
                )));
            }
            Ok(Err(e)) => {
                kill_process_tree(pid);
                let _ = child.wait();
                return Err(MasterError::Transport(format!(
                    "adapter '{}' stdout error: {e}",
                    cfg.service_id
                )));
            }
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {
                kill_process_tree(pid);
                let _ = child.kill();
                let _ = child.wait();
                let diag = stderr_buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
                return Err(MasterError::Transport(format!(
                    "adapter '{}' timed out or disconnected ({diag})",
                    cfg.service_id
                )));
            }
        };
        let _ = child.wait();
        validate_service_response_strict(raw_line.trim(), op, binding)
    }
}
