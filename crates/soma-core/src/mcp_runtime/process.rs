use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{ExtensionMcpServerV1, SHELL_METACHARS};

use super::sanitize::apply_sanitized_env;
use super::types::{
    DEFAULT_MCP_TIMEOUT_MS, MAX_MCP_TIMEOUT_MS, MAX_RPC_LINE_BYTES, MAX_STDERR_BYTES,
    MIN_MCP_TIMEOUT_MS, McpProcError, RunningMcpExtension,
};

pub(super) struct McpServerProcess {
    pub(super) pid: u32,
    timeout_ms: u64,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_rx: Receiver<Result<String, String>>,
    stderr_buf: Arc<Mutex<String>>,
    next_id: u64,
    terminated: bool,
}

impl std::fmt::Debug for McpServerProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerProcess")
            .field("pid", &self.pid)
            .field("timeout_ms", &self.timeout_ms)
            .field("next_id", &self.next_id)
            .field("terminated", &self.terminated)
            .finish()
    }
}

impl Drop for McpServerProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

impl McpServerProcess {
    pub(super) fn spawn(
        ext_dir: &Path,
        server: &ExtensionMcpServerV1,
    ) -> Result<Self, McpProcError> {
        let cmd_str = server.command.trim();
        if cmd_str.is_empty() {
            return Err(McpProcError::Io("MCP server command is empty".to_string()));
        }
        if cmd_str.chars().any(|c| SHELL_METACHARS.contains(&c)) {
            return Err(McpProcError::Io(format!(
                "MCP server '{}' command contains forbidden shell metacharacters",
                server.name
            )));
        }
        if server.args.iter().any(|arg| arg.contains('\0')) {
            return Err(McpProcError::Io(format!(
                "MCP server '{}' arguments contain NUL byte",
                server.name
            )));
        }

        let timeout_ms = server
            .timeout_ms
            .unwrap_or(DEFAULT_MCP_TIMEOUT_MS)
            .clamp(MIN_MCP_TIMEOUT_MS, MAX_MCP_TIMEOUT_MS);

        let mut cmd = Command::new(cmd_str);
        cmd.args(&server.args)
            .current_dir(ext_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_sanitized_env(&mut cmd, &server.env_keys);

        let mut child = cmd
            .spawn()
            .map_err(|err| McpProcError::Io(format!("spawn '{cmd_str}' failed: {err}")))?;
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (stdout_tx, stdout_rx) = mpsc::channel();
        if let Some(out) = stdout {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(out);
                loop {
                    match read_bounded_line(&mut reader, MAX_RPC_LINE_BYTES) {
                        Ok(None) => break,
                        Ok(Some(line)) => {
                            if stdout_tx.send(Ok(line)).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = stdout_tx.send(Err(err));
                            break;
                        }
                    }
                }
            });
        }

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_target = Arc::clone(&stderr_buf);
        if let Some(err_stream) = stderr {
            std::thread::spawn(move || {
                drain_bounded_stderr(err_stream, stderr_target, MAX_STDERR_BYTES);
            });
        }

        Ok(Self {
            pid,
            timeout_ms,
            child,
            stdin,
            stdout_rx,
            stderr_buf,
            next_id: 0,
            terminated: false,
        })
    }

    fn stderr_tail(&self) -> String {
        self.stderr_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string()
    }

    fn write_frame(&mut self, value: &Value) -> Result<(), McpProcError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(McpProcError::Exited(self.stderr_tail()));
        };
        let mut line = serde_json::to_vec(value)
            .map_err(|err| McpProcError::InvalidJsonRpc(err.to_string()))?;
        line.push(b'\n');
        stdin
            .write_all(&line)
            .and_then(|()| stdin.flush())
            .map_err(|err| McpProcError::Exited(format!("{err}; {}", self.stderr_tail())))
    }

    pub(super) fn send_notification(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<(), McpProcError> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_frame(&msg)
    }

    pub(super) fn send_request(
        &mut self,
        method: &str,
        params: Value,
        timeout_override_ms: Option<u64>,
    ) -> Result<Value, McpProcError> {
        if let Some(exited_diag) = self.poll_exited() {
            return Err(McpProcError::Exited(exited_diag));
        }
        let limit_ms = timeout_override_ms
            .unwrap_or(self.timeout_ms)
            .clamp(MIN_MCP_TIMEOUT_MS, MAX_MCP_TIMEOUT_MS);
        self.next_id += 1;
        let req_id = self.next_id;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        });
        self.write_frame(&msg)?;

        let deadline = Instant::now() + Duration::from_millis(limit_ms);
        loop {
            let now = Instant::now();
            if now >= deadline {
                self.terminate();
                return Err(McpProcError::Timeout(limit_ms));
            }
            let remaining = deadline.saturating_duration_since(now);
            match self.stdout_rx.recv_timeout(remaining) {
                Ok(Ok(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
                        self.terminate();
                        McpProcError::InvalidJsonRpc(format!("{err}"))
                    })?;
                    let Some(obj) = parsed.as_object() else {
                        self.terminate();
                        return Err(McpProcError::InvalidJsonRpc(
                            "expected JSON-RPC object frame".to_string(),
                        ));
                    };
                    // Ignore JSON-RPC notifications (no id or null id).
                    let Some(id_val) = obj.get("id").filter(|v| !v.is_null()) else {
                        continue;
                    };
                    let matches_id = id_val.as_u64() == Some(req_id)
                        || id_val.as_str().is_some_and(|s| s == req_id.to_string());
                    if !matches_id {
                        continue;
                    }
                    if let Some(err_obj) = obj.get("error") {
                        let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
                        let message = err_obj
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown RPC error");
                        return Err(McpProcError::RpcError(format!("[{code}] {message}")));
                    }
                    if let Some(result) = obj.get("result") {
                        return Ok(result.clone());
                    }
                    self.terminate();
                    return Err(McpProcError::InvalidJsonRpc(
                        "response missing both 'result' and 'error'".to_string(),
                    ));
                }
                Ok(Err(read_err)) => {
                    self.terminate();
                    return Err(McpProcError::InvalidJsonRpc(read_err));
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.terminate();
                    return Err(McpProcError::Timeout(limit_ms));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    let stderr = self.stderr_tail();
                    self.terminate();
                    return Err(McpProcError::Exited(stderr));
                }
            }
        }
    }

    pub(super) fn poll_exited(&mut self) -> Option<String> {
        if self.terminated {
            return Some(self.stderr_tail());
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                self.terminated = true;
                drop(self.stdin.take());
                let stderr = self.stderr_tail();
                let desc = match status.code() {
                    Some(code) => format!("exit code {code}"),
                    None => "signal termination".to_string(),
                };
                if stderr.is_empty() {
                    Some(desc)
                } else {
                    Some(format!("{desc}; {stderr}"))
                }
            }
            Ok(None) | Err(_) => None,
        }
    }

    pub(super) fn terminate(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        drop(self.stdin.take());

        let already_exited = matches!(self.child.try_wait(), Ok(Some(_)));
        if !already_exited {
            kill_process_tree(self.pid);
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .map_err(|err| format!("stdout read failed: {err}"))?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if buf.len() + take > max_bytes {
                return Err(format!("JSON-RPC frame exceeded {max_bytes} bytes"));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let chunk_len = available.len();
        if buf.len() + chunk_len > max_bytes {
            return Err(format!("JSON-RPC frame exceeded {max_bytes} bytes"));
        }
        buf.extend_from_slice(available);
        reader.consume(chunk_len);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|err| format!("stdout frame is not valid UTF-8: {err}"))
}

fn drain_bounded_stderr<R: Read>(mut reader: R, target: Arc<Mutex<String>>, max_bytes: usize) {
    let mut chunk = [0u8; 2048];
    let mut captured = Vec::new();
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if captured.len() < max_bytes {
                    let room = max_bytes - captured.len();
                    captured.extend_from_slice(&chunk[..n.min(room)]);
                    let text = String::from_utf8_lossy(&captured).into_owned();
                    *target.lock().unwrap_or_else(|e| e.into_inner()) = text;
                }
            }
            Err(_) => break,
        }
    }
}

pub(super) fn terminate_extension_servers(ext: RunningMcpExtension) {
    terminate_server_map(&ext.servers);
}

pub(super) fn terminate_server_map(servers: &BTreeMap<String, Arc<Mutex<McpServerProcess>>>) {
    for proc_arc in servers.values() {
        let mut proc = proc_arc.lock().unwrap_or_else(|e| e.into_inner());
        proc.terminate();
    }
}

pub(crate) fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}
